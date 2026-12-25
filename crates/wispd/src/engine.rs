mod assist;
mod drive;
pub(crate) mod screen;
use crate::provider::{self, Input, Kind, Provider};

use crate::action::{Action, Operation, Plan, parse};
use crate::speech::plain;
use crate::voice::{self, Recording};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;
use wisp_protocol::{Command, ControlMode, ControlState, SpeechMode, SttBackend};

pub trait Desktop {
    fn capabilities(&self) -> String;
    async fn resolve(&self, action: &Action) -> Result<Plan>;
    async fn execute(&self, plan: &Plan, permit: Permit<'_>) -> Result<String>;
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grants {
    allow: BTreeSet<String>,
}
enum Origin {
    Typed,
    Voice { window: Option<u64> },
}
enum Decision {
    Page(Box<screen::Task>),
    Local {
        action: Action,
        plan: Plan,
    },
    Share {
        goal: String,
        model: String,
        focus: Option<u64>,
    },
    Proposed {
        action: Action,
        plan: Plan,
    },
    Assisted(Box<assist::Task>),
}
fn share_prompt(ticket: Uuid, goal: &str, model: &str) -> String {
    format!(
        "Share this text once with {model}? No desktop content.\n{}\nAllow once: wisp allow {ticket}\nDeny: wisp deny {ticket}\nExpires in 60 seconds.",
        serde_json::to_string(goal).unwrap()
    )
}
fn proposal_prompt(ticket: Uuid, plan: &Plan) -> String {
    format!(
        "Approval required: Provider proposes {} [{}]\nAllow once: wisp allow {ticket}\nDeny: wisp deny {ticket}\nExpires in 60 seconds.",
        plan.description, plan.grant
    )
}
struct Pending {
    ticket: Uuid,
    decision: Decision,
    expires: Instant,
}
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    stt: SttBackend,
    audio_source: Option<String>,
    speech: SpeechMode,
    control: ControlMode,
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
    mode: ControlMode,
    session: bool,
    speech: crate::speech::Output,
    recording: Option<Recording>,
    pending: Option<Pending>,
    grants: Grants,
    epoch: u64,
}
pub struct Engine<D> {
    stt: voice::Stt,
    desktop: D,
    source_override: Option<String>,
    provider: tokio::sync::Mutex<Provider>,
    state: Mutex<State>,
    path: PathBuf,
    cancel: watch::Sender<u64>,
    microphones: watch::Sender<usize>,
    control: watch::Sender<ControlState>,
    busy: tokio::sync::Mutex<()>,
}

/// The last cancellation check and process spawn share the stop/revoke lock.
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
struct Cleanup<'a, D> {
    engine: &'a Engine<D>,
    epoch: u64,
    armed: bool,
}
impl<D> Drop for Cleanup<'_, D> {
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
impl<D: Desktop> Engine<D> {
    pub fn new(desktop: D, path: PathBuf) -> Result<Self> {
        let grants = match fs::read_to_string(&path) {
            Ok(s) => toml::from_str(&s).context("Invalid grants file")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Grants::default(),
            Err(e) => return Err(e.into()),
        };
        let provider = Provider::load(&path.with_file_name("provider.toml"));
        let settings: Settings = match fs::read_to_string(path.with_file_name("config.toml")) {
            Ok(s) => toml::from_str(&s)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
            Err(e) => return Err(e.into()),
        };
        ensure!(
            settings.control != ControlMode::Session,
            "Session mode is runtime only"
        );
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
            desktop,
            stt: voice::Stt::default(),
            provider: tokio::sync::Mutex::new(provider),
            path,
            state: Mutex::new(State {
                speech: crate::speech::Output::new(settings.speech),
                mode: settings.control,
                settings,
                session: false,
                memory: Vec::new(),
                current: None,
                live_token: Uuid::new_v4(),
                talk: None,
                recording: None,
                pending: None,
                grants,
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

    fn update(&self, state: &mut State, grant: &str, allow: bool) -> Result<()> {
        let mut set = state.grants.allow.clone();
        if allow {
            set.insert(grant.into());
        } else if grant == "all" {
            set.clear();
        } else {
            ensure!(set.remove(grant), "No such grant");
        }
        let next = Grants { allow: set };
        Self::save(&self.path, &next)?;
        state.grants = next;
        Ok(())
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
    fn control_status(&self, state: &State) -> String {
        let active = self
            .control
            .borrow()
            .mode
            .map_or_else(|| "off".into(), |mode| format!("on ({mode})"));
        format!(
            "Drive mode: {} · live session grant: {} · controlling desktop: {active}\nChange with wisp mode manual|autonomous|session · clear with wisp revoke session",
            state.mode,
            if state.session { "active" } else { "inactive" }
        )
    }
    fn invalidate(&self, state: &mut State) {
        state.current = None;
        state.talk = None;
        state.live_token = Uuid::new_v4();
        state.pending = None;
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
            delay_secs == 0
                || (delay_secs <= 5
                    && matches!(
                        command,
                        Ask { .. } | Allow { .. } | Screen { .. } | Visual { .. } | Drive { .. }
                    )),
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
                    Self::save(&self.path.with_file_name("config.toml"), &settings)?;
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
                    Self::save(&self.path.with_file_name("config.toml"), &settings)?;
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
                state.session = false;
            }
            return self.provider.lock().await.logout().await;
        }
        let live = if let LiveTurn { token, .. } = command {
            Some(token)
        } else {
            None
        };
        let command = if let LiveTurn { mode, .. } = command {
            Talk { mode }
        } else {
            command
        };
        let mut rx = self.cancel.subscribe();
        let epoch;
        {
            let mut state = self.state.lock().unwrap();
            if state
                .pending
                .as_ref()
                .is_some_and(|p| p.expires <= Instant::now())
            {
                state.pending = None;
            }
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
                Release | Talk { .. } if state.talk.is_some() && live.is_none() => {
                    let _ = state.talk.take().unwrap().send(());
                    return Ok("Finishing recording".into());
                }
                Talk { .. } if live.is_none() && self.busy.try_lock().is_err() => {
                    state.remember("redirected", "Redirected by user");
                    self.invalidate(&mut state);
                }
                Stop => {
                    self.invalidate(&mut state);
                    return Ok("Stopped. Already dispatched actions cannot be undone.".into());
                }
                Revoke { grant } => {
                    self.invalidate(&mut state);
                    if matches!(grant.as_str(), "session" | "all") {
                        state.session = false;
                    }
                    if grant != "session" {
                        self.update(&mut state, &grant, false)?;
                    }
                    return Ok(format!("Revoked {grant}"));
                }
                Correct { ticket, goal } => {
                    let replacement = assist::Task::new(&goal)?;
                    ensure!(
                        state
                            .pending
                            .as_ref()
                            .is_some_and(|p| p.ticket == ticket
                                && matches!(p.decision, Decision::Assisted(_))),
                        "Unknown or expired assisted decision"
                    );
                    self.invalidate(&mut state);
                    let next = state.epoch;
                    drop(state);
                    return self.offer(replacement, next);
                }
                Deny { ticket } => {
                    ensure!(
                        state.pending.as_ref().is_some_and(|p| p.ticket == ticket),
                        "Unknown or expired approval"
                    );
                    self.invalidate(&mut state);
                    return Ok("Denied".into());
                }
                Mode { mode } => {
                    if let Some(mode) = mode {
                        self.invalidate(&mut state);
                        if mode != ControlMode::Session {
                            state.session = false;
                            let settings = Settings {
                                control: mode,
                                ..state.settings.clone()
                            };
                            Self::save(&self.path.with_file_name("config.toml"), &settings)?;
                            state.settings = settings;
                        }
                        state.mode = mode;
                    }
                    return Ok(self.control_status(&state));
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
                    Self::save(&self.path.with_file_name("config.toml"), &settings)?;
                    state.settings = settings;
                    return Ok(state.speech.configure(mode));
                }
                Permissions => {
                    let grants = state
                        .grants
                        .allow
                        .iter()
                        .map(|g| format!("  {g}   ·   wisp revoke {g}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    return Ok(format!(
                        "Saved desktop permissions\n{}\nRevoke everything with wisp revoke all. Drive approval covers repeated uploads except in manual mode. Sensitive actions require review.\n{}",
                        if grants.is_empty() { "  none" } else { &grants },
                        self.control_status(&state)
                    ));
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
                    let pending = state
                        .pending
                        .as_ref()
                        .map(|p| match &p.decision {
                            Decision::Page(task) => task.prompt(p.ticket),
                            Decision::Share { goal, model, .. } => {
                                share_prompt(p.ticket, goal, model)
                            }
                            Decision::Proposed { plan, .. } => proposal_prompt(p.ticket, plan),
                            Decision::Local { plan, .. } => {
                                format!("{}  {}  [{}]", p.ticket, plan.description, plan.grant)
                            }
                            Decision::Assisted(task) => task.prompt(p.ticket),
                        })
                        .unwrap_or_else(|| "none".into());
                    return Ok(format!(
                        "Wisp {mode} · local mode\n{}\n{}\nPush-to-talk: {}\nMicrophone: {}\n{}\n{}\nPending: {pending}\nGrants: {}",
                        self.provider
                            .try_lock()
                            .map_or_else(|_| "Provider busy".into(), |a| a.status()),
                        self.control_status(&state),
                        stt_status,
                        self.audio_source(&state).unwrap_or("default"),
                        state.speech.status(),
                        self.desktop.capabilities(),
                        state
                            .grants
                            .allow
                            .iter()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                _ => (),
            }
            epoch = *rx.borrow_and_update();
        }
        let talk = matches!(command, Talk { .. });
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
        let speak = matches!(command, Ask { .. } | Allow { .. });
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
            }
        } else if speak {
            let mut state = self.state.lock().unwrap();
            if state.epoch == epoch && *self.microphones.borrow() == 0 {
                state.speech.play(&result);
            }
        }
        result
    }
    async fn run(&self, command: Command, epoch: u64, delay_secs: u8) -> Result<String> {
        let recognizer = if matches!(command, Command::Talk { .. } | Command::Listen) {
            let preference = self.state.lock().unwrap().settings.stt;
            Some(self.stt.resolve(preference).await?)
        } else {
            None
        };
        if let Command::Talk { mode } = command {
            while self.state.lock().unwrap().speech.busy() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let recording = {
                let mut state = self.state.lock().unwrap();
                ensure!(state.epoch == epoch, "Cancelled");
                ensure!(
                    state.pending.is_none(),
                    "Resolve the pending approval first"
                );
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
            let (text, focus) = tokio::time::timeout(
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
            return self.spoken(text, focus, mode, epoch).await;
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
                        state.pending.is_none(),
                        "Resolve the pending approval first"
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
            let (text, focus) = tokio::time::timeout(Duration::from_secs(45), recording.finish())
                .await
                .context("Transcription timed out")??;
            return self.spoken(text, focus, None, epoch).await;
        }
        if delay_secs > 0 {
            tokio::time::sleep(Duration::from_secs(delay_secs.into())).await;
        }
        match command {
            Command::Drive { goal, mode } => self.drive(&goal, mode, epoch).await,
            Command::Visual { goal, buttons } => {
                self.require_idle_approval()?;
                let mut provider = self.provider.lock().await;
                crate::vision::run(&mut provider, &goal, &buttons, || {
                    ensure!(self.state.lock().unwrap().epoch == epoch, "Cancelled");
                    Ok(())
                })
                .await
            }
            Command::Vision { goal } => {
                self.require_idle_approval()?;
                ensure!(
                    provider::safe(&goal, 1024),
                    "Expected one plain text question"
                );
                let mut provider = self.provider.lock().await;
                let model = provider.vision_model().await?;
                let png = crate::vision::review(&model, &goal).await?;
                let reply = provider
                    .infer(
                        Input::Image {
                            goal: &goal,
                            png: &png,
                        },
                        || {
                            ensure!(self.state.lock().unwrap().epoch == epoch, "Cancelled");
                            Ok(())
                        },
                    )
                    .await?;
                ensure!(self.state.lock().unwrap().epoch == epoch, "Cancelled");
                match reply.kind {
                    Kind::Answer | Kind::Clarify => Ok(format!("{model} · {}", reply.text)),
                    _ => bail!("Image questions cannot perform actions"),
                }
            }
            Command::Screen { goal, targets } => self.start_page(goal, targets, epoch).await,
            Command::Login { consent } => {
                self.require_idle_approval()?;
                self.provider.lock().await.login(consent).await
            }
            Command::Model { slug } => {
                self.require_idle_approval()?;
                self.provider.lock().await.select(slug).await
            }
            Command::Assist { goal, demo: true } => self.offer(assist::Task::new(&goal)?, epoch),
            Command::Assist { goal, demo: false } => {
                self.require_idle_approval()?;
                ensure!(
                    provider::safe(&goal, 1024),
                    "Expected one plain text goal up to 1024 bytes"
                );
                let focus = crate::linux::focus_id().await;
                let model = self.provider.lock().await.model().await?.to_owned();
                let ticket = Uuid::new_v4();
                let message = share_prompt(ticket, &goal, &model);
                self.pending_chat(epoch, ticket, Decision::Share { goal, model, focus })?;
                Ok(message)
            }
            Command::Allow { ticket, .. } | Command::Choose { ticket, option: _ } => {
                let decision = {
                    let mut state = self.state.lock().unwrap();
                    ensure!(state.epoch == epoch, "Cancelled");
                    let pending = state
                        .pending
                        .as_ref()
                        .filter(|p| p.ticket == ticket && p.expires > Instant::now())
                        .context("Unknown or expired approval")?;
                    match &pending.decision {
                        Decision::Assisted(task) => task.validate_decision(&command)?,
                        Decision::Page(_) | Decision::Share { .. } | Decision::Proposed { .. } => {
                            ensure!(
                                matches!(command, Command::Allow { always: false, .. }),
                                "This task requires one-time approval"
                            )
                        }
                        Decision::Local { .. } => ensure!(
                            matches!(command, Command::Allow { .. }),
                            "Expected allow or deny"
                        ),
                    }
                    state.pending.take().unwrap().decision
                };
                match decision {
                    Decision::Page(task) => self.advance_page(*task, epoch).await,
                    Decision::Share { goal, focus, .. } => {
                        self.chat_step(&goal, focus, epoch).await
                    }
                    Decision::Proposed { action, plan } => {
                        self.execute(action, plan, false, epoch).await
                    }
                    Decision::Assisted(task) => self.advance(*task, command, epoch).await,
                    Decision::Local { action, plan } => {
                        self.execute(
                            action,
                            plan,
                            matches!(command, Command::Allow { always: true, .. }),
                            epoch,
                        )
                        .await
                    }
                }
            }
            _ => self.submit(command, epoch, Origin::Typed).await,
        }
    }
    async fn spoken(
        &self,
        text: String,
        focus: Option<u64>,
        mode: Option<ControlMode>,
        epoch: u64,
    ) -> Result<String> {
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
        // The local parser also accepts "open <anything>". Only recognized
        // single applications qualify for the saved-grant shortcut.
        let action = parse(&text).ok().filter(
            |a| !matches!(a,Action::Launch(name) if crate::linux::application(name).is_err()),
        );
        let granted = if let Some(action) = &action
            && let Ok(plan) = self.desktop.resolve(action).await
        {
            self.state
                .lock()
                .unwrap()
                .grants
                .allow
                .contains(&plan.grant)
        } else {
            false
        };
        let drive = !granted && self.provider.lock().await.vision_model().await.is_ok();
        let outcome = if drive {
            self.drive(&text, mode, epoch).await
        } else {
            self.submit(
                Command::Ask {
                    text,
                    preview: false,
                },
                epoch,
                Origin::Voice { window: focus },
            )
            .await
        }
        .context(heard.clone())?;
        Ok(format!("{heard}\n{outcome}"))
    }
    fn require_idle_approval(&self) -> Result<()> {
        ensure!(
            self.state.lock().unwrap().pending.is_none(),
            "Resolve the pending decision or stop first"
        );
        Ok(())
    }
    fn pending_chat(&self, epoch: u64, ticket: Uuid, decision: Decision) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        ensure!(
            state.epoch == epoch && state.pending.is_none(),
            "Cancelled or superseded"
        );
        state.pending = Some(Pending {
            ticket,
            decision,
            expires: Instant::now() + Duration::from_secs(60),
        });
        Ok(())
    }
    async fn chat_step(&self, goal: &str, focus: Option<u64>, epoch: u64) -> Result<String> {
        let mut provider = self.provider.lock().await;
        ensure!(self.state.lock().unwrap().epoch == epoch, "Cancelled");
        let step = provider
            .infer(Input::Goal(goal), || {
                ensure!(self.state.lock().unwrap().epoch == epoch, "Cancelled");
                Ok(())
            })
            .await?;
        drop(provider);
        self.review_step(step, goal, focus, epoch).await
    }

    async fn review_step(
        &self,
        step: provider::Proposal,
        goal: &str,
        focus: Option<u64>,
        epoch: u64,
    ) -> Result<String> {
        ensure!(self.state.lock().unwrap().epoch == epoch, "Cancelled");
        let action = match step.kind {
            Kind::Answer => return Ok(format!("Provider · {}", step.text)),
            Kind::Clarify => {
                return Ok(format!(
                    "Provider asks · {}\nSubmit a revised goal with wisp assist --text.",
                    step.text
                ));
            }
            Kind::Action => parse(&step.text)?,
            Kind::Github => {
                let query = step.text;
                ensure!(
                    query.len() <= 100
                        && query
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
                        && goal
                            .split_whitespace()
                            .any(|s| s.eq_ignore_ascii_case(&query)),
                    "Expected a repository name from your goal"
                );
                Action::Github(query)
            }
        };
        let plan = self.desktop.resolve(&action).await?;
        if let Operation::Keys { window, .. } | Operation::Move { window, .. } = plan.operation {
            ensure!(
                focus == Some(window),
                "Focus changed during Provider request"
            );
        }
        let ticket = Uuid::new_v4();
        let message = proposal_prompt(ticket, &plan);
        self.pending_chat(epoch, ticket, Decision::Proposed { action, plan })?;
        Ok(message)
    }
    async fn submit(&self, command: Command, epoch: u64, origin: Origin) -> Result<String> {
        let Command::Ask { text, preview } = command else {
            unreachable!()
        };
        let (action, plan) = {
            let action = parse(&text)?;
            let plan = self.desktop.resolve(&action).await?;
            if let Origin::Voice { window: focus } = origin
                && let Operation::Keys { window, .. } | Operation::Move { window, .. } =
                    plan.operation
            {
                ensure!(
                    focus == Some(window),
                    "Focus changed or unavailable during recording. Try again."
                );
            }
            let mut state = self.state.lock().unwrap();
            ensure!(state.epoch == epoch, "Cancelled");
            let summary = format!("{}  [{}]", plan.description, plan.grant);
            if preview {
                return Ok(format!("Preview: {summary}"));
            }
            ensure!(
                state.pending.is_none(),
                "Another approval is pending. See wisp status or wisp stop."
            );
            if !state.grants.allow.contains(&plan.grant) {
                let ticket = Uuid::new_v4();
                state.pending = Some(Pending {
                    ticket,
                    decision: Decision::Local { action, plan },
                    expires: Instant::now() + Duration::from_secs(60),
                });
                return Ok(format!(
                    "Approval required: {summary}\nAllow once: wisp allow {ticket}\nAlways: wisp allow {ticket} --always\nDeny: wisp deny {ticket}\nExpires in 60 seconds."
                ));
            }
            (action, plan)
        };
        self.execute(action, plan, false, epoch).await
    }
    async fn execute(
        &self,
        action: Action,
        plan: Plan,
        always: bool,
        epoch: u64,
    ) -> Result<String> {
        let current = self.desktop.resolve(&action).await?;
        ensure!(current == plan, "Target changed. Submit a new request.");
        let outcome = self
            .desktop
            .execute(
                &plan,
                Permit {
                    state: &self.state,
                    epoch,
                },
            )
            .await?;
        // A failed or cancelled first dispatch must never create a standing grant.
        if always {
            let mut state = self.state.lock().unwrap();
            ensure!(
                state.epoch == epoch,
                "Cancelled after dispatch. Check the desktop."
            );
            self.update(&mut state, &plan.grant, true)
                .with_context(|| format!("{outcome}. Could not save permission"))?;
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests;
