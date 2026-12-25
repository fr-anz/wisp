//! Real-time bidirectional audio + video desktop control via Gemini Live.
use super::{Engine, drive};
use crate::{
    live::{LiveConfig, LiveEvent, gemini::GeminiLiveSession},
    speech::plain,
};
use anyhow::{Context, Result, ensure};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    time::{Instant, interval},
};
use wisp_protocol::ControlState;

const AUDIO_CHUNK_BYTES: usize = 16_000 * 2 / 10; // 100 ms of 16 kHz mono s16le

struct Player(Option<Child>);
impl Player {
    fn new() -> Self {
        Self(None)
    }
    fn stop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.start_kill();
        }
    }
    async fn write(&mut self, pcm: &[u8]) {
        if pcm.is_empty() {
            return;
        }
        let needs_spawn = match self.0.as_mut() {
            Some(child) => child.try_wait().ok().flatten().is_some(),
            None => true,
        };
        if needs_spawn {
            self.0 = Command::new("pw-play")
                .args([
                    "--raw",
                    "--rate",
                    "24000",
                    "--channels",
                    "1",
                    "--format",
                    "s16",
                    "--latency",
                    "40ms",
                    "-",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .ok();
        }
        if let Some(child) = self.0.as_mut()
            && let Some(stdin) = child.stdin.as_mut()
            && stdin.write_all(pcm).await.is_err()
        {
            self.stop();
        }
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Engine {
    pub(super) async fn live_duplex(&self, epoch: u64) -> Result<String> {
        let cfg = LiveConfig::load()?;
        let initial = drive::read_scene_for_live(&self.atspi).await?;
        let flip_y = drive::output_flipped(&initial);
        let source = {
            let state = self.state.lock().unwrap();
            ensure!(state.epoch == epoch, "Cancelled");
            self.audio_source(&state).map(str::to_owned)
        };
        let mut session = GeminiLiveSession::connect(&cfg).await?;
        let audio_sender = session.sender();
        let video_sender = session.sender();

        self.control.send_modify(|s| {
            *s = ControlState {
                active: true,
                phase: "listening".into(),
                step: 0,
                ..ControlState::idle(s.seq + 1)
            };
        });

        let mut mic_cmd = Command::new("pw-record");
        if let Some(name) = source.as_deref() {
            crate::voice::validate_source(name)?;
            mic_cmd.args(["--target", name]);
        }
        let mut mic_child = mic_cmd
            .args([
                "--raw",
                "--rate",
                "16000",
                "--channels",
                "1",
                "--format",
                "s16",
                "--latency",
                "20ms",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("Cannot start PipeWire capture")?;
        let mut mic_out = mic_child.stdout.take().unwrap();
        self.microphones.send_modify(|n| *n += 1);
        let mic_counter = self.microphones.clone();

        let audio_task = tokio::spawn(async move {
            let mut buf = vec![0u8; AUDIO_CHUNK_BYTES];
            while let Ok(n) = mic_out.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if audio_sender.send_audio_pcm(&buf[..n]).await.is_err() {
                    break;
                }
            }
            let _ = mic_child.kill().await;
            mic_counter.send_modify(|n| *n = n.saturating_sub(1));
        });

        let mut stream = drive::start_stream(flip_y)?;
        let period = Duration::from_secs_f32((1.0 / cfg.fps).clamp(0.25, 5.0));
        let video_task = async move {
            // Video and tool calls can overlap. Give video its own worker so a
            // pending frame check cannot hold the tool call's lock.
            let atspi = tokio::sync::Mutex::new(super::AtspiWorker::new());
            let mut ticker = interval(period);
            let mut last_sent: Option<(std::sync::Arc<drive::Frame>, Instant)> = None;
            loop {
                ticker.tick().await;
                let frame = match stream.latest() {
                    Some(frame) => frame,
                    None => stream.fresh().await?,
                };
                let changed = match &last_sent {
                    None => true,
                    Some((prev, at)) => {
                        at.elapsed() >= Duration::from_secs(5) || drive::frames_differ(prev, &frame)
                    }
                };
                if !changed {
                    continue;
                }
                drive::read_scene_for_live(&atspi).await?;
                if let Ok(jpeg) = frame.annotated_jpeg(None, 65) {
                    video_sender.send_video_jpeg(&jpeg).await?;
                    last_sent = Some((frame, Instant::now()));
                }
            }
        };
        tokio::pin!(video_task);

        let mut player = Player::new();
        let mut pointer = None;
        let mut keyboard = None;
        let mut actions = 0usize;
        let mut reply_buf = String::new();
        let mut cancel_rx = self.cancel.subscribe();
        let _ = cancel_rx.borrow_and_update();

        let outcome: Result<String> = loop {
            tokio::select! {
                biased;
                _ = cancel_rx.changed() => {
                    break Ok(format!("Live duplex ended · {actions} actions"));
                }
                result = &mut video_task => break result,
                event = session.recv() => {
                    let Some(event) = event else {
                        break Ok(format!("Live duplex closed · {actions} actions"));
                    };
                    match event {
                        LiveEvent::Ready => {
                            self.control.send_modify(|s| {
                                s.seq += 1;
                                s.phase = "listening".into();
                            });
                        }
                        LiveEvent::Interrupted => {
                            player.stop();
                            reply_buf.clear();
                            self.control.send_modify(|s| {
                                s.seq += 1;
                                s.phase = "listening".into();
                            });
                        }
                        LiveEvent::TextDelta(delta) => {
                            reply_buf.push_str(&delta);
                            let summary = plain(&reply_buf, 200);
                            self.control.send_modify(|s| {
                                s.seq += 1;
                                s.reply = summary;
                            });
                        }
                        LiveEvent::AudioChunk { pcm, .. } => {
                            player.write(&pcm).await;
                        }
                        LiveEvent::TurnComplete => {
                            reply_buf.clear();
                            self.control.send_modify(|s| {
                                s.seq += 1;
                                s.phase = "listening".into();
                            });
                        }
                        LiveEvent::ToolCall(call) => {
                            actions += 1;
                            self.control.send_modify(|s| {
                                s.seq += 1;
                                s.phase = "acting".into();
                                s.step = actions as u32;
                                s.action = call.name.clone();
                            });
                            let scene = match drive::read_scene_for_live(&self.atspi).await {
                                Ok(scene) => scene,
                                Err(error) => break Err(error),
                            };
                            let result = self
                                .execute_live_tool_step(
                                    &scene,
                                    &call.step_command,
                                    epoch,
                                    &mut pointer,
                                    &mut keyboard,
                                )
                                .await;
                            let (ok, detail) = match result {
                                Ok(msg) => (true, msg),
                                Err(e) => (false, e.to_string()),
                            };
                            if session
                                .send_tool_response(&call.id, &call.name, ok, &detail)
                                .await
                                .is_err()
                            {
                                break Ok(format!("Live duplex disconnected · {actions} actions"));
                            }
                            self.control.send_modify(|s| {
                                s.seq += 1;
                                s.phase = "listening".into();
                            });
                        }
                        LiveEvent::Error(err) => {
                            break Err(anyhow::anyhow!("Live session error: {err}"));
                        }
                    }
                }
            }
        };

        player.stop();
        audio_task.abort();
        let _ = session.close().await;
        self.control
            .send_modify(|s| *s = ControlState::idle(s.seq + 1));
        outcome
    }
}
