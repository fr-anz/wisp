//! Isolated capture process. Only framed replies may be written to stdout.
use crate::{
    frame_slot::{FrameSlot, QUIET_NS, monotonic_now_ns},
    pipewire_video::PipeWireVideoStream,
    portal_dbus::{PortalError, PortalSession},
};
use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Write},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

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

async fn input(session: &mut PortalSession, rx: &mut mpsc::Receiver<Command>) -> Result<()> {
    let mut error = None;
    while let Some(command) = rx.recv().await {
        if rx.is_closed() {
            break;
        }
        let result = match command {
            Command::Start { .. } => return failed("protocol", "duplicate start"),
            Command::Motion { x, y } => session.motion(x, y).await,
            Command::Button { code, down } => session.button(code, down).await,
            Command::Release => session.release_all_buttons().await,
            Command::Scroll { steps } => session.scroll(steps).await,
            Command::Keys { keys } => session.keys(&keys).await,
            Command::Text { keys } => session.text(&keys, || !rx.is_closed()).await,
            Command::Sync { id } => {
                send(json!({"done":{"id":id,"error":error.take()} }))?;
                continue;
            }
        };
        if let Err(e) = result {
            if e == PortalError::Closed {
                return portal_failure(e);
            }
            error.get_or_insert_with(|| e.to_string());
        }
    }
    Ok(())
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
    let (mut session, grant) = tokio::select! {
        biased;
        _ = &mut eof => return Ok(()),
        result = PortalSession::start(&token,|again| { let _ = send(json!({"asking":again})); }) => match result {
            Ok(grant) => grant,
            Err(e) => return portal_failure(e),
        }
    };
    let slot = Arc::new(FrameSlot::new());
    let (failure, failed_stream) = oneshot::channel();
    let mut closed = session.closed();
    let stream = match PipeWireVideoStream::start(grant.fd, grant.stream, slot.clone(), failure) {
        Ok(stream) => stream,
        Err(e) => {
            session.close().await;
            return failed("capture", e);
        }
    };
    let result = async {
        send(json!({"started":{"devices":grant.devices,"token":grant.restore_token,
            "width":grant.stream.width,"height":grant.stream.height}}))?;
        tokio::select! {
            biased;
            _ = &mut eof => Ok(()),
            _ = closed.wait_for(|v| *v) => send(json!({"closed":null})),
            reason = failed_stream => failed("capture",reason.unwrap_or_else(|_|"video loop ended".into())),
            result = frames(&slot) => result,
            result = input(&mut session,&mut rx) => result,
        }
    }.await;
    let _ = session.release_all_buttons().await;
    drop(stream);
    session.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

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
            json!({"op":"sync","id":u64::MAX}),
        ] {
            serde_json::from_value::<Command>(command).unwrap();
        }
        assert!(serde_json::from_str::<Command>(r#"{"op":"button","code":272}"#).is_err());
    }
}
