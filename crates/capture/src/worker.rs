//! Isolated capture process. Only framed replies may be written to stdout.
use crate::{
    eis_input::EisClient,
    frame_slot::{FrameSlot, QUIET_NS, monotonic_now_ns},
    pipewire_video::PipeWireVideoStream,
    portal_dbus::{PortalError, PortalGrant, PortalSession},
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

/// The desktop ends the session and removes its video and input at nearly the same time.
/// When one of those fails first, give the session's own signal a moment to arrive,
/// so a stop by the user is never reported as a broken stream.
async fn closed_soon(mut closed: watch::Receiver<bool>) -> bool {
    matches!(
        timeout(Duration::from_millis(500), closed.wait_for(|v| *v)).await,
        Ok(Ok(_))
    )
}

/// Let go of held input, then find out whether the session itself was closed.
/// `None` when Wisp stopped listening first.
async fn explain(
    release: impl Future<Output = ()>,
    closed: watch::Receiver<bool>,
    eof: &mut oneshot::Receiver<()>,
) -> Option<bool> {
    tokio::select! {
        biased;
        _ = eof => None,
        closed = async {
            release.await;
            closed_soon(closed).await
        } => Some(closed),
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

// Only the final grant can reach the frame pump or publish a Closed signal.
async fn select_transport<S, E>(
    token: &str,
    limit: Duration,
    mut start: impl AsyncFnMut(&str) -> Result<(S, PortalGrant), PortalError>,
    connect: impl AsyncFnOnce(&S, &PortalGrant) -> Result<E, PortalError>,
    close: impl AsyncFnOnce(S),
) -> Result<(S, PortalGrant, Option<E>), PortalError> {
    let (session, grant) = start(token).await?;
    match tokio::time::timeout(limit, connect(&session, &grant)).await {
        Ok(Ok(client)) => Ok((session, grant, Some(client))),
        Ok(Err(e @ (PortalError::Denied | PortalError::Closed))) => {
            close(session).await;
            Err(e)
        }
        _ => {
            close(session).await;
            let token = grant.restore_token;
            drop(grant.fd);
            let (session, grant) = start(&token).await?;
            Ok((session, grant, None))
        }
    }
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
        async |session, grant| {
            let mut closed = session.closed();
            tokio::select! {
                biased;
                _=closed.wait_for(|v|*v)=>Err(PortalError::Closed),
                result=async {
                    let fd=session.connect_to_eis().await?;
                    // A disconnected EIS socket can be replaced. Revocation
                    // of the portal session itself must end the worker.
                    EisClient::connect(fd,grant.stream.width,grant.stream.height).await
                        .map_err(|_|PortalError::DevicesMissing)
                }=>result,
            }
        },
        PortalSession::close,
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
                    return Ok(End::Lost("input", e.to_string()))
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
                return Ok(End::Lost("input", e.to_string()));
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
    let mut closed = session.closed();
    let late = closed.clone();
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
            _ = closed.wait_for(|v| *v) => Ok(End::Closed),
            reason = failed_stream => Ok(End::Lost(
                "capture", reason.unwrap_or_else(|_|"video loop ended".into()))),
            result = frames(&slot) => result.map(|()| End::Done),
            result = input(&mut session,&mut eis,&mut rx) => result,
        }
    }.await;
    let result = match end {
        Ok(End::Done) => Ok(()),
        Ok(End::Closed) => portal_failure(PortalError::Closed),
        Ok(End::Lost(code, detail)) => {
            // End the task first. Finding out why may take a moment.
            let told = send(json!({"lost":null}));
            let letting_go = async {
                let _ = release(&mut session, &mut eis).await;
            };
            match explain(letting_go, late, &mut eof).await {
                Some(true) => portal_failure(PortalError::Closed),
                Some(false) => failed(code, detail),
                None => told,
            }
        }
        Err(e) => Err(e),
    };
    let _ = release(&mut session, &mut eis).await;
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
        assert!(noticed);

        let (_open, closed) = watch::channel(false);
        assert!(!closed_soon(closed).await);
        let (tx, closed) = watch::channel(false);
        drop(tx);
        assert!(!closed_soon(closed).await);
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
        let why = explain(std::future::pending(), closed, &mut eof);
        assert_eq!(
            timeout(Duration::from_millis(300), why).await.unwrap(),
            None
        );

        for user in [true, false] {
            let (_tx, closed) = watch::channel(user);
            let (_stop, mut eof) = oneshot::channel();
            assert_eq!(explain(async {}, closed, &mut eof).await, Some(user));
        }
    }

    #[tokio::test]
    async fn only_eis_failure_replaces_the_grant() {
        use crate::portal_dbus::PortalStreamInfo;
        use std::cell::RefCell;
        for attempt in [
            Ok(()),
            Err(PortalError::Unavailable("unsupported".into())),
            Err(PortalError::DevicesMissing),
            Err(PortalError::Timeout),
            Err(PortalError::Closed),
            Err(PortalError::Denied),
        ] {
            let expected = match attempt {
                Ok(()) => Ok((1, true)),
                Err(PortalError::Closed) => Err(PortalError::Closed),
                Err(PortalError::Denied) => Err(PortalError::Denied),
                _ => Ok((2, false)),
            };
            let log = RefCell::new(Vec::new());
            let result = select_transport(
                "original",
                Duration::ZERO,
                async |token| {
                    log.borrow_mut().push(format!("start {token}"));
                    let id = if token == "original" { 1 } else { 2 };
                    Ok((
                        id,
                        PortalGrant {
                            devices: 3,
                            stream: PortalStreamInfo {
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
                async |session, _| {
                    log.borrow_mut().push(format!("connect {session}"));
                    if attempt == Err(PortalError::Timeout) {
                        std::future::pending().await
                    } else {
                        attempt
                    }
                },
                async |session| log.borrow_mut().push(format!("close {session}")),
            )
            .await;
            assert_eq!(
                result
                    .as_ref()
                    .map(|(id, _, client)| (*id, client.is_some())),
                expected.as_ref().copied()
            );
            match result {
                Ok((1, grant, Some(()))) => {
                    assert_eq!(grant.restore_token, "rotated1");
                    assert_eq!(*log.borrow(), ["start original", "connect 1"]);
                }
                Ok((2, grant, None)) => {
                    assert_eq!(grant.stream.node_id, 2);
                    assert_eq!(grant.restore_token, "rotated2");
                    assert_eq!(
                        *log.borrow(),
                        ["start original", "connect 1", "close 1", "start rotated1"]
                    );
                }
                Err(PortalError::Closed | PortalError::Denied) => {
                    assert_eq!(*log.borrow(), ["start original", "connect 1", "close 1"])
                }
                _ => panic!("unexpected transport selection"),
            }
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
