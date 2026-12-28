//! Real-time bidirectional audio + video desktop control via Gemini Live.
use super::{Engine, drive};
use crate::{
    live::{
        LiveConfig, LiveEvent,
        gemini::{GeminiLiveSession, GeminiSender},
    },
    speech::plain,
};
use anyhow::{Context, Result, ensure};
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    task::JoinSet,
    time::{Instant, interval},
};
use wisp_protocol::ControlState;

const AUDIO_CHUNK_BYTES: usize = 16_000 * 2 / 10; // 100 ms of 16 kHz mono s16le

struct Player(Option<wisp_audio::PlaybackStream>);
impl Player {
    fn new() -> Self {
        Self(None)
    }
    fn stop(&mut self) {
        if let Some(mut stream) = self.0.take() {
            stream.stop();
        }
    }
    async fn write(&mut self, pcm: &[u8]) -> Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        let stream = match &mut self.0 {
            Some(stream) => stream,
            None => self.0.insert(
                tokio::task::spawn_blocking(|| wisp_audio::open_playback(24_000, 40)).await??,
            ),
        };
        stream.write(pcm).await
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn forward_audio(mut stream: impl AsyncRead + Unpin, sender: GeminiSender) -> Result<()> {
    let mut buf = vec![0u8; AUDIO_CHUNK_BYTES];
    loop {
        let n = stream
            .read(&mut buf)
            .await
            .map_err(|e| anyhow::anyhow!("Microphone read failed: {e}"))?;
        if n == 0 {
            return Ok(());
        }
        sender
            .send_audio_pcm(&buf[..n])
            .await
            .context("Live audio send failed")?;
    }
}

impl Engine {
    fn start_duplex_audio(
        &self,
        stream: impl AsyncRead + Unpin + Send + 'static,
        sender: GeminiSender,
    ) -> JoinSet<anyhow::Error> {
        let mic = crate::voice::Mic::new(self.microphones.clone());
        // Stop can drop the whole request without reaching session cleanup.
        // Dropping the set aborts even a worker blocked on a silent stream.
        let mut audio = JoinSet::new();
        audio.spawn(async move {
            let _mic = mic;
            match forward_audio(stream, sender).await {
                Ok(()) => anyhow::anyhow!("Microphone stream ended unexpectedly"),
                Err(error) => error,
            }
        });
        audio
    }

    pub(super) async fn live_duplex(
        &self,
        epoch: u64,
        expected_origin: Option<&str>,
    ) -> Result<String> {
        let cfg = LiveConfig::load()?;
        if let Some(origin) = expected_origin {
            cfg.check_origin(origin)?;
        }
        let initial = drive::read_scene_for_live(&self.atspi).await?;
        let flip_y = drive::output_flipped(&initial);
        let source = {
            let state = self.state.lock().unwrap();
            ensure!(state.epoch == epoch, "Cancelled");
            self.audio_source(&state).map(str::to_owned)
        };
        let mut session = GeminiLiveSession::connect(&cfg).await?;
        let video_sender = session.sender();

        self.control.send_modify(|s| {
            *s = ControlState {
                active: true,
                phase: "listening".into(),
                step: 0,
                ..ControlState::idle(s.seq + 1)
            };
        });

        let mut stream = drive::start_stream(flip_y)?;
        let microphone = crate::voice::open_microphone(source).await?;
        let mut audio = self.start_duplex_audio(microphone, session.sender());

        let period = Duration::from_secs_f32((1.0 / cfg.fps).clamp(0.25, 5.0));
        let video_task = async move {
            // Video and tool calls can overlap. Give video its own worker so a
            // pending frame check cannot hold the tool call's lock.
            let atspi = tokio::sync::Mutex::new(super::AtspiWorker::new());
            let mut ticker = interval(period);
            let mut last_sent: Option<(std::sync::Arc<drive::Frame>, Instant)> = None;
            loop {
                ticker.tick().await;
                let frame = drive::capture_for_live(&mut stream, &atspi).await?;
                let changed = match &last_sent {
                    None => true,
                    Some((prev, at)) => {
                        at.elapsed() >= Duration::from_secs(5) || drive::frames_differ(prev, &frame)
                    }
                };
                if !changed {
                    continue;
                }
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
                result = audio.join_next() => {
                    break Err(match result {
                        Some(Ok(error)) => error,
                        Some(Err(error)) => anyhow::anyhow!("Microphone task failed: {error}"),
                        None => anyhow::anyhow!("Microphone task missing"),
                    });
                }
                result = &mut video_task => break result,
                event = session.recv() => {
                    let Some(event) = event else {
                        break Ok(format!("Live duplex closed · {actions} actions"));
                    };
                    match event {
                        LiveEvent::Ready => (),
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
                            if let Err(error) = player.write(&pcm).await {
                                break Err(error.context("Live audio playback failed"));
                            }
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
        audio.shutdown().await;
        let _ = session.close().await;
        self.control
            .send_modify(|s| *s = ControlState::idle(s.seq + 1));
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;
    use wisp_protocol::Command::{Mic, Stop};

    #[tokio::test]
    async fn stop_releases_silent_duplex_recorder() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let engine = Engine::new(dir.path().join("config.toml"))?;
        let mut cancel = engine.cancel.subscribe();
        let (stream, mut peer) = tokio::io::duplex(64);
        let mut audio = engine.start_duplex_audio(stream, GeminiSender::default());
        tokio::task::yield_now().await;
        assert_eq!(engine.handle(Mic { after: None }).await?, "on");

        timeout(Duration::from_secs(3), async {
            engine.handle(Stop).await?;
            // As in handle_delayed, cancellation drops the request without shutdown().
            tokio::select! {
                result = cancel.changed() => result?,
                _ = async move { audio.join_next().await } => panic!("silent recorder exited early"),
            }
            assert_eq!(engine.handle(Mic { after: Some(true) }).await?, "off");
            assert_eq!(peer.read(&mut [0]).await?, 0);
            Ok::<_, anyhow::Error>(())
        }).await?
    }

    #[tokio::test]
    async fn recorder_exit_is_an_error_even_on_clean_eof() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let engine = Engine::new(dir.path().join("config.toml"))?;
        let mut audio = engine.start_duplex_audio(tokio::io::empty(), GeminiSender::default());
        let error = timeout(Duration::from_secs(2), audio.join_next())
            .await?
            .unwrap()?;
        assert_eq!(error.to_string(), "Microphone stream ended unexpectedly");
        assert_eq!(*engine.microphones.borrow(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn recorder_read_failure_is_not_eof() {
        use std::{
            pin::Pin,
            task::{Context, Poll},
        };
        struct BrokenPipe;
        impl AsyncRead for BrokenPipe {
            fn poll_read(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                _: &mut tokio::io::ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Err(std::io::Error::other("broken pipe")))
            }
        }
        let error = forward_audio(BrokenPipe, GeminiSender::default())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Microphone read failed: broken pipe");
    }

    #[tokio::test]
    async fn duplex_shutdown_before_first_read_preserves_other_microphones() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let engine = Engine::new(dir.path().join("config.toml"))?;
        let other = crate::voice::Mic::new(engine.microphones.clone());
        let (stream, _peer) = tokio::io::duplex(64);
        let mut audio = engine.start_duplex_audio(stream, GeminiSender::default());
        assert_eq!(*engine.microphones.borrow(), 2);
        audio.shutdown().await;
        assert_eq!(*engine.microphones.borrow(), 1);
        drop(other);
        assert_eq!(*engine.microphones.borrow(), 0);
        Ok(())
    }
}
