//! GNOME capture and input through one xdg-desktop-portal RemoteDesktop session,
//! run by an isolated native worker. The session lives only while a Stream,
//! Mouse or Keyboard holds a lease, so GNOME's sharing indicator stays truthful.
//! Nothing here blocks: input is queued for the helper, and every wait is async,
//! so Stop never waits on the portal or a stalled helper.
use super::wayland::{Frame, Slot, downscale, scaled_size};
use crate::safe_message::SafeMessage;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, LazyLock, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

const CONSENT: &str = "GNOME's dialog got no answer. It may be behind other windows. \
Turn on Allow Remote Interaction, then Share.";
const DEVICES: &str = "Turn on Allow Remote Interaction in GNOME's dialog, then Share.";
const DENIED: &str = "Screen sharing was declined in GNOME's \"Remote Desktop\" dialog.";
const CLOSED: &str = "Screen sharing was stopped.";
const EXITED: &str = "Screen sharing helper exited";
const MAX_JSON: usize = 65_536;
const MAX_PAYLOAD: usize = 8192 * 8192 * 4;

// The watch channels have multiple readers. Share the original cause and
// reattach the typed context for each caller without parsing its wording.
#[derive(Clone, Debug)]
pub(super) struct Failure {
    cause: Arc<anyhow::Error>,
    message: Option<SafeMessage>,
}

impl Failure {
    pub(super) fn new(cause: anyhow::Error) -> Self {
        Self {
            cause: Arc::new(cause),
            message: None,
        }
    }

    fn with_message(mut self, message: SafeMessage) -> Self {
        self.message = Some(message);
        self
    }

    /// A session that was working broke.
    fn lost(cause: anyhow::Error) -> Self {
        Self::new(cause).with_message(SafeMessage::SHARING_LOST)
    }

    pub(super) fn error(&self) -> anyhow::Error {
        let cause = anyhow::Error::new(self.clone());
        match self.message {
            Some(message) => cause.context(message),
            None => cause,
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.cause.fmt(f)
    }
}

impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause.source()
    }
}

enum Phase {
    Starting,
    Ready,
    Failed(Failure),
}

#[derive(Deserialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Message {
    Started {
        token: String,
        #[serde(default)]
        input: Option<String>,
        #[serde(default)]
        unicode_text: bool,
    },
    Failed {
        code: String,
        detail: Option<String>,
    },
    Frame {
        width: u32,
        height: u32,
        time: u64,
    },
    Keep(u64),
    Done {
        id: u64,
        error: Option<String>,
    },
    /// Video or input just failed. `Closed` or `Failed` follows with the reason.
    Lost,
    Closed,
    /// The permission dialog is open. True when an earlier answer left input off.
    Asking(bool),
}

/// `<u32 LE json length><u32 LE payload length><json><payload>`; `None` at a clean end.
fn read_message(reader: &mut impl Read) -> Result<Option<(Message, Vec<u8>)>> {
    let mut header = [0; 8];
    let mut filled = 0;
    while filled < header.len() {
        match reader.read(&mut header[filled..])? {
            0 if filled == 0 => return Ok(None),
            0 => bail!("Truncated message from the screen sharing helper"),
            n => filled += n,
        }
    }
    let json_len = u32::from_le_bytes(header[..4].try_into()?) as usize;
    let payload_len = u32::from_le_bytes(header[4..].try_into()?) as usize;
    if json_len > MAX_JSON || payload_len > MAX_PAYLOAD {
        bail!("Oversized message from the screen sharing helper");
    }
    let mut json = vec![0; json_len];
    let mut payload = vec![0; payload_len];
    reader
        .read_exact(&mut json)
        .and_then(|()| reader.read_exact(&mut payload))
        .context("Truncated message from the screen sharing helper")?;
    let message =
        serde_json::from_slice(&json).context("Invalid message from the screen sharing helper")?;
    Ok(Some((message, payload)))
}

/// Convert a CLOCK_MONOTONIC stamp, never later than the stamp itself.
fn instant(ns: u64) -> Instant {
    let now = Instant::now();
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    let clock = t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64;
    now.checked_sub(Duration::from_nanos(clock.saturating_sub(ns)))
        .unwrap_or(now)
}

static CURRENT: Mutex<Weak<Session>> = Mutex::new(Weak::new());
type Ended = watch::Sender<Option<Notice>>;
static ENDED: LazyLock<Ended> = LazyLock::new(|| watch::channel(None).0);

#[derive(Clone)]
struct Reason {
    stopped: bool,
    failure: Failure,
}

type Input = mpsc::UnboundedSender<Vec<u8>>;

/// A session ended. Its reason may arrive a moment later.
#[derive(Clone)]
struct Notice {
    /// Keeps the helper's input open until someone asks for the reason, even if
    /// the last lease goes first.
    input: Arc<Mutex<Option<Input>>>,
    reason: watch::Receiver<Option<Reason>>,
}

/// A session that ended while a task used it.
pub struct Loss {
    /// Keeps the helper running until it has said why. Dropping this stops it.
    _input: Option<Input>,
    reason: watch::Receiver<Option<Reason>>,
}

impl Loss {
    /// Whether the user or the desktop closed the session, and the error to report.
    pub async fn reason(mut self) -> (bool, anyhow::Error) {
        let known = timeout(
            Duration::from_secs(1),
            self.reason.wait_for(Option::is_some),
        )
        .await;
        match known.ok().and_then(Result::ok).as_deref() {
            Some(Some(reason)) => (reason.stopped, reason.failure.error()),
            _ => (false, Failure::lost(anyhow::anyhow!(EXITED)).error()),
        }
    }
}

/// Resolves as soon as a session still in use ends after this call, whether the user
/// stopped sharing or the session broke. A later lease would silently open a new
/// session with the saved permission, so the task must end here.
pub fn ended() -> impl Future<Output = Loss> {
    next_loss(ENDED.subscribe())
}

async fn next_loss(mut ended: watch::Receiver<Option<Notice>>) -> Loss {
    loop {
        if ended.changed().await.is_err() {
            // Nothing is left that could report a loss.
            return std::future::pending().await;
        }
        if let Some(notice) = &*ended.borrow_and_update() {
            return Loss {
                _input: notice.input.lock().unwrap().take(),
                reason: notice.reason.clone(),
            };
        }
    }
}

static ASKING: LazyLock<watch::Sender<Option<bool>>> = LazyLock::new(|| watch::channel(None).0);

pub fn asking() -> watch::Receiver<Option<bool>> {
    ASKING.subscribe()
}

fn token_path() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(
        state
            .join("wisp")
            .join(wisp_capture::portal_dbus::token_filename("gnome")),
    )
}

fn save_token(path: &PathBuf, token: &str) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = path.parent().context("Missing state directory")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    // NamedTempFile is created with mode 0600 and replaces the token atomically.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(token.as_bytes())?;
    file.persist(path)?;
    Ok(())
}

struct Shared {
    phase: watch::Sender<Phase>,
    frames: watch::Sender<Slot>,
    waiters: Mutex<HashMap<u64, oneshot::Sender<Result<()>>>>,
    child: Mutex<Child>,
    unicode_text: AtomicBool,
    /// Held while announcing, so nothing is announced after Wisp let go.
    released: Mutex<bool>,
    ended: Ended,
    reason: watch::Sender<Option<Reason>>,
    commands: mpsc::WeakUnboundedSender<Vec<u8>>,
    /// Held for `Notice`. Cleared with the helper if nobody takes it.
    input: Arc<Mutex<Option<Input>>>,
    token: Option<PathBuf>,
}

impl Shared {
    /// The session broke or could not be set up.
    fn fail(&self, mut failure: Failure) {
        if !matches!(*self.phase.borrow(), Phase::Starting) {
            failure.message = Some(SafeMessage::SHARING_LOST);
        }
        self.explain(Reason {
            stopped: false,
            failure: failure.clone(),
        });
        self.end(failure, false);
    }

    /// Keeps the first reason. The helper exits after it, which is not news.
    fn explain(&self, reason: Reason) {
        self.reason.send_if_modified(|known| {
            let first = known.is_none();
            if first {
                *known = Some(reason);
            }
            first
        });
    }

    fn end(&self, reason: Failure, closed: bool) {
        ASKING.send_replace(None);
        self.phase.send_if_modified(|phase| {
            let first = !matches!(phase, Phase::Failed(_));
            if first {
                // Setup failures already reach whoever waits for the session, but
                // closing it must end the task even before it is ready.
                // Announce a loss before any reader can see the failure.
                let released = self.released.lock().unwrap();
                if !*released && (closed || matches!(phase, Phase::Ready)) {
                    *self.input.lock().unwrap() = self.commands.upgrade();
                    self.ended.send_replace(Some(Notice {
                        input: self.input.clone(),
                        reason: self.reason.subscribe(),
                    }));
                }
                *phase = Phase::Failed(reason.clone());
            }
            first
        });
        let reason = match &*self.phase.borrow() {
            Phase::Failed(reason) => reason.clone(),
            _ => reason,
        };
        self.frames.send_replace(Some(Err(reason.clone())));
        for (_, waiter) in self.waiters.lock().unwrap().drain() {
            let _ = waiter.send(Err(reason.error()));
        }
    }

    fn kill(&self) {
        let _ = self.child.lock().unwrap().kill();
    }

    fn handle(&self, message: Message, payload: Vec<u8>) -> Result<(), Failure> {
        match message {
            Message::Started {
                token,
                unicode_text,
                ..
            } => {
                if let Some(path) = &self.token
                    && !token.is_empty()
                {
                    save_token(path, &token).map_err(|error| {
                        Failure::new(error).with_message(SafeMessage::SAVE_SHARING_PERMISSION)
                    })?;
                }
                ASKING.send_replace(None);
                self.unicode_text.store(unicode_text, Ordering::Release);
                self.phase.send_replace(Phase::Ready);
            }
            Message::Asking(again) => {
                if again && let Some(path) = &self.token {
                    let _ = std::fs::remove_file(path);
                }
                ASKING.send_replace(Some(again));
                // Wake `ready`, which gives each dialog its own time limit.
                self.phase.send_modify(|_| ());
            }
            Message::Failed { code, detail } => {
                let detail = detail.unwrap_or_default();
                let reason = match code.as_str() {
                    "timeout" => Failure::new(anyhow::anyhow!(CONSENT)),
                    "denied" => Failure::new(anyhow::anyhow!(DENIED)),
                    "devices" => {
                        // The remembered grant lacks input, so ask again next time.
                        if let Some(path) = &self.token {
                            let _ = std::fs::remove_file(path);
                        }
                        Failure::new(anyhow::anyhow!(DEVICES))
                    }
                    "missing" => Failure::new(anyhow::anyhow!("{detail}"))
                        .with_message(SafeMessage::PIPEWIRE),
                    _ => Failure::new(anyhow::anyhow!("Screen sharing failed ({code}: {detail})")),
                };
                self.fail(reason);
            }
            Message::Frame {
                width,
                height,
                time,
            } => {
                if !(1..=8192).contains(&width)
                    || !(1..=8192).contains(&height)
                    || payload.len() != (width * height * 4) as usize
                {
                    return Err(Failure::new(anyhow::anyhow!(
                        "Invalid frame from the screen sharing helper"
                    )));
                }
                let (w, h) = scaled_size(width, height);
                self.frames.send_replace(Some(Ok(Arc::new(Frame {
                    size: (w, h),
                    rgb: downscale(&payload, width, height, w, h, false),
                    started: instant(time),
                }))));
            }
            Message::Keep(time) => {
                let started = instant(time);
                self.frames.send_if_modified(|slot| match slot {
                    Some(Ok(frame)) if started > frame.started => {
                        *frame = Arc::new(Frame {
                            size: frame.size,
                            rgb: frame.rgb.clone(),
                            started,
                        });
                        true
                    }
                    _ => false,
                });
            }
            Message::Done { id, error } => {
                if let Some(waiter) = self.waiters.lock().unwrap().remove(&id) {
                    let result = match error {
                        Some(error) => Err(anyhow::anyhow!("The desktop rejected input ({error})")),
                        None => Ok(()),
                    };
                    let _ = waiter.send(result);
                }
            }
            Message::Lost => self.end(Failure::lost(anyhow::anyhow!("session lost")), false),
            Message::Closed => {
                let failure = Failure::new(anyhow::anyhow!(CLOSED));
                self.explain(Reason {
                    stopped: true,
                    failure: failure.clone(),
                });
                self.end(failure, true);
            }
        }
        Ok(())
    }
}

fn write_commands(mut stdin: ChildStdin, mut commands: mpsc::UnboundedReceiver<Vec<u8>>) {
    while let Some(line) = commands.blocking_recv() {
        if stdin.write_all(&line).is_err() {
            return;
        }
    }
}

fn read_replies(stdout: ChildStdout, shared: &Shared) {
    let mut reader = BufReader::with_capacity(1 << 20, stdout);
    let reason = loop {
        match read_message(&mut reader) {
            Ok(Some((message, payload))) => {
                if let Err(error) = shared.handle(message, payload) {
                    shared.kill();
                    break error;
                }
            }
            Ok(None) => break Failure::new(anyhow::anyhow!(EXITED)),
            Err(error) => {
                shared.kill();
                break Failure::new(error);
            }
        }
    };
    shared.fail(reason);
}

struct Session {
    shared: Arc<Shared>,
    commands: Input,
    ids: AtomicU64,
}

impl Session {
    fn spawn(command: &mut Command, token: Option<PathBuf>, ended: Ended) -> Result<Arc<Self>> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Cannot start the screen sharing helper")?;
        let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let saved = token
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default();
        let (commands, queue) = mpsc::unbounded_channel();
        let session = Arc::new(Self {
            shared: Arc::new(Shared {
                phase: watch::channel(Phase::Starting).0,
                frames: watch::channel(None).0,
                waiters: Mutex::default(),
                child: Mutex::new(child),
                unicode_text: AtomicBool::new(false),
                released: Mutex::new(false),
                ended,
                reason: watch::channel(None).0,
                commands: commands.downgrade(),
                input: Arc::default(),
                token,
            }),
            commands,
            ids: AtomicU64::new(0),
        });
        let shared = session.shared.clone();
        session.send(json!({"op": "start", "token": saved.trim()}));
        std::thread::spawn(move || write_commands(stdin, queue));
        std::thread::spawn(move || read_replies(stdout, &shared));
        Ok(session)
    }

    fn send(&self, command: Value) {
        let mut line = command.to_string().into_bytes();
        line.push(b'\n');
        // A failed session reports its reason through `ready` and `sync`.
        let _ = self.commands.send(line);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Dropping the queue ends the helper's input after anything already
        // queued, such as a button release. It then closes the portal session.
        // A helper that does not exit promptly is killed, which also ends the
        // session and makes GNOME release any input it still holds.
        *self.shared.released.lock().unwrap() = true;
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(1);
            while matches!(shared.child.lock().unwrap().try_wait(), Ok(None)) {
                if Instant::now() >= deadline {
                    let mut child = shared.child.lock().unwrap();
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            shared.input.lock().unwrap().take();
        });
    }
}

#[derive(Clone)]
pub struct Lease(Arc<Session>);

impl Lease {
    pub fn acquire() -> Result<Self> {
        let mut current = CURRENT.lock().unwrap();
        if let Some(session) = current.upgrade()
            && !matches!(*session.shared.phase.borrow(), Phase::Failed(_))
        {
            return Ok(Self(session));
        }
        let session = Session::spawn(
            Command::new(std::env::current_exe()?).arg("--internal-capture-worker"),
            token_path(),
            ENDED.clone(),
        )?;
        *current = Arc::downgrade(&session);
        Ok(Self(session))
    }

    /// Probe an existing session without starting a consent dialog.
    pub(super) fn current_supports_unicode_text() -> bool {
        let session = CURRENT.lock().unwrap().upgrade();
        session.is_some_and(|session| Self(session).supports_unicode_text())
    }

    pub fn supports_unicode_text(&self) -> bool {
        matches!(*self.0.shared.phase.borrow(), Phase::Ready)
            && self.0.shared.unicode_text.load(Ordering::Acquire)
    }

    pub fn frames(&self) -> watch::Receiver<Slot> {
        self.0.shared.frames.subscribe()
    }

    /// Waits for the permission dialog, which the helper bounds to 90 s each time it opens.
    pub async fn ready(&self) -> Result<()> {
        let mut phase = self.0.shared.phase.subscribe();
        loop {
            match &*phase.borrow_and_update() {
                Phase::Failed(reason) => return Err(reason.error()),
                Phase::Ready => return Ok(()),
                Phase::Starting => (),
            }
            timeout(Duration::from_secs(95), phase.changed())
                .await
                .context(CONSENT)??;
        }
    }

    pub fn send(&self, command: Value) {
        self.0.send(command);
    }

    /// Resolves once the helper has sent everything queued before it.
    pub async fn sync(&self) -> Result<()> {
        self.ready().await?;
        let id = self.0.ids.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.0.shared.waiters.lock().unwrap().insert(id, tx);
        if let Phase::Failed(reason) = &*self.0.shared.phase.borrow() {
            return Err(reason.error());
        }
        self.0.send(json!({"op": "sync", "id": id}));
        match timeout(Duration::from_secs(10), rx).await {
            Err(_) => bail!("Screen sharing helper stopped responding"),
            Ok(Err(_)) => bail!(EXITED),
            Ok(Ok(result)) => result,
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn message(json: &str, payload: &[u8]) -> Vec<u8> {
        let mut bytes = (json.len() as u32).to_le_bytes().to_vec();
        bytes.extend((payload.len() as u32).to_le_bytes());
        bytes.extend(json.as_bytes());
        bytes.extend(payload);
        bytes
    }

    #[test]
    fn framing_rejects_truncated_and_oversized_messages() {
        let mut stream = message(
            r#"{"frame":{"width":1,"height":1,"time":5}}"#,
            &[1, 2, 3, 4],
        );
        stream.extend(message(r#"{"closed":null}"#, &[]));
        stream.extend(message(r#"{"done":{"id":3,"error":null}}"#, &[]));
        let mut reader = stream.as_slice();
        assert_eq!(
            read_message(&mut reader).unwrap().unwrap(),
            (
                Message::Frame {
                    width: 1,
                    height: 1,
                    time: 5
                },
                vec![1, 2, 3, 4]
            )
        );
        assert_eq!(
            read_message(&mut reader).unwrap().unwrap().0,
            Message::Closed
        );
        assert_eq!(
            read_message(&mut reader).unwrap().unwrap().0,
            Message::Done { id: 3, error: None }
        );
        assert!(read_message(&mut reader).unwrap().is_none());

        let whole = message(r#"{"keep":9}"#, &[7; 16]);
        for cut in [3, 8, 12, whole.len() - 1] {
            let error = read_message(&mut &whole[..cut]).unwrap_err();
            assert!(error.to_string().contains("Truncated"), "{cut}: {error}");
        }
        let mut huge = ((MAX_JSON + 1) as u32).to_le_bytes().to_vec();
        huge.extend(0u32.to_le_bytes());
        assert!(
            read_message(&mut huge.as_slice())
                .unwrap_err()
                .to_string()
                .contains("Oversized")
        );
        let mut huge = 2u32.to_le_bytes().to_vec();
        huge.extend(((MAX_PAYLOAD + 1) as u32).to_le_bytes());
        assert!(
            read_message(&mut huge.as_slice())
                .unwrap_err()
                .to_string()
                .contains("Oversized")
        );
        assert!(read_message(&mut message("[1]", &[]).as_slice()).is_err());
    }

    /// A Python stand-in for the helper. It records every command it receives.
    pub(in super::super) fn fake(body: &str, log: &std::path::Path) -> Lease {
        fake_with(body, log, None, watch::channel(None).0)
    }

    fn fake_with(body: &str, log: &std::path::Path, token: Option<PathBuf>, ended: Ended) -> Lease {
        let script = format!(
            r#"
import json, struct, sys, time
def send(m, p=b""):
    d = json.dumps(m).encode()
    sys.stdout.buffer.write(struct.pack("<II", len(d), len(p)) + d + p); sys.stdout.buffer.flush()
log = open({log:?}, "a", buffering=1)
{body}
"#
        );
        Lease(
            Session::spawn(
                Command::new("/usr/bin/python3").args(["-I", "-c", &script]),
                token,
                ended,
            )
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn setup_failures_keep_context_and_diagnostics_for_each_reader() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        for (body, message) in [
            (
                r#"send({"started":{"token":"new"}})"#,
                SafeMessage::SAVE_SHARING_PERMISSION,
            ),
            (
                r#"send({"failed":{"code":"missing","detail":"libpipewire-0.3.so.0 token=planted-token"}})"#,
                SafeMessage::PIPEWIRE,
            ),
        ] {
            // The log is a regular file, so it cannot contain a token file.
            let lease = fake_with(
                body,
                &log,
                Some(log.join("permission")),
                watch::channel(None).0,
            );
            let error = lease.ready().await.unwrap_err();
            assert!(error.chain().count() >= 2);
            if body.contains("missing") {
                assert!(format!("{error:#}").contains("token=planted-token"));
            }
            let mut frames = lease.frames();
            let frame = timeout(Duration::from_secs(2), frames.wait_for(Option::is_some))
                .await
                .unwrap()
                .unwrap();
            let Some(Err(failure)) = &*frame else {
                panic!("expected a capture failure")
            };
            let frame_error = failure.error();
            drop(frame);
            for error in [error, lease.sync().await.unwrap_err(), frame_error] {
                assert_eq!(
                    crate::speech::error_reply(&error),
                    format!("Error: {message}")
                );
            }
        }
    }

    #[tokio::test]
    async fn losing_a_session_in_use_ends_the_task_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let ready = r#"send({"started":{"token":""}}); "#;
        let broken = SafeMessage::SHARING_LOST.to_string();
        for (setup, end, stopped, message, detail) in [
            (ready, r#"send({"closed":None})"#, true, CLOSED, CLOSED),
            // Revoked while input was still being set up.
            ("", r#"send({"closed":None})"#, true, CLOSED, CLOSED),
            (
                ready,
                r#"send({"failed":{"code":"capture","detail":"portal video node removed"}})"#,
                false,
                &broken,
                "portal video node removed",
            ),
            (ready, "sys.exit(0)", false, &broken, EXITED),
        ] {
            let (tx, rx) = watch::channel(None);
            let lease = fake_with(
                &format!(
                    "sys.stdin.readline()\n{setup}sys.stdin.readline()\n{end}\nsys.stdin.read()"
                ),
                &log,
                None,
                tx,
            );
            if !setup.is_empty() {
                lease.ready().await.unwrap();
            }
            let waiting = next_loss(rx);
            lease.send(json!({"op": "end"}));
            let loss = timeout(Duration::from_secs(5), waiting).await.unwrap();
            let (was_stopped, error) = loss.reason().await;
            assert_eq!((was_stopped, error.to_string()), (stopped, message.into()));
            assert!(format!("{error:#}").contains(detail), "{error:#}");
        }
    }

    #[tokio::test]
    async fn a_loss_is_announced_before_its_reason_and_outlives_the_lease() {
        let dir = tempfile::tempdir().unwrap();
        let closed = r#"send({"closed":None})"#;
        let failed = r#"send({"failed":{"code":"input","detail":"gone"}})"#;
        // `late` lets go of the last lease before anyone hears of the loss.
        for (reason, stopped, late) in [
            (closed, true, false),
            (failed, false, false),
            (closed, true, true),
        ] {
            let log = dir.path().join(format!("log{stopped}{late}"));
            let (tx, rx) = watch::channel(None);
            let lease = fake_with(
                &format!(
                    r#"
sys.stdin.readline(); send({{"started":{{"token":""}}}}); sys.stdin.readline()
send({{"lost":None}}); time.sleep(0.3)
import select
if select.select([sys.stdin], [], [], 0)[0]: print("input ended", file=log)
{reason}
sys.stdin.read(); print("done", file=log)
"#
                ),
                &log,
                None,
                tx,
            );
            lease.ready().await.unwrap();
            let waiting = next_loss(rx);
            lease.send(json!({"op": "end"}));
            if late {
                let mut phase = lease.0.shared.phase.subscribe();
                let failed = phase.wait_for(|p| matches!(p, Phase::Failed(_)));
                drop(timeout(Duration::from_secs(5), failed).await.unwrap());
            }
            let lease = Some(lease).filter(|_| !late);
            let loss = timeout(Duration::from_secs(5), waiting).await.unwrap();
            assert!(loss.reason.borrow().is_none());
            // The task is over, but the helper may still explain itself.
            if let Some(lease) = lease {
                assert!(lease.ready().await.is_err());
            }
            assert_eq!(loss.reason().await.0, stopped);
            let start = Instant::now();
            while !std::fs::read_to_string(&log).unwrap().contains("done") {
                assert!(start.elapsed() < Duration::from_secs(5));
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(std::fs::read_to_string(&log).unwrap(), "done\n");
        }
    }

    #[tokio::test]
    async fn setup_failures_and_released_sessions_end_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let (tx, rx) = watch::channel(None);
        for (body, message) in [
            (r#"send({"failed":{"code":"denied"}})"#, DENIED),
            (r#"send({"failed":{"code":"timeout"}})"#, CONSENT),
            (r#"send({"failed":{"code":"devices"}})"#, DEVICES),
            ("", EXITED),
        ] {
            let lease = fake_with(body, &log, None, tx.clone());
            assert_eq!(lease.ready().await.unwrap_err().to_string(), message);
        }
        for end in [r#"send({"closed":None})"#, r#"send({"lost":None})"#] {
            let released = fake_with(
                &format!(r#"send({{"started":{{"token":""}}}}); sys.stdin.read(); {end}"#),
                &log,
                None,
                tx.clone(),
            );
            released.ready().await.unwrap();
            let mut phase = released.0.shared.phase.subscribe();
            drop(released);
            timeout(
                Duration::from_secs(5),
                phase.wait_for(|p| matches!(p, Phase::Failed(_))),
            )
            .await
            .unwrap()
            .unwrap();
        }
        assert!(rx.borrow().is_none());
    }

    #[tokio::test]
    async fn frames_and_keepalives_never_claim_newer_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let lease = fake(
            r#"
sys.stdin.readline()
send({"started": {"token": ""}})
now = time.monotonic_ns()
send({"frame": {"width": 2, "height": 1, "time": now - 50_000_000}}, bytes([0, 0, 255, 0] * 2))
send({"keep": now - 80_000_000})
time.sleep(0.05)
send({"keep": time.monotonic_ns()})
sys.stdin.readline()
"#,
            &dir.path().join("log"),
        );
        let mut frames = lease.frames();
        lease.ready().await.unwrap();
        let first = frames
            .wait_for(|slot| matches!(slot, Some(Ok(_))))
            .await
            .unwrap()
            .clone()
            .unwrap()
            .unwrap();
        assert_eq!((first.size, &first.rgb[..3]), ((2, 1), &[255, 0, 0][..]));
        assert!(first.started <= Instant::now() - Duration::from_millis(50));
        frames.mark_unchanged();
        // An older keepalive must not move the stamp; the newer one does.
        frames.changed().await.unwrap();
        let kept = frames.borrow().clone().unwrap().unwrap();
        assert!(kept.started > first.started && kept.rgb == first.rgb);
    }

    #[tokio::test]
    async fn sync_reports_errors_failures_and_a_dead_helper() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let lease = fake(
            r#"
for line in sys.stdin:
    op = json.loads(line)
    if op["op"] == "start": send({"started": {"token": ""}})
    if op["op"] == "sync" and op["id"] < 2: send({"done": {"id": op["id"], "error": "bad" if op["id"] else None}})
    if op["op"] == "sync" and op["id"] == 2: send({"failed": {"code": "denied"}})
"#,
            &log,
        );
        lease.sync().await.unwrap();
        assert!(lease.sync().await.unwrap_err().to_string().contains("bad"));
        for error in [
            lease.sync().await.unwrap_err(),
            lease.ready().await.unwrap_err(),
        ] {
            assert_eq!(error.to_string(), SafeMessage::SHARING_LOST.to_string());
            assert!(format!("{error:#}").contains(DENIED));
        }

        let retried = fake(
            r#"
send({"asking": False}); time.sleep(0.05); send({"asking": True}); time.sleep(0.05)
send({"started": {"token": ""}}); sys.stdin.read()
"#,
            &log,
        );
        retried.ready().await.unwrap();

        let dead = fake("sys.exit(0)", &log);
        assert_eq!(dead.ready().await.unwrap_err().to_string(), EXITED);
        let liar = fake(
            r#"send({"frame": {"width": 2, "height": 2, "time": 0}}, b"\0" * 4); time.sleep(30)"#,
            &log,
        );
        assert!(
            liar.ready()
                .await
                .unwrap_err()
                .to_string()
                .contains("Invalid frame")
        );
    }

    #[test]
    fn restore_token_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/wisp/gnome-portal-token");
        save_token(&path, "secret").unwrap();
        save_token(&path, "newer").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "newer");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            path.parent()
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
}
