//! One combined RemoteDesktop and ScreenCast grant per capture worker.
use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    future::poll_fn,
    os::fd::OwnedFd,
    pin::Pin,
    sync::OnceLock,
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};
use zbus::{
    Connection, Proxy,
    export::futures_core::Stream,
    zvariant::{self, OwnedObjectPath, OwnedValue, Value},
};

const NAME: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SETUP: Duration = Duration::from_secs(10);
const CONSENT: Duration = Duration::from_secs(90);
const TRIES: usize = 3;
type Options<'a> = HashMap<&'a str, Value<'a>>;
type Properties = HashMap<String, OwnedValue>;
type Result<T> = std::result::Result<T, PortalError>;

#[derive(Debug, PartialEq, Eq)]
pub enum PortalError {
    Timeout,
    Denied,
    DevicesMissing,
    Closed,
    Unavailable(String),
    Other(String),
}
impl fmt::Display for PortalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Timeout => "portal request timed out",
            Self::Denied => "portal permission denied",
            Self::DevicesMissing => "keyboard, pointer and monitor required",
            Self::Closed => "portal session closed",
            Self::Unavailable(s) | Self::Other(s) => s,
        })
    }
}
impl std::error::Error for PortalError {}
impl From<zbus::Error> for PortalError {
    fn from(_: zbus::Error) -> Self {
        // A remote exception can contain the request arguments, including credentials.
        Self::Unavailable("desktop portal D-Bus call failed".into())
    }
}
impl From<zvariant::Error> for PortalError {
    fn from(_: zvariant::Error) -> Self {
        Self::Other("malformed portal response".into())
    }
}

#[zbus::proxy(
    interface = "org.freedesktop.portal.RemoteDesktop",
    default_service = "org.freedesktop.portal.Desktop",
    default_path = "/org/freedesktop/portal/desktop"
)]
trait RemoteDesktop {
    fn create_session(&self, options: Options<'_>) -> zbus::Result<OwnedObjectPath>;
    fn select_devices(
        &self,
        session: &OwnedObjectPath,
        options: Options<'_>,
    ) -> zbus::Result<OwnedObjectPath>;
    fn start(
        &self,
        session: &OwnedObjectPath,
        parent: &str,
        options: Options<'_>,
    ) -> zbus::Result<OwnedObjectPath>;
    #[zbus(name = "ConnectToEIS")]
    fn connect_to_eis(
        &self,
        session: &OwnedObjectPath,
        options: Options<'_>,
    ) -> zbus::Result<zvariant::OwnedFd>;
    fn notify_pointer_motion_absolute(
        &self,
        session: &OwnedObjectPath,
        options: Options<'_>,
        stream: u32,
        x: f64,
        y: f64,
    ) -> zbus::Result<()>;
    fn notify_pointer_button(
        &self,
        session: &OwnedObjectPath,
        options: Options<'_>,
        code: i32,
        state: u32,
    ) -> zbus::Result<()>;
    fn notify_pointer_axis_discrete(
        &self,
        session: &OwnedObjectPath,
        options: Options<'_>,
        axis: u32,
        steps: i32,
    ) -> zbus::Result<()>;
    fn notify_keyboard_keysym(
        &self,
        session: &OwnedObjectPath,
        options: Options<'_>,
        key: i32,
        state: u32,
    ) -> zbus::Result<()>;
}
#[zbus::proxy(
    interface = "org.freedesktop.portal.ScreenCast",
    default_service = "org.freedesktop.portal.Desktop",
    default_path = "/org/freedesktop/portal/desktop"
)]
trait ScreenCast {
    fn select_sources(
        &self,
        session: &OwnedObjectPath,
        options: Options<'_>,
    ) -> zbus::Result<OwnedObjectPath>;
    #[zbus(name = "OpenPipeWireRemote")]
    fn open_pipe_wire_remote(
        &self,
        session: &OwnedObjectPath,
        options: Options<'_>,
    ) -> zbus::Result<zvariant::OwnedFd>;
}

/// Supply a stable desktop/profile key. Encode unsafe bytes injectively to
/// prevent traversal and aliases, preserving the existing gnome-portal-token.
pub fn token_filename(desktop: &str) -> String {
    use fmt::Write;
    let mut name = String::new();
    for b in desktop.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_') {
            name.push(b as char);
        } else {
            write!(name, "%{b:02x}").unwrap();
        }
    }
    name.push_str("-portal-token");
    name
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortalStreamInfo {
    pub node_id: u32,
    pub pipewire_serial: Option<u64>,
    pub width: u32,
    pub height: u32,
    pub source_type: Option<u32>,
}
pub fn matches_pipewire_serial(expected: Option<u64>, actual: Option<u64>) -> bool {
    expected.is_none() || expected == actual
}

fn parse_stream(values: &mut Properties) -> Result<PortalStreamInfo> {
    let streams = values
        .remove("streams")
        .ok_or(PortalError::DevicesMissing)?;
    let mut streams = Vec::<(u32, Properties)>::try_from(streams)?;
    let (node_id, mut props) = streams.pop().ok_or(PortalError::DevicesMissing)?;
    if !streams.is_empty() || node_id == u32::MAX {
        return Err(PortalError::Other("invalid portal stream selection".into()));
    }
    // The optional opaque string "id" is NOT a PipeWire object serial.
    let pipewire_serial = props
        .remove("pipewire-serial")
        .map(u64::try_from)
        .transpose()?;
    let source_type = props.remove("source_type").map(u32::try_from).transpose()?;
    let (width, height) = match props
        .remove("size")
        .map(<(i32, i32)>::try_from)
        .transpose()?
    {
        Some((w, h)) if w > 0 && h > 0 => (w as u32, h as u32),
        None => (0, 0),
        _ => return Err(PortalError::Other("invalid portal stream size".into())),
    };
    Ok(PortalStreamInfo {
        node_id,
        pipewire_serial,
        width,
        height,
        source_type,
    })
}

fn token() -> String {
    format!("wisp{}", uuid::Uuid::new_v4().simple())
}
fn handle_path(sender: &str, kind: &str, token: &str) -> String {
    let sender = sender.trim_start_matches(':').replace('.', "_");
    format!("{PATH}/{kind}/{sender}/{token}")
}
fn options(handle: &str) -> Options<'_> {
    HashMap::from([("handle_token", Value::from(handle))])
}

fn disconnected() -> PortalError {
    PortalError::Unavailable("desktop portal connection lost".into())
}
/// Fails when the D-Bus connection ends, which says nothing about the session.
async fn next_signal(
    stream: &mut (impl Stream<Item = zbus::Message> + Unpin),
) -> Result<zbus::Message> {
    poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx))
        .await
        .ok_or_else(disconnected)
}
/// Only a real signal counts. Dropping `tx` tells readers that monitoring ended.
async fn watch_closed(
    mut signals: impl Stream<Item = zbus::Message> + Unpin,
    tx: watch::Sender<bool>,
) {
    if next_signal(&mut signals).await.is_ok() {
        tx.send_replace(true);
    }
}
/// Resolves to `Closed` when the portal closes the session, or to another error
/// when Wisp can no longer tell.
pub async fn session_end(mut closed: watch::Receiver<bool>) -> PortalError {
    match closed.wait_for(|v| *v).await {
        Ok(_) => PortalError::Closed,
        Err(_) => disconnected(),
    }
}
async fn bounded<T>(duration: Duration, work: impl Future<Output = Result<T>>) -> Result<T> {
    timeout(duration, work)
        .await
        .map_err(|_| PortalError::Timeout)?
}

fn device_options<'a>(handle: &'a str, restore: &'a str) -> Options<'a> {
    let mut opts = options(handle);
    opts.insert("types", Value::U32(3));
    opts.insert("persist_mode", Value::U32(2));
    if !restore.is_empty() {
        opts.insert("restore_token", Value::from(restore));
    }
    opts
}

async fn consent(
    start: impl Future<Output = Result<Properties>>,
    restoring: bool,
    again: bool,
    asking: &mut impl FnMut(bool),
) -> Result<Properties> {
    if !restoring {
        asking(again);
        return start.await;
    }
    tokio::pin!(start);
    tokio::select! {
        biased;
        result = &mut start => result,
        _ = sleep(Duration::from_secs(1)) => {
            asking(again);
            start.await
        }
    }
}

fn parse_grant(mut values: Properties) -> Result<(u32, PortalStreamInfo, String)> {
    let devices = values
        .remove("devices")
        .map(u32::try_from)
        .transpose()?
        .unwrap_or(0);
    if devices & 3 != 3 {
        return Err(PortalError::DevicesMissing);
    }
    let stream = parse_stream(&mut values)?;
    let restore_token = values
        .remove("restore_token")
        .map(String::try_from)
        .transpose()?
        .unwrap_or_default();

    Ok((devices, stream, restore_token))
}

struct Client {
    bus: Connection,
    sender: String,
    rd: RemoteDesktopProxy<'static>,
    sc: ScreenCastProxy<'static>,
}

impl Client {
    async fn connect() -> Result<Self> {
        let bus = Connection::session().await?;
        let sender = bus.unique_name().ok_or_else(disconnected)?.to_string();
        let rd = RemoteDesktopProxy::new(&bus).await?;
        let sc = ScreenCastProxy::new(&bus).await?;
        Ok(Self {
            bus,
            sender,
            rd,
            sc,
        })
    }

    /// The method future stays unpolled until the match rule is installed.
    async fn request(
        &self,
        handle: &str,
        call: impl Future<Output = zbus::Result<OwnedObjectPath>>,
        limit: Duration,
    ) -> Result<Properties> {
        bounded(limit, async {
            let path = handle_path(&self.sender, "request", handle);
            let request = Proxy::new(
                &self.bus,
                NAME,
                path.as_str(),
                "org.freedesktop.portal.Request",
            )
            .await?;
            let mut replies = request.receive_signal("Response").await?;
            let actual = timeout(SETUP, call)
                .await
                .map_err(|_| PortalError::Timeout)??;
            if actual.as_str() != path {
                return Err(PortalError::Other("unexpected request handle".into()));
            }
            let reply = next_signal(&mut replies).await?;
            let (code, values): (u32, Properties) = reply.body().deserialize()?;
            match code {
                0 => Ok(values),
                1 => Err(PortalError::Denied),
                _ => Err(PortalError::Other("portal request failed".into())),
            }
        })
        .await
    }

    async fn create(&self) -> Result<SessionHandle> {
        let id = token();
        let path = handle_path(&self.sender, "session", &id);
        let proxy = Proxy::new(
            &self.bus,
            NAME,
            path.clone(),
            "org.freedesktop.portal.Session",
        )
        .await?;
        let closed = proxy.receive_signal("Closed").await?;
        let (tx, rx) = watch::channel(false);
        let monitor = tokio::spawn(watch_closed(closed, tx));
        let session = SessionHandle {
            proxy: Some(proxy),
            path: OwnedObjectPath::try_from(path.clone())?,
            monitor,
            closed: rx,
        };
        let handle = token();
        let mut opts = options(&handle);
        opts.insert("session_handle_token", Value::from(id.as_str()));
        let mut response = self
            .request(&handle, self.rd.create_session(opts), SETUP)
            .await?;
        let returned = response
            .remove("session_handle")
            .ok_or_else(|| PortalError::Other("missing session handle".into()))?;
        // Portal implementations historically returned a string instead of an object path.
        if !matches!(&*returned, Value::Str(s) if s.as_str() == path)
            && !matches!(&*returned, Value::ObjectPath(p) if p.as_str() == path)
        {
            return Err(PortalError::Other("unexpected session handle".into()));
        }
        Ok(session)
    }

    async fn negotiate(
        &self,
        path: &OwnedObjectPath,
        restore: &str,
        again: bool,
        asking: &mut impl FnMut(bool),
    ) -> Result<PortalGrant> {
        let handle = token();
        let opts = device_options(&handle, restore);
        self.request(&handle, self.rd.select_devices(path, opts), SETUP)
            .await?;
        let handle = token();
        let mut opts = options(&handle);
        opts.insert("types", Value::U32(1));
        opts.insert("multiple", Value::Bool(false));
        opts.insert("cursor_mode", Value::U32(1));
        self.request(&handle, self.sc.select_sources(path, opts), SETUP)
            .await?;
        let handle = token();
        let start = self.request(&handle, self.rd.start(path, "", options(&handle)), CONSENT);
        let values = consent(start, !restore.is_empty(), again, asking).await?;
        let (devices, stream, restore_token) = parse_grant(values)?;
        let fd = timeout(SETUP, self.sc.open_pipe_wire_remote(path, Options::new()))
            .await
            .map_err(|_| PortalError::Timeout)??;
        Ok(PortalGrant {
            devices,
            stream,
            restore_token,
            fd: fd.into(),
        })
    }
}

struct SessionHandle {
    proxy: Option<Proxy<'static>>,
    path: OwnedObjectPath,
    monitor: tokio::task::JoinHandle<()>,
    closed: watch::Receiver<bool>,
}
async fn close_proxy(proxy: Proxy<'static>) -> Result<()> {
    bounded(Duration::from_secs(1), async {
        Ok(proxy.call("Close", &()).await?)
    })
    .await
}
impl SessionHandle {
    async fn request_close(&mut self) -> Result<()> {
        let proxy = self.proxy.take().expect("session close already requested");
        close_proxy(proxy).await.map_err(|error| match error {
            PortalError::Timeout => PortalError::Unavailable(
                "desktop portal did not acknowledge closing the session".into(),
            ),
            error => error,
        })
    }

    async fn close(mut self) {
        self.monitor.abort();
        let _ = self.request_close().await;
    }
}
impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.monitor.abort();
        if !*self.closed.borrow()
            && let Some(proxy) = self.proxy.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(close_proxy(proxy));
        }
    }
}
pub(super) async fn until_closed<T>(
    closed: watch::Receiver<bool>,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        end=session_end(closed)=>Err(end),
        result=work=>result,
    }
}

/// Replace the profile's private (0600) token atomically on success. An empty
/// token means delete the previous credential. Never log this grant.
pub struct PortalGrant {
    pub devices: u32,
    pub stream: PortalStreamInfo,
    pub restore_token: String,
    pub fd: OwnedFd,
}
// An empty OnceLock is Unselected. Claim the session before polling D-Bus,
// even when the call fails or is cancelled before a reply arrives.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InputTransport {
    Eis,
    Notify,
}

#[derive(Default)]
struct Transport(OnceLock<InputTransport>);

impl Transport {
    fn eis(&self) -> Result<()> {
        self.0
            .set(InputTransport::Eis)
            .map_err(|_| PortalError::Other("Portal input transport already selected".into()))
    }
    fn notify(&self) -> Result<()> {
        if *self.0.get_or_init(|| InputTransport::Notify) == InputTransport::Eis {
            return Err(PortalError::Other(
                "Refusing to mix Notify* and EIS on the same portal session".into(),
            ));
        }
        Ok(())
    }
}

pub struct PortalSession {
    transport: Transport,
    handle: SessionHandle,
    rd: RemoteDesktopProxy<'static>,
    stream: PortalStreamInfo,
    held_buttons: BTreeSet<u32>,
    warmed: bool,
}

impl PortalSession {
    /// `asking(true)` signals a fresh prompt after an incomplete grant.
    /// Discard the saved token at that point or on DevicesMissing. Only the
    /// final grant may supply a replacement.
    pub async fn start(
        mut restore: &str,
        mut asking: impl FnMut(bool),
    ) -> Result<(Self, PortalGrant)> {
        let client = bounded(SETUP, Client::connect()).await?;
        for attempt in 0..TRIES {
            let handle = bounded(SETUP, client.create()).await?;
            let grant = until_closed(
                handle.closed.clone(),
                client.negotiate(&handle.path, restore, attempt > 0, &mut asking),
            )
            .await;
            match grant {
                Ok(grant) => {
                    return Ok((
                        Self {
                            handle,
                            transport: Transport::default(),
                            rd: client.rd,
                            stream: grant.stream,
                            held_buttons: BTreeSet::new(),
                            warmed: false,
                        },
                        grant,
                    ));
                }
                Err(PortalError::Closed) => return Err(PortalError::Closed),
                Err(PortalError::DevicesMissing) => {
                    let mut handle = handle;
                    until_closed(handle.closed.clone(), handle.request_close()).await?;
                    restore = "";
                }
                Err(e) => {
                    handle.close().await;
                    return Err(e);
                }
            }
        }
        Err(PortalError::DevicesMissing)
    }
    /// Becomes true when the portal closes the session. The sender is dropped
    /// without that when the signal stream ends.
    pub fn closed(&self) -> watch::Receiver<bool> {
        self.handle.closed.clone()
    }

    pub async fn connect_to_eis(&self) -> Result<OwnedFd> {
        self.transport.eis()?;
        until_closed(self.closed(), async {
            Ok(self
                .rd
                .connect_to_eis(&self.handle.path, Options::new())
                .await?
                .into())
        })
        .await
    }

    async fn notify(&self, call: impl Future<Output = zbus::Result<()>>) -> Result<()> {
        self.transport.notify()?;
        until_closed(
            self.closed(),
            bounded(Duration::from_secs(2), async { Ok(call.await?) }),
        )
        .await
    }
    /// Coordinates are zero-based cells in Wisp's normalized 1000×1000 grid.
    pub async fn motion(&self, x: u32, y: u32) -> Result<()> {
        self.transport.notify()?;
        let s = self.stream;
        if x >= 1000 || y >= 1000 || s.width == 0 || s.height == 0 {
            return Err(PortalError::Other(
                "invalid motion coordinates or stream size".into(),
            ));
        }
        let scale = |v: u32, size: u32| (2 * v + 1) as f64 * size as f64 / 2000.;
        self.notify(self.rd.notify_pointer_motion_absolute(
            &self.handle.path,
            Options::new(),
            s.node_id,
            scale(x, s.width),
            scale(y, s.height),
        ))
        .await
    }
    pub async fn button(&mut self, code: u32, down: bool) -> Result<()> {
        self.transport.notify()?;
        let button =
            i32::try_from(code).map_err(|_| PortalError::Other("invalid button".into()))?;
        // A timed-out press may still have reached the compositor.
        if down {
            self.held_buttons.insert(code);
        }
        self.notify(self.rd.notify_pointer_button(
            &self.handle.path,
            Options::new(),
            button,
            down.into(),
        ))
        .await?;
        if !down {
            self.held_buttons.remove(&code);
        }
        Ok(())
    }
    pub async fn release_all_buttons(&mut self) -> Result<()> {
        let mut result = Ok(());
        for code in self.held_buttons.clone() {
            result = result.and(self.button(code, false).await);
        }
        result
    }
    pub async fn scroll(&self, steps: i32) -> Result<()> {
        self.transport.notify()?;
        self.notify(self.rd.notify_pointer_axis_discrete(
            &self.handle.path,
            Options::new(),
            0,
            steps,
        ))
        .await
    }
    async fn key(&self, key: i32, down: bool) -> Result<()> {
        self.notify(self.rd.notify_keyboard_keysym(
            &self.handle.path,
            Options::new(),
            key,
            down.into(),
        ))
        .await
    }
    async fn chord(&self, keys: &[i32]) -> Result<()> {
        let mut result = Ok(());
        let mut pressed = 0;
        for &key in keys {
            pressed += 1;
            result = self.key(key, true).await;
            if result.is_err() {
                break;
            }
        }
        for &key in keys[..pressed].iter().rev() {
            result = result.and(self.key(key, false).await);
        }
        result
    }
    async fn warm_up(&mut self) -> Result<()> {
        if !self.warmed {
            self.chord(&[0xffe1]).await?;
            sleep(Duration::from_millis(200)).await;
            self.warmed = true;
        }
        Ok(())
    }
    pub async fn keys(&mut self, keys: &[i32]) -> Result<()> {
        self.transport.notify()?;
        self.warm_up().await?;
        self.chord(keys).await
    }
    /// Check cancellation and focus immediately before each character.
    pub async fn text(&mut self, keys: &[i32], mut may_type: impl FnMut() -> bool) -> Result<()> {
        self.transport.notify()?;
        self.warm_up().await?;
        sleep(Duration::from_millis(50)).await;
        for key in keys {
            if !may_type() {
                return Err(PortalError::Other("typing cancelled".into()));
            }
            self.chord(std::slice::from_ref(key)).await?;
        }
        Ok(())
    }
    /// For replacement only: the caller must keep monitoring until this succeeds.
    pub(super) async fn request_close(&mut self) -> Result<()> {
        self.handle.request_close().await
    }

    /// The desktop lets go of any input still held.
    pub async fn close(self) {
        self.handle.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transport_is_irreversible_even_if_dbus_fails() {
        let transport = Transport::default();
        transport.eis().unwrap();
        assert!(transport.eis().is_err());
        assert_eq!(
            transport.notify(),
            Err(PortalError::Other(
                "Refusing to mix Notify* and EIS on the same portal session".into()
            ))
        );
        let transport = Transport::default();
        transport.notify().unwrap();
        transport.notify().unwrap();
        assert!(transport.eis().is_err());
    }

    fn streams(items: Vec<(u32, Properties)>) -> Properties {
        Properties::from([(
            "streams".into(),
            OwnedValue::try_from(Value::from(items)).unwrap(),
        )])
    }
    #[test]
    fn handles_and_profile_names() {
        assert_eq!(
            handle_path(":1.42", "request", "wisp123"),
            "/org/freedesktop/portal/desktop/request/1_42/wisp123"
        );
        assert_eq!(token_filename("gnome"), "gnome-portal-token");
        let profiles = [
            "gnome",
            "kde",
            "GNOME",
            "../gnome",
            "..%2fgnome",
            "a/b",
            "a_b",
            "",
        ];
        let names = profiles.map(token_filename);
        assert!(names.iter().all(|n| !n.contains('/') && !n.contains("..")));
        assert_eq!(BTreeSet::from(names).len(), profiles.len());
    }
    #[test]
    fn serial_and_size() {
        let props = Properties::from([
            ("pipewire-serial".into(), OwnedValue::from(u64::MAX - 1)),
            (
                "size".into(),
                OwnedValue::try_from(Value::from((1920i32, 1080i32))).unwrap(),
            ),
            ("source_type".into(), OwnedValue::from(1u32)),
        ]);
        assert_eq!(
            parse_stream(&mut streams(vec![(42, props)])).unwrap(),
            PortalStreamInfo {
                node_id: 42,
                pipewire_serial: Some(u64::MAX - 1),
                width: 1920,
                height: 1080,
                source_type: Some(1)
            }
        );
        let props = Properties::from([("id".into(), OwnedValue::from(zvariant::Str::from("123")))]);
        assert_eq!(
            parse_stream(&mut streams(vec![(7, props)])).unwrap(),
            PortalStreamInfo {
                node_id: 7,
                pipewire_serial: None,
                width: 0,
                height: 0,
                source_type: None
            }
        );
        assert!(matches_pipewire_serial(None, None));
        assert!(matches_pipewire_serial(None, Some(8)));
        assert!(matches_pipewire_serial(Some(8), Some(8)));
        assert!(!matches_pipewire_serial(Some(8), Some(7)));
        assert!(!matches_pipewire_serial(Some(8), None));
    }
    #[test]
    fn malformed_streams_fail_closed() {
        assert_eq!(
            parse_stream(&mut streams(vec![])),
            Err(PortalError::DevicesMissing)
        );
        assert_eq!(
            parse_stream(&mut Properties::new()),
            Err(PortalError::DevicesMissing)
        );
        for (key, v) in [
            ("pipewire-serial", Value::from("123")),
            ("size", Value::from((-1i32, 10i32))),
            ("source_type", Value::from(false)),
        ] {
            let props = Properties::from([(key.into(), OwnedValue::try_from(v).unwrap())]);
            assert!(parse_stream(&mut streams(vec![(42, props)])).is_err());
        }
        assert!(parse_stream(&mut streams(vec![(u32::MAX, Properties::new())])).is_err());
        assert!(
            parse_stream(&mut streams(vec![
                (1, Properties::new()),
                (2, Properties::new())
            ]))
            .is_err()
        );
    }
    #[tokio::test]
    async fn revocation_wins_over_ready_input() {
        let (tx, rx) = watch::channel(false);
        tx.send_replace(true);
        assert_eq!(
            until_closed(rx, async { Ok(()) }).await,
            Err(PortalError::Closed)
        );
        assert_eq!(
            bounded(Duration::ZERO, std::future::pending::<Result<()>>()).await,
            Err(PortalError::Timeout)
        );
    }

    #[tokio::test]
    async fn a_lost_connection_is_not_a_closed_session() {
        struct Signals(Option<zbus::Message>);
        impl Stream for Signals {
            type Item = zbus::Message;
            fn poll_next(
                mut self: Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<zbus::Message>> {
                std::task::Poll::Ready(self.0.take())
            }
        }
        let signal = zbus::Message::signal(PATH, "org.freedesktop.portal.Session", "Closed")
            .unwrap()
            .build(&())
            .unwrap();
        for (signals, end) in [
            (Signals(Some(signal)), PortalError::Closed),
            (Signals(None), disconnected()),
        ] {
            let (tx, rx) = watch::channel(false);
            watch_closed(signals, tx).await;
            assert_eq!(session_end(rx).await, end);
        }
    }

    #[test]
    fn device_options_and_rotated_grant_roundtrip() {
        let opts = device_options("request", "old");
        assert_eq!(opts.get("types"), Some(&Value::U32(3)));
        assert_eq!(opts.get("persist_mode"), Some(&Value::U32(2)));
        assert_eq!(opts.get("restore_token"), Some(&Value::from("old")));
        assert!(!device_options("request", "").contains_key("restore_token"));
        let mut values = streams(vec![(42, Properties::new())]);
        values.insert("devices".into(), OwnedValue::from(3u32));
        values.insert(
            "restore_token".into(),
            OwnedValue::from(zvariant::Str::from("rotated")),
        );
        let message = zbus::Message::signal(PATH, "org.freedesktop.portal.Request", "Response")
            .unwrap()
            .build(&(0u32, values))
            .unwrap();
        let (_, mut data): (u32, Properties) = message.body().deserialize().unwrap();
        let (_, info, rotated) = parse_grant(data.clone()).unwrap();
        assert_eq!((info.node_id, rotated.as_str()), (42, "rotated"));
        data.remove("restore_token");
        assert!(parse_grant(data.clone()).unwrap().2.is_empty());
        for devices in [0u32, 1, 2, 4] {
            data.insert("devices".into(), OwnedValue::from(devices));
            assert_eq!(parse_grant(data.clone()), Err(PortalError::DevicesMissing));
        }
    }

    #[tokio::test]
    async fn silent_restore_and_visible_retry() {
        let mut notices = Vec::new();
        for (restoring, again) in [(true, false), (false, false), (false, true)] {
            consent(
                async { Ok(Properties::new()) },
                restoring,
                again,
                &mut |v| notices.push(v),
            )
            .await
            .unwrap();
        }
        assert_eq!(notices, [false, true]);
    }
}
