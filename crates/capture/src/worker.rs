//! Isolated capture process. Only framed replies may be written to stdout.
use crate::{
    eis_input::EisClient,
    frame_slot::{FrameSlot, QUIET_NS, monotonic_now_ns},
    pipewire_video::PipeWireVideoStream,
    portal_dbus::{PortalError, PortalGrant, PortalSession, session_end, until_closed},
};
use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Write},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Command {
    Start {
        #[serde(default)]
        token: String,
    },
    Motion {
        x: u32,
        y: u32,
    },
    Button {
        code: u32,
        down: bool,
    },
    Release,
    Scroll {
        steps: i32,
    },
    Keys {
        keys: Vec<i32>,
    },
    Text {
        keys: Vec<i32>,
    },
    #[serde(alias = "text_utf8")]
    TextUtf8 {
        text: String,
    },
    Sync {
        id: u64,
    },
}

fn write_message(mut out: impl Write, value: Value, payload: &[u8]) -> Result<()> {
    let data = serde_json::to_vec(&value)?;
    out.write_all(&u32::try_from(data.len())?.to_le_bytes())?;
    out.write_all(&u32::try_from(payload.len())?.to_le_bytes())?;
    out.write_all(&data)?;
    out.write_all(payload)?;
    out.flush()?;
    Ok(())
}

fn send(value: Value) -> Result<()> {
    // Stdout's mutex covers both lengths, JSON, pixels and flush.
    write_message(io::stdout().lock(), value, &[])
}

fn failed(code: &str, detail: impl ToString) -> Result<()> {
    send(
        json!({"failed":{"code":code,"detail":detail.to_string().chars().take(200).collect::<String>()}}),
    )
}

fn portal_failure(error: PortalError) -> Result<()> {
    let code = match error {
        PortalError::Timeout => "timeout",
        PortalError::Denied => "denied",
        PortalError::DevicesMissing => "devices",
        PortalError::Closed => return send(json!({"closed":null})),
        PortalError::Unavailable(_) | PortalError::Other(_) => "error",
    };
    failed(code, error)
}

/// Why a running session ended.
enum End {
    /// Wisp is done with it, or the reason was already sent.
    Done,
    /// The portal said the session was closed.
    Closed,
    /// Video or input failed first, with a code and detail.
    Lost(&'static str, String),
}

/// How long to let go of input and wait for the session's own signal after a failure.
/// The daemon waits 1 s for the reason.
const GRACE: Duration = Duration::from_millis(500);

/// The desktop ends the session and removes its video and input at nearly the same time.
/// When one of those fails first, give the session's own signal a moment to arrive,
/// so a stop by the user is never reported as a broken stream.
async fn closed_soon(closed: watch::Receiver<bool>) -> Result<bool, PortalError> {
    match timeout(GRACE, session_end(closed)).await {
        Ok(PortalError::Closed) => Ok(true),
        Ok(error) => Err(error),
        Err(_) => Ok(false),
    }
}

/// Let go of held input while finding out whether the session itself was closed.
/// `None` when Wisp stopped listening first.
async fn explain<R>(
    release: impl Future<Output = R>,
    closed: watch::Receiver<bool>,
    eof: &mut oneshot::Receiver<()>,
) -> Option<bool> {
    tokio::select! {
        biased;
        (_, closed) = async { tokio::join!(timeout(GRACE, release), closed_soon(closed)) } => Some(closed == Ok(true)),
        _ = eof => None,
    }
}

fn forward(slot: &FrameSlot, now: u64, out: impl Write) -> Result<()> {
    let generation = slot.generation();
    if let Some(frame) = slot.take_latest() {
        let message =
            json!({"frame":{"width":frame.width,"height":frame.height,"time":frame.timestamp_ns}});
        if frame.generation == slot.generation() {
            write_message(out, message, &frame.bgrx)?;
        }
    } else if let Some(time) = slot.keepalive(generation, now)
        && slot.generation() == generation
    {
        write_message(out, json!({"keep":time}), &[])?;
    }
    Ok(())
}

async fn frames(slot: &FrameSlot) -> Result<()> {
    loop {
        forward(slot, monotonic_now_ns(), io::stdout().lock())?;
        tokio::time::sleep(Duration::from_nanos(QUIET_NS / 2)).await;
    }
}

async fn select_transport<S, E>(
    token: &str,
    limit: Duration,
    mut start: impl AsyncFnMut(&str) -> Result<(S, PortalGrant), PortalError>,
    monitor: impl FnOnce(&S) -> watch::Receiver<bool>,
    connect: impl AsyncFnOnce(&S, &PortalGrant) -> Result<E, PortalError>,
    close: impl AsyncFnOnce(&mut S) -> Result<(), PortalError>,
) -> Result<(S, PortalGrant, Option<E>), PortalError> {
    let (mut session, grant) = start(token).await?;
    let closed = monitor(&session);
    match timeout(
        limit,
        until_closed(closed.clone(), connect(&session, &grant)),
    )
    .await
    {
        Ok(Ok(client)) => return Ok((session, grant, Some(client))),
        Ok(Err(error @ (PortalError::Denied | PortalError::Closed))) => return Err(error),
        _ => {}
    }

    // A broken input connection can be recovered only if the original grant
    // was neither revoked nor lost and the portal acknowledges closing it.
    if closed_soon(closed.clone()).await? {
        return Err(PortalError::Closed);
    }
    until_closed(closed, close(&mut session)).await?;
    drop(session);
    let token = grant.restore_token;
    drop(grant.fd);
    let (session, grant) = start(&token).await?;
    Ok((session, grant, None))
}

async fn start(
    token: &str,
) -> Result<(PortalSession, PortalGrant, Option<EisClient>), PortalError> {
    select_transport(
        token,
        Duration::from_secs(3),
        async |token| {
            PortalSession::start(token, |again| {
                let _ = send(json!({"asking":again}));
            })
            .await
        },
        PortalSession::closed,
        async |session, grant| {
            let fd = session.connect_to_eis().await?;
            EisClient::connect(fd, grant.stream.width, grant.stream.height)
                .await
                .map_err(|_| PortalError::DevicesMissing)
        },
        PortalSession::request_close,
    )
    .await
}

fn printable(keys: &[i32]) -> Result<String, PortalError> {
    keys.iter()
        .map(|&k| match k {
            32..=126 => Ok(k as u8 as char),
            _ => Err(PortalError::Other("Expected printable ASCII text".into())),
        })
        .collect()
}

async fn release(
    session: &mut PortalSession,
    eis: &mut Option<EisClient>,
) -> Result<(), PortalError> {
    match eis {
        Some(client) => client.release_all_buttons(),
        None => session.release_all_buttons().await,
    }
}

/// The input connection also reports `Closed` when only it broke.
fn input_lost(error: PortalError) -> End {
    End::Lost(
        "input",
        match error {
            PortalError::Closed => "input connection lost".into(),
            error => error.to_string(),
        },
    )
}

async fn input(
    session: &mut PortalSession,
    eis: &mut Option<EisClient>,
    rx: &mut mpsc::Receiver<Command>,
) -> Result<End> {
    let mut error = None;
    loop {
        let command = tokio::select! {
            biased;
            result=async { match eis.as_mut(){
                Some(client)=>client.dispatch().await,
                None=>std::future::pending().await,
            }}=>{
                if let Err(e)=result{
                    return Ok(input_lost(e))
                }
                continue
            }
            cmd=rx.recv()=>match cmd { Some(cmd) if !rx.is_closed()=>cmd,_=>break }
        };
        let result = match command {
            Command::Start { .. } => {
                failed("protocol", "duplicate start")?;
                return Ok(End::Done);
            }
            Command::Motion { x, y } => match eis {
                Some(c) => c.motion(x, y),
                None => session.motion(x, y).await,
            },
            Command::Button { code, down } => match eis {
                Some(c) => c.button(code, down),
                None => session.button(code, down).await,
            },
            Command::Release => release(session, eis).await,
            Command::Scroll { steps } => match eis {
                Some(c) => c.scroll(steps),
                None => session.scroll(steps).await,
            },
            Command::Keys { keys } => match eis {
                Some(c) => c.keys(&keys),
                None => session.keys(&keys).await,
            },
            Command::Text { keys } => match printable(&keys) {
                Err(e) => Err(e),
                Ok(text) => match eis {
                    Some(c) => c.text(&text, || !rx.is_closed()).await,
                    None => session.text(&keys, || !rx.is_closed()).await,
                },
            },
            Command::TextUtf8 { text } => match eis {
                Some(c) => c.text(&text, || !rx.is_closed()).await,
                None => {
                    let keys: Vec<_> = text.chars().map(|c| c as i32).collect();
                    match printable(&keys) {
                        Ok(_) => session.text(&keys, || !rx.is_closed()).await,
                        Err(e) => Err(e),
                    }
                }
            },
            Command::Sync { id } => {
                send(json!({"done":{"id":id,"error":error.take()} }))?;
                continue;
            }
        };
        if let Err(e) = result {
            if e == PortalError::Closed {
                return Ok(input_lost(e));
            }
            error.get_or_insert_with(|| e.to_string());
        }
    }
    Ok(End::Done)
}

pub async fn run_capture_worker() -> Result<()> {
    // A dedicated reader avoids Tokio's uncancellable blocking stdin task
    // keeping the runtime alive after the portal closes. EOF must also bypass
    // pending commands, including a consent dialog or a long text operation.
    let (tx, mut rx) = mpsc::channel(1024);
    let (stop, mut eof) = oneshot::channel();
    std::thread::Builder::new()
        .name("capture-input".into())
        .spawn(move || {
            for line in io::stdin().lock().lines().map_while(Result::ok) {
                let Ok(command) = serde_json::from_str(&line) else {
                    break;
                };
                if tx.try_send(command).is_err() {
                    break;
                }
            }
            drop(tx);
            let _ = stop.send(());
        })?;
    let token = match rx.recv().await {
        Some(Command::Start { token }) => token,
        Some(_) => return failed("protocol", "expected start"),
        None => return Ok(()),
    };
    if let Err(e) = wisp_audio::pipewire_dl::api() {
        return failed("missing", e);
    }
    let (mut session, grant, mut eis) = tokio::select! {
        biased;
        _ = &mut eof => return Ok(()),
        result = start(&token) => match result {
            Ok(grant) => grant,
            Err(e) => return portal_failure(e),
        }
    };
    let slot = Arc::new(FrameSlot::new());
    let (failure, failed_stream) = oneshot::channel();
    let closed = session.closed();
    let stream = match PipeWireVideoStream::start(grant.fd, grant.stream, slot.clone(), failure) {
        Ok(stream) => stream,
        Err(e) => {
            drop(eis);
            session.close().await;
            return failed("capture", e);
        }
    };
    let end = async {
        send(json!({"started":{"devices":grant.devices,"token":grant.restore_token,
            "width":grant.stream.width,"height":grant.stream.height,
            "input":if eis.is_some(){"eis"}else{"notify"},"unicode_text":eis.as_ref().is_some_and(EisClient::supports_unicode_text)}}))?;
        tokio::select! {
            biased;
            _ = &mut eof => Ok(End::Done),
            end = session_end(closed.clone()) => Ok(match end {
                PortalError::Closed => End::Closed,
                error => End::Lost("portal", error.to_string()),
            }),
            reason = failed_stream => Ok(End::Lost(
                "capture", reason.unwrap_or_else(|_|"video loop ended".into()))),
            result = frames(&slot) => result.map(|()| End::Done),
            result = input(&mut session,&mut eis,&mut rx) => result,
        }
    }.await;
    // Let go of input once, with a limit. Closing the session ends anything still held.
    let result = match end {
        Ok(End::Lost(code, detail)) => {
            // End the task first. Finding out why may take a moment.
            let told = send(json!({"lost":null}));
            match explain(release(&mut session, &mut eis), closed, &mut eof).await {
                Some(true) => portal_failure(PortalError::Closed),
                Some(false) => failed(code, detail),
                None => told,
            }
        }
        end => {
            let result = match end {
                Ok(End::Closed) => portal_failure(PortalError::Closed),
                end => end.map(|_| ()),
            };
            let _ = timeout(GRACE, release(&mut session, &mut eis)).await;
            result
        }
    };
    drop(eis);
    drop(stream);
    session.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_late_session_close_is_still_noticed() {
        let (tx, closed) = watch::channel(false);
        let (noticed, ()) = tokio::join!(closed_soon(closed), async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            tx.send_replace(true);
        });
        assert_eq!(noticed, Ok(true));

        let (_open, closed) = watch::channel(false);
        assert_eq!(closed_soon(closed).await, Ok(false));
        let (tx, closed) = watch::channel(false);
        drop(tx);
        assert!(matches!(
            closed_soon(closed).await,
            Err(PortalError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn a_lost_session_releases_input_first_and_wisp_can_stop_the_wait() {
        let released = std::cell::Cell::new(false);
        let (_open, closed) = watch::channel(false);
        let (stop, mut eof) = oneshot::channel();
        let explaining = explain(async { released.set(true) }, closed, &mut eof);
        let (why, ()) = tokio::join!(
            async {
                timeout(Duration::from_millis(300), explaining)
                    .await
                    .unwrap()
            },
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                assert!(released.get());
                stop.send(()).unwrap();
            }
        );
        assert_eq!(why, None);

        // A portal that never answers the release must not hold up Stop either.
        let (_open, closed) = watch::channel(false);
        let (stop, mut eof) = oneshot::channel();
        stop.send(()).unwrap();
        let why = explain(std::future::pending::<()>(), closed, &mut eof);
        assert_eq!(
            timeout(Duration::from_millis(300), why).await.unwrap(),
            None
        );

        // Nor may it use up the time the daemon waits for the reason.
        let (tx, closed) = watch::channel(false);
        let (_stop, mut eof) = oneshot::channel();
        let (why, ()) = tokio::join!(
            timeout(
                Duration::from_millis(800),
                explain(std::future::pending::<()>(), closed, &mut eof)
            ),
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                tx.send_replace(true);
            }
        );
        assert_eq!(why.unwrap(), Some(true));

        for user in [true, false] {
            let (_tx, closed) = watch::channel(user);
            let (_stop, mut eof) = oneshot::channel();
            assert_eq!(explain(async {}, closed, &mut eof).await, Some(user));
        }
    }

    struct TransportCase {
        calls: std::cell::RefCell<Vec<String>>,
        sender: std::cell::RefCell<Option<watch::Sender<bool>>>,
        closed: watch::Receiver<bool>,
    }

    impl TransportCase {
        fn new() -> Self {
            let (sender, closed) = watch::channel(false);
            Self {
                calls: Default::default(),
                sender: Some(sender).into(),
                closed,
            }
        }

        async fn run(
            &self,
            connect: impl Future<Output = Result<(), PortalError>>,
            close: impl Future<Output = Result<(), PortalError>>,
        ) -> Result<(u32, String, bool), PortalError> {
            select_transport(
                "original",
                Duration::from_millis(25),
                async |token| {
                    self.calls.borrow_mut().push(token.to_owned());
                    let id = if token == "original" { 1 } else { 2 };
                    Ok((
                        id,
                        PortalGrant {
                            devices: 3,
                            stream: crate::portal_dbus::PortalStreamInfo {
                                node_id: id,
                                pipewire_serial: None,
                                width: 100,
                                height: 100,
                                source_type: None,
                            },
                            restore_token: format!("rotated{id}"),
                            fd: std::fs::File::open("/dev/null").unwrap().into(),
                        },
                    ))
                },
                |_| self.closed.clone(),
                async |_, _| connect.await,
                async |_| {
                    self.calls.borrow_mut().push("close".into());
                    close.await
                },
            )
            .await
            .map(|(id, grant, eis)| (id, grant.restore_token, eis.is_some()))
        }
    }

    #[tokio::test]
    async fn fallback_requires_a_successful_close_and_uses_the_rotated_token() {
        let eis = TransportCase::new();
        assert_eq!(
            eis.run(std::future::ready(Ok(())), std::future::pending())
                .await,
            Ok((1, "rotated1".into(), true))
        );
        assert_eq!(*eis.calls.borrow(), ["original"]);

        let fallback = TransportCase::new();
        assert_eq!(
            fallback
                .run(std::future::pending(), std::future::ready(Ok(())))
                .await,
            Ok((2, "rotated2".into(), false))
        );
        assert_eq!(*fallback.calls.borrow(), ["original", "close", "rotated1"]);

        for error in [
            PortalError::Timeout,
            PortalError::Unavailable("session removed".into()),
        ] {
            let failed = TransportCase::new();
            let expected = error.to_string();
            assert_eq!(
                failed
                    .run(
                        std::future::ready(Err(PortalError::DevicesMissing)),
                        std::future::ready(Err(error))
                    )
                    .await
                    .unwrap_err()
                    .to_string(),
                expected
            );
            assert_eq!(*failed.calls.borrow(), ["original", "close"]);
        }
    }

    #[tokio::test]
    async fn losing_the_monitor_during_handshake_or_grace_never_reopens_sharing() {
        for handshake in [true, false] {
            let case = TransportCase::new();
            let (entered, failing) = oneshot::channel();
            let (result, ()) = tokio::join!(
                timeout(
                    Duration::from_secs(2),
                    case.run(
                        async {
                            entered.send(()).unwrap();
                            if handshake {
                                std::future::pending().await
                            } else {
                                Err(PortalError::DevicesMissing)
                            }
                        },
                        std::future::pending()
                    )
                ),
                async {
                    failing.await.unwrap();
                    case.sender.borrow_mut().take();
                }
            );
            assert!(matches!(result.unwrap(), Err(PortalError::Unavailable(_))));
            assert_eq!(*case.calls.borrow(), ["original"]);
        }
    }

    #[tokio::test]
    async fn setup_revocation_is_reported_without_waiting_for_close() {
        for handshake in [true, false] {
            let case = TransportCase::new();
            let (entered, failing) = oneshot::channel();
            let (result, ()) = tokio::join!(
                timeout(
                    GRACE,
                    case.run(
                        async {
                            entered.send(()).unwrap();
                            if handshake {
                                std::future::pending().await
                            } else {
                                Err(PortalError::DevicesMissing)
                            }
                        },
                        std::future::pending()
                    )
                ),
                async {
                    failing.await.unwrap();
                    case.sender.borrow().as_ref().unwrap().send_replace(true);
                }
            );
            assert_eq!(result.unwrap(), Err(PortalError::Closed));
            assert_eq!(*case.calls.borrow(), ["original"]);
        }
    }

    #[tokio::test]
    async fn revocation_or_monitor_loss_during_close_prevents_replacement() {
        for revoked in [true, false] {
            let case = TransportCase::new();
            let (started, closing) = oneshot::channel();
            let (result, ()) = tokio::join!(
                timeout(
                    Duration::from_secs(2),
                    case.run(
                        std::future::ready(Err(PortalError::DevicesMissing)),
                        async {
                            started.send(()).unwrap();
                            std::future::pending().await
                        }
                    )
                ),
                async {
                    timeout(Duration::from_secs(2), closing)
                        .await
                        .unwrap()
                        .unwrap();
                    let sender = case.sender.borrow_mut().take().unwrap();
                    if revoked {
                        sender.send_replace(true);
                    }
                }
            );
            let result = result.unwrap();
            if revoked {
                assert_eq!(result, Err(PortalError::Closed));
            } else {
                assert!(matches!(result, Err(PortalError::Unavailable(_))));
            }
            assert_eq!(*case.calls.borrow(), ["original", "close"]);
        }
    }
    #[test]
    fn notify_preflights_the_entire_text() {
        assert_eq!(printable(&[32, 65, 126]).unwrap(), " A~");
        for key in [-1, 0, 31, 127, 255, 0xff0d] {
            assert!(printable(&[65, key]).is_err())
        }
    }

    fn decode(bytes: &[u8]) -> (Value, &[u8]) {
        let n = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        let size = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
        assert_eq!(bytes.len(), 8 + n + size);
        (
            serde_json::from_slice(&bytes[8..8 + n]).unwrap(),
            &bytes[8 + n..],
        )
    }

    #[test]
    fn frames_precede_keepalives_and_invalidation_stops_both() {
        let slot = FrameSlot::new();
        let mut bytes = vec![];
        let arrival = 100_000_000;
        slot.publish(0, 1, 1, vec![8; 4], arrival).unwrap();
        slot.publish(0, 1, 1, vec![9; 4], arrival).unwrap();
        forward(&slot, arrival + QUIET_NS, &mut bytes).unwrap();
        assert_eq!(
            decode(&bytes),
            (
                json!({"frame":{"width":1,"height":1,"time":80_000_000}}),
                &[9; 4][..]
            )
        );
        bytes.clear();
        forward(&slot, arrival + QUIET_NS - 1, &mut bytes).unwrap();
        assert!(bytes.is_empty());
        forward(&slot, arrival + QUIET_NS, &mut bytes).unwrap();
        assert_eq!(decode(&bytes), (json!({"keep":arrival}), &[][..]));
        bytes.clear();
        slot.invalidate();
        forward(&slot, u64::MAX, &mut bytes).unwrap();
        assert!(bytes.is_empty());
    }
    #[test]
    fn command_shapes_match_daemon() {
        for command in [
            json!({"op":"start","token":"t"}),
            json!({"op":"motion","x":1,"y":2}),
            json!({"op":"button","code":272,"down":true}),
            json!({"op":"release"}),
            json!({"op":"scroll","steps":-2}),
            json!({"op":"keys","keys":[65505,65]}),
            json!({"op":"text","keys":[65]}),
            json!({"op":"text_utf8","text":"λ"}),
            json!({"op":"textutf8","text":"λ"}),
            json!({"op":"sync","id":u64::MAX}),
        ] {
            serde_json::from_value::<Command>(command).unwrap();
        }
        assert!(serde_json::from_str::<Command>(r#"{"op":"button","code":272}"#).is_err());
    }
}
