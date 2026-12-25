mod drive;
use crate::provider::Provider;
use crate::speech::plain;
use crate::voice::{self, Recording};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;
use wisp_protocol::{Command, ControlState, SpeechMode, SttBackend};

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    stt: SttBackend,
    audio_source: Option<String>,
    speech: SpeechMode,
}
#[derive(Clone, Serialize)]
struct Turn {
    goal: String,
    status: &'static str,
    summary: String,
    actions: usize,
}
impl State {
    fn remember(&mut self, status: &'static str, summary: &str) {
        if let Some(mut turn) = self.current.take() {
            if turn.status != "clarify" || status != "done" {
                turn.status = status;
            }
            turn.summary = if turn.goal == "[redacted]" {
                String::new()
            } else {
                plain(summary, 160)
            };
            if self.memory.len() == 8 {
                self.memory.remove(0);
            }
            self.memory.push(turn);
        }
    }
}
struct State {
    memory: Vec<Turn>,
    current: Option<Turn>,
    live_token: Uuid,
    talk: Option<oneshot::Sender<()>>,
    settings: Settings,
    speech: crate::speech::Output,
    recording: Option<Recording>,
    epoch: u64,
}
pub struct Engine {
    stt: voice::Stt,
    source_override: Option<String>,
    provider: tokio::sync::Mutex<Provider>,
    state: Mutex<State>,
    path: PathBuf,
    cancel: watch::Sender<u64>,
    microphones: watch::Sender<usize>,
    control: watch::Sender<ControlState>,
    busy: tokio::sync::Mutex<()>,
}

/// The last cancellation check and process spawn share the stop lock.
/// No lock is held while waiting for an external process or user.
pub struct Permit<'a> {
    state: &'a Mutex<State>,
    epoch: u64,
}
impl Permit<'_> {
    pub fn dispatch<T>(self, spawn: impl FnOnce() -> Result<T>) -> Result<T> {
        let state = self.state.lock().unwrap();
        ensure!(state.epoch == self.epoch, "Cancelled before dispatch");
        spawn()
    }
}
// A disconnected client drops the request future, including any recording.
struct Cleanup<'a> {
    engine: &'a Engine,
    epoch: u64,
    armed: bool,
}
impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut state = self.engine.state.lock().unwrap();
            if state.epoch == self.epoch {
                state.talk = None;
                state.current = None;
                self.engine
                    .control
                    .send_modify(|s| *s = ControlState::idle(s.seq + 1));
            }
        }
    }
}
impl Engine {
    pub fn new(path: PathBuf) -> Result<Self> {
        let provider = Provider::load(&path.with_file_name("provider.toml"));
        let settings: Settings = match fs::read_to_string(&path) {
            Ok(s) => toml::from_str(&s)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
            Err(e) => return Err(e.into()),
        };
        if let Some(name) = &settings.audio_source {
            voice::validate_source(name)?;
        }
        let source_override = std::env::var_os("WISP_AUDIO_SOURCE")
            .map(|name| {
                let name = name
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("Invalid WISP_AUDIO_SOURCE"))?;
                voice::validate_source(&name)?;
                Ok::<_, anyhow::Error>(name)
            })
            .transpose()?;
        Ok(Self {
            source_override,
            stt: voice::Stt::default(),
            provider: tokio::sync::Mutex::new(provider),
            path,
            state: Mutex::new(State {
                speech: crate::speech::Output::new(settings.speech),
                settings,
                memory: Vec::new(),
                current: None,
                live_token: Uuid::new_v4(),
                talk: None,
                recording: None,
                epoch: 0,
            }),
            cancel: watch::channel(0).0,
            microphones: watch::channel(0).0,
            control: watch::channel(ControlState::idle(0)).0,
            busy: tokio::sync::Mutex::new(()),
        })
    }
    fn audio_source<'a>(&'a self, state: &'a State) -> Option<&'a str> {
        self.source_override
            .as_deref()
            .or(state.settings.audio_source.as_deref())
            .filter(|s| *s != "default")
    }

    fn save(path: &Path, value: &impl Serialize) -> Result<()> {
        let dir = path.parent().context("Missing config directory")?;
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(toml::to_string(value)?.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }
    fn invalidate(&self, state: &mut State) {
        state.current = None;
        state.talk = None;
        state.live_token = Uuid::new_v4();
        state.recording = None;
        state.speech.stop();
        self.control
            .send_modify(|s| *s = ControlState::idle(s.seq + 1));
        state.epoch += 1;
        self.cancel.send_replace(state.epoch);
    }
    pub async fn handle(&self, command: Command) -> Result<String> {
        self.handle_delayed(command, 0).await
    }
    pub async fn handle_delayed(&self, command: Command, delay_secs: u8) -> Result<String> {
        use Command::*;
        ensure!(
            delay_secs == 0 || (delay_secs <= 5 && matches!(command, Drive { .. })),
            "Invalid command delay"
        );
        if let WatchControlJson { after_seq } = command {
            let mut rx = self.control.subscribe();
            let _ = tokio::time::timeout(
                Duration::from_secs(8),
                rx.wait_for(|s| Some(s.seq) != after_seq),
            )
            .await;
            return Ok(serde_json::to_string(&*rx.borrow())?);
        }
        if let WatchControl { after } = command {
            let mut control = self.control.subscribe();
            let _ = tokio::time::timeout(
                Duration::from_secs(8),
                control.wait_for(|mode| Some(mode.active) != after),
            )
            .await;
            return Ok(if control.borrow().active { "on" } else { "off" }.into());
        }
        if let Mic { after } = command {
            let mut mic = self.microphones.subscribe();
            let _ = tokio::time::timeout(
                Duration::from_secs(8),
                mic.wait_for(|count| Some(*count > 0) != after),
            )
            .await;
            return Ok(if *mic.borrow() > 0 { "on" } else { "off" }.into());
        }
        let mut stt_status = String::new();
        if matches!(command, Stt { .. } | Status) {
            let preference = {
                let mut state = self.state.lock().unwrap();
                if let Stt { backend: Some(stt) } = command {
                    let settings = Settings {
                        stt,
                        ..state.settings.clone()
                    };
                    Self::save(&self.path, &settings)?;
                    state.settings = settings;
                }
                state.settings.stt
            };
            stt_status = self.stt.status(preference).await;
            if matches!(command, Stt { .. }) {
                return Ok(stt_status);
            }
        }
        if let AudioSource { source } = command {
            let mut message = {
                let mut state = self.state.lock().unwrap();
                if let Some(name) = &source {
                    voice::validate_source(name)?;
                    let mut settings = state.settings.clone();
                    settings.audio_source = (name != "default").then(|| name.clone());
                    Self::save(&self.path, &settings)?;
                    state.settings = settings;
                }
                let mut message = format!(
                    "Microphone: {}",
                    self.audio_source(&state).unwrap_or("default")
                );
                if self.source_override.is_some() {
                    message.push_str(" (WISP_AUDIO_SOURCE)");
                }
                message
            };
            if source.is_none() {
                message.push_str("\nAvailable microphones:\n");
                match crate::linux::query("pactl", &["list", "sources", "short"]).await {
                    Ok(output) => message.push_str(&voice::source_list(&output)),
                    Err(e) => message.push_str(&format!("Unavailable ({e})")),
                }
            }
            return Ok(message);
        }
        if matches!(command, Logout) {
            {
                let mut state = self.state.lock().unwrap();
                self.invalidate(&mut state);
                state.memory.clear();
            }
            return self.provider.lock().await.logout().await;
        }
        let live = if let LiveTurn { token, .. } = command {
            Some(token)
        } else {
            None
        };
        let command = if let LiveTurn { .. } = command {
            Talk
        } else {
            command
        };
        let mut rx = self.cancel.subscribe();
        let epoch;
        {
            let mut state = self.state.lock().unwrap();
            if let Some(token) = live {
                ensure!(state.live_token == token, "Cancelled");
            }
            match command {
                LiveToken => return Ok(state.live_token.to_string()),
                Reset => {
                    self.invalidate(&mut state);
                    state.memory.clear();
                    return Ok("Session memory cleared".into());
                }
                Release | Talk if state.talk.is_some() && live.is_none() => {
                    let _ = state.talk.take().unwrap().send(());
                    return Ok("Finishing recording".into());
                }
                Talk if live.is_none() && self.busy.try_lock().is_err() => {
                    state.remember("redirected", "Redirected by user");
                    self.invalidate(&mut state);
                }
                Stop => {
                    self.invalidate(&mut state);
                    return Ok("Stopped. Already dispatched actions cannot be undone.".into());
                }
                Speech { mode } => {
                    ensure!(
                        mode == SpeechMode::Off || crate::linux::tool("pw-play"),
                        "Install pw-play for local speech"
                    );
                    let settings = Settings {
                        speech: mode,
                        ..state.settings.clone()
                    };
                    Self::save(&self.path, &settings)?;
                    state.settings = settings;
                    return Ok(state.speech.configure(mode));
                }
                Status => {
                    let mode = if state.talk.is_some() {
                        "listening"
                    } else if let Some(recording) = &state.recording {
                        if recording.finished() {
                            "capture failed · release for details"
                        } else {
                            "listening"
                        }
                    } else if self.busy.try_lock().is_err() {
                        "busy"
                    } else {
                        "idle"
                    };
                    return Ok(format!(
                        "Wisp {mode}\n{}\n{}\nMicrophone: {}\n{}\n{}",
                        self.provider
                            .try_lock()
                            .map_or_else(|_| "Provider busy".into(), |a| a.status()),
                        stt_status,
                        self.audio_source(&state).unwrap_or("default"),
                        state.speech.status(),
                        crate::linux::capabilities()
                    ));
                }
                _ => (),
            }
            epoch = *rx.borrow_and_update();
        }
        let talk = matches!(command, Talk);
        let voice = talk || matches!(command, Release);
        let hud = voice || matches!(command, Drive { .. });
        let _busy = if talk && live.is_none() {
            self.busy.lock().await
        } else {
            self.busy
                .try_lock()
                .context("Busy. Stop the current request first.")?
        };
        let mut cleanup = Cleanup {
            engine: self,
            epoch,
            armed: hud,
        };
        let result = tokio::select! {
            biased;
            _=rx.changed()=>bail!("Cancelled"),
            result=self.run(command,epoch,delay_secs)=>result,
        };
        cleanup.armed = false;
        if hud {
            let mut state = self.state.lock().unwrap();
            ensure!(state.epoch == epoch, "Cancelled");
            state.talk = None;
            let (phase, reply) = match &result {
                Ok(message) => {
                    let answer = if let Some(turn) = &state.current {
                        turn.summary.as_str()
                    } else {
                        message
                            .strip_prefix("Heard: ")
                            .and_then(|s| s.split_once('\n'))
                            .map_or(message.as_str(), |(_, s)| s)
                    };
                    (
                        "done",
                        plain(answer.lines().next().unwrap_or_default(), 200),
                    )
                }
                Err(error) => (
                    "error",
                    plain(&format!("Error: {}", error.root_cause()), 200),
                ),
            };
            state.remember(
                phase,
                if result.is_ok() {
                    &reply
                } else {
                    "Task failed"
                },
            );
            self.control.send_modify(|s| {
                *s = ControlState {
                    phase: phase.into(),
                    reply: reply.clone(),
                    heard: if voice {
                        s.heard.clone()
                    } else {
                        String::new()
                    },
                    ..ControlState::idle(s.seq + 1)
                };
            });
            let control = self.control.clone();
            let seq = control.borrow().seq;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                control.send_if_modified(|s| {
                    if s.seq != seq {
                        return false;
                    }
                    *s = ControlState::idle(seq + 1);
                    true
                });
            });
            if voice
                && *self.microphones.borrow() == 0
                && reply != "Cancelled"
                && reply != "Error: No speech detected"
            {
                state.speech.speak_reply(&reply);
            } else if !voice && *self.microphones.borrow() == 0 {
                state.speech.play(&result);
            }
        }
        result
    }
    async fn run(&self, command: Command, epoch: u64, delay_secs: u8) -> Result<String> {
        let recognizer = if matches!(command, Command::Talk | Command::Listen) {
            let preference = self.state.lock().unwrap().settings.stt;
            Some(self.stt.resolve(preference).await?)
        } else {
            None
        };
        if let Command::Talk = command {
            while self.state.lock().unwrap().speech.busy() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let recording = {
                let mut state = self.state.lock().unwrap();
                ensure!(state.epoch == epoch, "Cancelled");
                ensure!(
                    state.recording.as_ref().is_none_or(Recording::finished),
                    "Release or stop first"
                );
                let control = self.control.clone();
                self.control.send_modify(|s| {
                    *s = ControlState {
                        phase: "listening".into(),
                        ..ControlState::idle(s.seq + 1)
                    }
                });
                let mut seq = self.control.borrow().seq;
                let (recording, release) = Recording::start_utterance(
                    recognizer.unwrap(),
                    self.microphones.clone(),
                    self.audio_source(&state),
                    move |level| {
                        control.send_if_modified(|s| {
                            if s.seq != seq {
                                return false;
                            }
                            seq += 1;
                            s.seq = seq;
                            s.level = level;
                            true
                        });
                    },
                )?;
                state.talk = Some(release);
                recording
            };
            let (text, _) = tokio::time::timeout(
                Duration::from_secs(65),
                recording.transcribe(|| {
                    let mut state = self.state.lock().unwrap();
                    if state.epoch == epoch {
                        state.talk = None;
                        self.control.send_modify(|s| {
                            s.seq += 1;
                            s.phase = "transcribing".into();
                            s.level = 0.;
                        });
                    }
                }),
            )
            .await
            .context("Transcription timed out")??;
            return self.spoken(text, epoch).await;
        }
        let recording = {
            let mut state = self.state.lock().unwrap();
            ensure!(state.epoch == epoch, "Cancelled");
            match command {
                Command::Listen => {
                    ensure!(
                        !state.speech.busy(),
                        "Wait for spoken feedback to finish before listening"
                    );
                    ensure!(
                        state.recording.as_ref().is_none_or(Recording::finished),
                        "Already listening"
                    );
                    state.recording = Some(Recording::start(
                        recognizer.unwrap(),
                        self.microphones.clone(),
                        self.audio_source(&state),
                    )?);
                    return Ok("Listening locally for up to 15 seconds. Release to submit or stop to discard.".into());
                }
                Command::Release => {
                    let recording = state.recording.take().context("No recording to release")?;
                    self.control.send_modify(|s| {
                        *s = ControlState {
                            phase: "transcribing".into(),
                            ..ControlState::idle(s.seq + 1)
                        }
                    });
                    Some(recording)
                }
                _ => {
                    ensure!(
                        state.recording.as_ref().is_none_or(Recording::finished),
                        "Listening. Release or stop first."
                    );
                    state.recording = None;
                    None
                }
            }
        };
        if let Some(recording) = recording {
            let (text, _) = tokio::time::timeout(Duration::from_secs(45), recording.finish())
                .await
                .context("Transcription timed out")??;
            return self.spoken(text, epoch).await;
        }
        if delay_secs > 0 {
            tokio::time::sleep(Duration::from_secs(delay_secs.into())).await;
        }
        match command {
            Command::Drive { goal } => self.drive(&goal, epoch).await,
            Command::Login { consent } => self.provider.lock().await.login(consent).await,
            Command::Model { slug } => self.provider.lock().await.select(slug).await,
            _ => unreachable!("handled before running task"),
        }
    }
    async fn spoken(&self, text: String, epoch: u64) -> Result<String> {
        let heard = format!("Heard: {text}");
        {
            let state = self.state.lock().unwrap();
            ensure!(state.epoch == epoch, "Cancelled");
            self.control.send_modify(|s| {
                *s = ControlState {
                    phase: "thinking".into(),
                    heard: plain(&text, 120),
                    ..ControlState::idle(s.seq + 1)
                }
            });
        }
        if matches!(
            text.to_ascii_lowercase().as_str(),
            "stop" | "cancel" | "quit" | "exit" | "never mind" | "nevermind"
        ) {
            return Ok(format!("{heard}\nCancelled"));
        }
        let text = if text.eq_ignore_ascii_case("open down loads") {
            "open downloads".into()
        } else {
            text
        };
        let outcome = self.drive(&text, epoch).await.context(heard.clone())?;
        Ok(format!("{heard}\n{outcome}"))
    }
}
#[cfg(test)]
mod tests;
