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
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    task::JoinSet,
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

fn spawn_recorder(command: &mut Command) -> Result<Child> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("Cannot start PipeWire capture")
}

async fn forward_audio(mut stdout: impl AsyncRead + Unpin, sender: GeminiSender) -> Result<()> {
    let mut buf = vec![0u8; AUDIO_CHUNK_BYTES];
    loop {
        let n = stdout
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
    fn start_duplex_audio(&self, mut child: Child, sender: GeminiSender) -> JoinSet<anyhow::Error> {
        let stdout = child.stdout.take().unwrap();
        let mic = crate::voice::Mic::new(self.microphones.clone());
        // Stop can drop the whole request without reaching session cleanup.
        // Dropping the set aborts even a worker blocked on a silent pipe.
        let mut audio = JoinSet::new();
        audio.spawn(async move {
            let _mic = mic;
            match forward_audio(stdout, sender).await {
                Err(error) => error,
                Ok(()) => {
                    // EOF can precede process exit, or the recorder may close only stdout.
                    match tokio::time::timeout(Duration::from_millis(250), child.wait()).await {
                        Ok(Ok(status)) => {
                            anyhow::anyhow!("Microphone recorder exited unexpectedly ({status})")
                        }
                        Ok(Err(error)) => {
                            anyhow::anyhow!("Microphone recorder wait failed: {error}")
                        }
                        Err(_) => anyhow::anyhow!("Microphone stream ended unexpectedly"),
                    }
                }
            }
        });
        audio
    }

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
        mic_cmd.args([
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
        ]);
        let mut stream = drive::start_stream(flip_y)?;
        let mut audio = self.start_duplex_audio(spawn_recorder(&mut mic_cmd)?, session.sender());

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
    use tokio::time::{sleep, timeout};
    use wisp_protocol::Command::{Mic, Stop};

    #[tokio::test]
    async fn stop_releases_silent_duplex_recorder() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let engine = Engine::new(dir.path().join("config.toml"))?;
        let mut cancel = engine.cancel.subscribe();
        let child = spawn_recorder(Command::new("sleep").arg("30"))?;
        let process = std::path::PathBuf::from(format!("/proc/{}", child.id().unwrap()));
        let mut audio = engine.start_duplex_audio(child, GeminiSender::default());
        tokio::task::yield_now().await;
        assert!(process.exists());
        assert_eq!(engine.handle(Mic { after: None }).await?, "on");

        timeout(Duration::from_secs(3), async {
            engine.handle(Stop).await?;
            // As in handle_delayed, cancellation drops the request without shutdown().
            tokio::select! {
                result = cancel.changed() => result?,
                _ = async move { audio.join_next().await } => panic!("silent recorder exited early"),
            }
            assert_eq!(engine.handle(Mic { after: Some(true) }).await?, "off");
            while process.exists() {
                sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, anyhow::Error>(())
        }).await?
    }

    #[tokio::test]
    async fn recorder_exit_is_an_error_even_on_clean_eof() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let engine = Engine::new(dir.path().join("config.toml"))?;
        for (command, status) in [("true", 0), ("false", 1)] {
            let child = spawn_recorder(&mut Command::new(command))?;
            let mut audio = engine.start_duplex_audio(child, GeminiSender::default());
            let error = timeout(Duration::from_secs(2), audio.join_next())
                .await?
                .unwrap()?;
            assert!(
                error
                    .to_string()
                    .contains(&format!("exit status: {status}")),
                "{error}"
            );
            assert_eq!(*engine.microphones.borrow(), 0);
        }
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
        let child = spawn_recorder(Command::new("sleep").arg("30"))?;
        let mut audio = engine.start_duplex_audio(child, GeminiSender::default());
        assert_eq!(*engine.microphones.borrow(), 2);
        audio.shutdown().await;
        assert_eq!(*engine.microphones.borrow(), 1);
        drop(other);
        assert_eq!(*engine.microphones.borrow(), 0);
        Ok(())
    }
}
