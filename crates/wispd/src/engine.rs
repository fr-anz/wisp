mod drive;
mod live_duplex;
use crate::linux::atspi::AtspiWorker;
use crate::provider::Provider;
use crate::skills::SkillCache;
use crate::speech::plain;
use crate::voice::{self, Recording};
use anyhow::{Context, Result, bail, ensure};
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{broadcast, oneshot, watch};
use uuid::Uuid;
use wisp_protocol::{
    BUILD_ID, Command, ControlState, DaemonMode, MicrophoneStatus, ProviderKind, ProviderStatus,
    SpeechMode, SpeechStatus, StatusSnapshot, SttBackend, TaskEvent, VERSION,
};

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    reasoning_effort: Option<String>,
    chatgpt_model: Option<String>,
    stt: SttBackend,
    audio_source: Option<String>,
    speech: SpeechMode,
}
impl Settings {
    /// Compatible endpoints keep their own model and effort in `provider.toml`.
    fn apply(&self, provider: &mut Provider) {
        if let Provider::ChatGpt(account) = provider {
            account.effort = self.reasoning_effort.clone();
            account.preferred = self.chatgpt_model.clone();
        }
    }
}
#[derive(Clone, Serialize)]
struct Turn {
    goal: String,
    status: &'static str,
    summary: String,
    actions: usize,
}
fn task_reply(result: &Result<String>, current: Option<&Turn>) -> (&'static str, String) {
    match result {
        Ok(message) => {
            let answer = if let Some(turn) = current {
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
        Err(error) => ("error", crate::speech::error_reply(error)),
    }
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
    chatgpt: crate::chatgpt::Sessions,
    atspi: tokio::sync::Mutex<AtspiWorker>,
    skills: Mutex<Option<SkillCache>>,
    state: Mutex<State>,
    path: PathBuf,
    cancel: watch::Sender<u64>,
    microphones: watch::Sender<usize>,
    control: watch::Sender<ControlState>,
    task_events: broadcast::Sender<TaskEvent>,
    next_task_id: AtomicU64,
    hud_frozen: watch::Sender<(u64, u64)>,
    hud_watchers: AtomicUsize,
    hud_reconnect_until: Mutex<Option<Instant>>,
    busy: tokio::sync::Mutex<()>,
}

const HUD_FREEZE_TIMEOUT: Duration = Duration::from_millis(80);
/// Allow 500 ms after the slowest flight for IPC, rendering, Wayland sync and acknowledgement.
const HUD_ARRIVAL_TIMEOUT: Duration = Duration::from_millis(
    500 + (wisp_protocol::MASCOT_FLIGHT_MS * 100 / *wisp_protocol::MASCOT_SPEEDS.start()) as u64,
);
const HUD_RECONNECT_GRACE: Duration = Duration::from_secs(2);

struct HudWatcher<'a> {
    engine: &'a Engine,
    completed: bool,
}

impl Drop for HudWatcher<'_> {
    fn drop(&mut self) {
        // Readers seeing zero polls must also see the deadline for this reply.
        let mut until = self.engine.hud_reconnect_until.lock().unwrap();
        let previous = self.engine.hud_watchers.fetch_sub(1, Ordering::Relaxed);
        if self.completed {
            *until = Some(Instant::now() + HUD_RECONNECT_GRACE);
        } else if previous == 1 {
            *until = None;
        }
    }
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
/// Swaps in the permission prompt, then puts back the phase it interrupted.
fn permission_state(
    state: &mut ControlState,
    before: &mut Option<(String, String)>,
    asking: Option<bool>,
) -> bool {
    let shown = state.phase == "permission";
    match asking {
        Some(again) => {
            if !shown {
                *before = Some((state.phase.clone(), state.action.clone()));
            }
            state.phase = "permission".into();
            state.action = if again {
                "Still off. Turn on Allow Remote Interaction, then Share"
            } else {
                "Turn on Allow Remote Interaction, then Share"
            }
            .into();
        }
        None => {
            let Some((phase, action)) = before.take().filter(|_| shown) else {
                return false;
            };
            (state.phase, state.action) = (phase, action);
        }
    }
    state.seq += 1;
    true
}
impl Engine {
    pub fn new(path: PathBuf) -> Result<Self> {
        Self::with_sessions(path, crate::chatgpt::Sessions::default())
    }

    fn with_sessions(path: PathBuf, chatgpt: crate::chatgpt::Sessions) -> Result<Self> {
        let mut provider = Provider::load(&path.with_file_name("provider.toml"));
        let mut settings: Settings = match wisp_protocol::read_settings(&path) {
            Ok(s) => toml::from_str(&s).map_err(|_| anyhow::anyhow!("Invalid config.toml"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
            Err(e) => return Err(e.into()),
        };
        if let Some(value) = &settings.reasoning_effort {
            wisp_protocol::validate_effort(value)?;
            if matches!(value.as_str(), "default" | "none") {
                settings.reasoning_effort = None;
            }
        }
        settings.apply(&mut provider);
        if let Provider::ChatGpt(account) = &mut provider {
            account.sessions = chatgpt.clone();
            chatgpt.restore();
        }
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
            chatgpt,
            atspi: tokio::sync::Mutex::new(AtspiWorker::new()),
            skills: Mutex::new(SkillCache::load().ok()),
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
            task_events: broadcast::channel(64).0,
            next_task_id: AtomicU64::new(1),
            hud_frozen: watch::channel((0, 0)).0,
            hud_watchers: AtomicUsize::new(0),
            hud_reconnect_until: Mutex::new(None),
            busy: tokio::sync::Mutex::new(()),
        })
    }
    fn audio_source<'a>(&'a self, state: &'a State) -> Option<&'a str> {
        self.source_override
            .as_deref()
            .or(state.settings.audio_source.as_deref())
            .filter(|s| *s != "default")
    }

    pub(super) fn next_task_id(&self) -> u64 {
        self.next_task_id.fetch_add(1, Ordering::Relaxed)
    }

    pub async fn warm_background(&self) {
        let preference = self.state.lock().unwrap().settings.stt;
        let stt = self.stt.warm(preference);
        let provider = async {
            if let Ok(mut guard) = self.provider.try_lock() {
                guard.warm().await;
            }
        };
        tokio::join!(stt, provider);
    }

    pub(crate) fn save(path: &Path, value: &impl Serialize) -> Result<()> {
        let dir = path.parent().context("Missing config directory")?;
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(toml::to_string(value)?.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }
    /// While GNOME waits for the user, the HUD says what to turn on. Wisp cannot do it for them.
    async fn show_permission_dialog(&self, mut asking: watch::Receiver<Option<bool>>) {
        let mut before = None;
        while asking.changed().await.is_ok() {
            let again = *asking.borrow_and_update();
            self.control
                .send_if_modified(|s| permission_state(s, &mut before, again));
        }
        std::future::pending::<()>().await;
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

    /// End the task at once, then find out why sharing ended. A stop by the user ends it
    /// quietly, the same way `wisp stop` does. A fault returns the error to show, with the
    /// new epoch that owns the reply.
    async fn sharing_lost(
        &self,
        epoch: u64,
        why: impl Future<Output = (bool, anyhow::Error)>,
        rx: &mut watch::Receiver<u64>,
    ) -> Result<(u64, anyhow::Error)> {
        let (turn, heard, epoch) = {
            let mut state = self.state.lock().unwrap();
            // Stop or a new request got here first, and owns the state now.
            ensure!(state.epoch == epoch, "Cancelled");
            let turn = state.current.take();
            let heard = self.control.borrow().heard.clone();
            self.invalidate(&mut state);
            (turn, heard, *rx.borrow_and_update())
        };
        let (stopped, error) = tokio::select! {
            biased;
            _ = rx.changed() => bail!("Cancelled"),
            why = why => why,
        };
        if stopped {
            return Err(error);
        }
        let mut state = self.state.lock().unwrap();
        ensure!(state.epoch == epoch, "Cancelled");
        state.current = turn;
        // The error reply shows what was heard. Nothing changes on screen until then.
        self.control.send_if_modified(|s| {
            s.heard = heard;
            false
        });
        Ok((epoch, error))
    }

    fn hud_connected(&self) -> bool {
        self.hud_watchers.load(Ordering::Relaxed) != 0
            || self
                .hud_reconnect_until
                .lock()
                .unwrap()
                .is_some_and(|until| Instant::now() < until)
    }

    pub(super) async fn freeze_hud_for_capture(&self, epoch: u64, step: u32) -> Result<()> {
        let cancel = self.cancel.subscribe();
        let mut request = None;
        {
            let state = self.state.lock().unwrap();
            ensure!(state.epoch == epoch, "Cancelled");
            self.control.send_modify(|s| {
                s.seq += 1;
                // The control sequence stays monotonic across idle resets.
                s.freeze_epoch = s.seq;
                s.phase = "observing".into();
                s.step = step;
                s.action.clear();
                s.points.clear();
                // Snapshot before waking long polls, which drop their guards on reply.
                if self.hud_connected() {
                    request = Some((s.freeze_epoch, s.seq));
                }
            });
        }
        self.wait_for_hud_frame(request, cancel).await
    }

    /// Publish before waiting, remembering HUD subscribers before waking their long polls.
    /// Only a scene read after arrival may authorize pointer input.
    async fn wait_for_pointer_arrival<F: Future<Output = Result<bool>>>(
        &self,
        epoch: u64,
        announce: impl FnOnce(),
        recheck: impl FnOnce() -> F,
    ) -> Result<bool> {
        let cancel = self.cancel.subscribe();
        let request = {
            let state = self.state.lock().unwrap();
            ensure!(state.epoch == epoch, "Cancelled");
            let connected = self.hud_connected();
            announce();
            let control = self.control.borrow();
            if control.phase != "acting" || control.points.is_empty() {
                return Ok(true);
            }
            connected.then_some((control.seq, control.seq))
        };
        self.wait_for_hud_frame(request, cancel).await?;
        ensure!(self.state.lock().unwrap().epoch == epoch, "Cancelled");
        recheck().await
    }

    async fn wait_for_hud_frame(
        &self,
        request: Option<(u64, u64)>,
        mut cancel: watch::Receiver<u64>,
    ) -> Result<()> {
        let Some((freeze_epoch, seq)) = request else {
            return Ok(());
        };
        let arrival = {
            let control = self.control.borrow();
            control.seq == seq
                && control.freeze_epoch == 0
                && control.phase == "acting"
                && !control.points.is_empty()
        };
        let limit = if arrival {
            HUD_ARRIVAL_TIMEOUT
        } else {
            HUD_FREEZE_TIMEOUT
        };
        let mut frozen = self.hud_frozen.subscribe();
        tokio::select! {
            biased;
            _ = cancel.changed() => bail!("Cancelled"),
            result = tokio::time::timeout(limit,
                frozen.wait_for(|&(e, s)| e >= freeze_epoch && s >= seq)) => {
                // Only a full arrival timeout clears reconnect grace; a slow 80 ms
                // capture frame must not make the next pointer action skip waiting.
                if arrival && result.is_err() {
                    let mut until = self.hud_reconnect_until.lock().unwrap();
                    if self.hud_watchers.load(Ordering::Relaxed) == 0 {
                        *until = None;
                    }
                }
                Ok(())
            },
        }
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
        if let HudFrozen { epoch, seq } = command {
            *self.hud_reconnect_until.lock().unwrap() = Some(Instant::now() + HUD_RECONNECT_GRACE);
            self.hud_frozen.send_modify(|cur| {
                if (epoch, seq) > *cur {
                    *cur = (epoch, seq);
                }
            });
            return Ok("ok".into());
        }
        if let WatchControlJson { after_seq } = command {
            self.hud_watchers.fetch_add(1, Ordering::Relaxed);
            let mut watcher = HudWatcher {
                engine: self,
                completed: false,
            };
            let mut rx = self.control.subscribe();
            let _ = tokio::time::timeout(
                Duration::from_secs(8),
                rx.wait_for(|s| Some(s.seq) != after_seq),
            )
            .await;
            let reply = serde_json::to_string(&*rx.borrow())?;
            watcher.completed = true;
            return Ok(reply);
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
        if matches!(command, Stt { .. } | Status | StatusJson) {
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
            if matches!(command, Stt { .. }) {
                return Ok(self.stt.status(preference).await);
            }
            let stt = self.stt.status_snapshot(preference).await;
            let capabilities = crate::linux::capability_map();
            let provider = self.provider.try_lock().map_or_else(
                |_| ProviderStatus {
                    kind: ProviderKind::Busy,
                    label: "Provider busy".into(),
                    endpoint: None,
                    model: None,
                    effort: "default".into(),
                    signed_in: false,
                    plan_use_disabled: false,
                    busy: true,
                    summary: "Provider busy".into(),
                },
                |provider| provider.status_snapshot(),
            );
            let (mode, microphone, speech) = {
                let state = self.state.lock().unwrap();
                let mode = if state.talk.is_some() {
                    DaemonMode::Listening
                } else if let Some(recording) = &state.recording {
                    if recording.finished() {
                        DaemonMode::CaptureFailed
                    } else {
                        DaemonMode::Listening
                    }
                } else if self.busy.try_lock().is_err() {
                    DaemonMode::Busy
                } else {
                    DaemonMode::Idle
                };
                let microphone = MicrophoneStatus {
                    current: self.audio_source(&state).unwrap_or("default").into(),
                    env_override: self.source_override.is_some(),
                };
                let speech = SpeechStatus {
                    mode: state.settings.speech,
                    summary: state.speech.status(),
                };
                (mode, microphone, speech)
            };
            if matches!(command, StatusJson) {
                return Ok(serde_json::to_string(&StatusSnapshot {
                    version: VERSION,
                    build_id: BUILD_ID.into(),
                    mode,
                    provider,
                    stt,
                    microphone,
                    speech,
                    capabilities,
                })?);
            }
            return Ok(format!(
                "Wisp {mode}\n{}\n{}\nMicrophone: {}\n{}\n{}",
                provider.summary,
                stt.summary,
                microphone.current,
                speech.summary,
                capabilities.summary
            ));
        }
        if let VoiceSettings {
            stt,
            audio_source,
            speech,
        } = command
        {
            voice::validate_source(&audio_source)?;
            let mut state = self.state.lock().unwrap();
            let settings = Settings {
                stt,
                audio_source: (audio_source != "default").then_some(audio_source),
                speech,
                ..state.settings.clone()
            };
            Self::save(&self.path, &settings)?;
            state.settings = settings;
            return Ok(state.speech.configure(speech));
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
                match wisp_audio::list_sources().await {
                    Ok(sources) => message.push_str(&wisp_audio::format_source_list(&sources)),
                    Err(e) => message.push_str(&format!("Unavailable ({e})")),
                }
            }
            return Ok(message);
        }
        if matches!(command, ReloadProvider) {
            {
                let mut state = self.state.lock().unwrap();
                self.invalidate(&mut state);
                state.memory.clear();
            }
            let mut provider = self.provider.lock().await;
            let next = Provider::load(&self.path.with_file_name("provider.toml"));
            if !matches!(
                (&*provider, &next),
                (Provider::ChatGpt(_), Provider::ChatGpt(_))
            ) {
                *provider = next;
                self.state.lock().unwrap().settings.apply(&mut provider);
                if let Provider::ChatGpt(account) = &mut *provider {
                    account.sessions = self.chatgpt.clone();
                    self.chatgpt.restore();
                }
            } else {
                provider.reset_chain();
            }
            if let Provider::Disabled(reason) = &*provider {
                bail!(*reason);
            }
            return Ok(provider.status());
        }
        if let Effort { effort } = command {
            let mut provider = self.provider.lock().await;
            if let Some(value) = effort {
                wisp_protocol::validate_effort(&value)?;
                let effort = (!matches!(value.as_str(), "default" | "none")).then_some(value);
                if matches!(*provider, Provider::ChatGpt(_)) {
                    let mut state = self.state.lock().unwrap();
                    let settings = Settings {
                        reasoning_effort: effort.clone(),
                        ..state.settings.clone()
                    };
                    Self::save(&self.path, &settings)?;
                    state.settings = settings;
                }
                provider.set_effort(&self.path.with_file_name("provider.toml"), effort)?;
            }
            return Ok(format!("effort {}", provider.effort().unwrap_or("default")));
        }
        if matches!(command, Logout) {
            {
                let mut state = self.state.lock().unwrap();
                self.invalidate(&mut state);
                state.memory.clear();
            }
            let mut provider = self.provider.lock().await;
            if matches!(&*provider, Provider::ChatGpt(_)) {
                return provider.logout().await;
            }
            drop(provider);
            self.chatgpt.logout().await?;
            return Ok("Signed out of ChatGPT. Local commands remain available.".into());
        }
        let live = if let LiveTurn { token, .. } = command {
            Some(token)
        } else {
            None
        };
        let mut command = if let LiveTurn { .. } = command {
            Talk
        } else {
            command
        };
        let mut rx = self.cancel.subscribe();
        let mut epoch;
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
                    if let Ok(mut provider) = self.provider.try_lock() {
                        provider.reset_chain();
                    }
                    return Ok("Session memory cleared".into());
                }
                Release | Talk if state.talk.is_some() && live.is_none() => {
                    let _ = state.talk.take().unwrap().send(());
                    return Ok("Finishing recording".into());
                }
                Ptt if state.recording.as_ref().is_some_and(|r| !r.finished()) => {
                    command = Release;
                }
                Talk | Ptt if live.is_none() && self.busy.try_lock().is_err() => {
                    state.remember("redirected", "Redirected by user");
                    self.invalidate(&mut state);
                }
                Stop => {
                    self.invalidate(&mut state);
                    return Ok("Stopped. Already dispatched actions cannot be undone.".into());
                }
                Speech { mode } => {
                    let settings = Settings {
                        speech: mode,
                        ..state.settings.clone()
                    };
                    Self::save(&self.path, &settings)?;
                    state.settings = settings;
                    return Ok(state.speech.configure(mode));
                }
                _ => (),
            }
            epoch = *rx.borrow_and_update();
        }
        let talk = matches!(command, Talk);
        let voice = talk || matches!(command, Release);
        let hud = voice || matches!(command, Drive { .. } | LiveDuplex | LiveDuplexAt { .. });
        let _busy = if (talk || matches!(command, Ptt)) && live.is_none() {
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
        let sharing = drive::sharing_ended();
        tokio::pin!(sharing);
        let asking = drive::asking();
        let result = tokio::select! {
            biased;
            _=rx.changed()=>bail!("Cancelled"),
            loss=&mut sharing=>Err(loss),
            _=self.show_permission_dialog(asking)=>unreachable!(),
            result=self.run(command,epoch,delay_secs)=>Ok(result),
        };
        let result = match result {
            // The task can trip over the lost session just before we hear of it.
            Ok(Err(error)) => sharing.now_or_never().map_or(Ok(Err(error)), Err),
            result => result,
        };
        let result = match result {
            Ok(result) => result,
            Err(loss) => {
                let error;
                (epoch, error) = self.sharing_lost(epoch, loss.reason(), &mut rx).await?;
                Err(error)
            }
        };
        cleanup.armed = false;
        if hud {
            let mut state = self.state.lock().unwrap();
            ensure!(state.epoch == epoch, "Cancelled");
            state.talk = None;
            if live.is_some()
                && result
                    .as_ref()
                    .is_err_and(|e| e.root_cause().to_string() == "No speech detected")
            {
                self.control.send_modify(|s| {
                    *s = ControlState {
                        phase: "listening".into(),
                        ..ControlState::idle(s.seq + 1)
                    };
                });
                let control = self.control.clone();
                let seq = control.borrow().seq;
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                    control.send_if_modified(|s| {
                        if s.seq != seq {
                            return false;
                        }
                        *s = ControlState::idle(seq + 1);
                        true
                    });
                });
                return result;
            }
            let (phase, reply) = task_reply(&result, state.current.as_ref());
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
                tokio::time::sleep(Duration::from_millis(5500)).await;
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
                match &result {
                    Ok(_) => state.speech.speak_reply(&reply),
                    Err(error) => state.speech.speak_error(error),
                }
            } else if !voice && *self.microphones.borrow() == 0 {
                state.speech.play(&result);
            }
        }
        result
    }
    async fn run(&self, command: Command, epoch: u64, delay_secs: u8) -> Result<String> {
        let recognizer = if matches!(command, Command::Talk | Command::Listen | Command::Ptt) {
            let preference = self.state.lock().unwrap().settings.stt;
            Some(self.stt.resolve(preference).await?)
        } else {
            None
        };
        if let Some(recognizer) = recognizer {
            let automatic = matches!(command, Command::Talk);
            while self.state.lock().unwrap().speech.busy() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let source = {
                let state = self.state.lock().unwrap();
                ensure!(state.epoch == epoch, "Cancelled");
                ensure!(
                    state.recording.as_ref().is_none_or(Recording::finished),
                    "Release or stop first"
                );
                self.audio_source(&state).map(str::to_owned)
            };
            let stream = voice::open_microphone(source).await?;
            let mut recording = {
                let mut state = self.state.lock().unwrap();
                ensure!(state.epoch == epoch, "Cancelled");
                let control = self.control.clone();
                let mut seq = self.control.borrow().seq + 1;
                self.control.send_replace(ControlState {
                    phase: "listening".into(),
                    ..ControlState::idle(seq)
                });
                let mut recording = Recording::start(
                    recognizer,
                    self.microphones.clone(),
                    stream,
                    automatic,
                    move |level| {
                        control.send_if_modified(|s| {
                            if s.seq != seq {
                                return false;
                            }
                            seq += 1;
                            s.seq = seq;
                            if let Some(level) = level {
                                s.level = level;
                            } else {
                                *s = ControlState::idle(seq);
                            }
                            true
                        });
                    },
                );
                if !automatic {
                    state.recording = Some(recording);
                    return Ok("Listening locally for up to 30 seconds. Use ptt or release to submit, stop to discard.".into());
                }
                state.talk = Some(recording.take_release());
                recording
            };
            let onset = recording.on_speech();
            let preflight = async {
                if let Some(onset) = onset
                    && onset.await.is_ok()
                    && let Ok(mut provider) = self.provider.try_lock()
                {
                    provider.warm().await;
                }
            };
            let transcribe = tokio::time::timeout(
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
            );
            let transcript = tokio::select! {
                biased;
                res = transcribe => res.context("Transcription timed out")??,
                _ = async {
                    preflight.await;
                    std::future::pending::<()>().await;
                } => unreachable!(),
            };
            return self.spoken(transcript, epoch).await;
        }
        let recording = {
            let mut state = self.state.lock().unwrap();
            ensure!(state.epoch == epoch, "Cancelled");
            match command {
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
            let transcript = tokio::time::timeout(Duration::from_secs(45), recording.finish())
                .await
                .context("Transcription timed out")??;
            return self.spoken(transcript, epoch).await;
        }
        if delay_secs > 0 {
            tokio::time::sleep(Duration::from_secs(delay_secs.into())).await;
        }
        match command {
            Command::Drive { goal } => self.drive(&goal, epoch, None).await,
            Command::LiveDuplex => self.live_duplex(epoch, None).await,
            Command::LiveDuplexAt { origin } => self.live_duplex(epoch, Some(&origin)).await,
            Command::Login { consent } => self.provider.lock().await.login(consent).await,
            Command::Model { slug } => {
                let mut provider = self.provider.lock().await;
                let chosen = slug.is_some();
                let listing = provider
                    .select(&self.path.with_file_name("provider.toml"), slug)
                    .await?;
                if chosen && let Provider::ChatGpt(account) = &*provider {
                    let mut state = self.state.lock().unwrap();
                    let settings = Settings {
                        chatgpt_model: account.preferred.clone(),
                        ..state.settings.clone()
                    };
                    Self::save(&self.path, &settings)?;
                    state.settings = settings;
                }
                Ok(listing)
            }
            _ => unreachable!("handled before running task"),
        }
    }
    async fn spoken(
        &self,
        (text, focus): (String, Option<voice::Focus>),
        epoch: u64,
    ) -> Result<String> {
        let heard = format!("Heard: {text}");
        let cancel = self.cancel.subscribe();
        let mut request = None;
        {
            let state = self.state.lock().unwrap();
            ensure!(state.epoch == epoch, "Cancelled");
            self.control.send_modify(|s| {
                *s = ControlState {
                    phase: "thinking".into(),
                    heard: plain(&text, 120),
                    ..ControlState::idle(s.seq + 1)
                };
                // Do not let a fast local action overwrite this before the HUD commits it.
                // Reuse the monotonic frame acknowledgement without freezing this animation.
                if self.hud_watchers.load(Ordering::Relaxed) != 0 {
                    request = Some((s.seq, s.seq));
                }
            });
        }
        self.wait_for_hud_frame(request, cancel).await?;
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
        let outcome = self
            .drive(&text, epoch, focus.as_ref())
            .await
            .context(heard.clone())?;
        Ok(format!("{heard}\n{outcome}"))
    }
}
#[cfg(test)]
mod tests;

#[cfg(test)]
mod hud_tests {
    use super::*;

    fn setup() -> Result<(tempfile::TempDir, Engine)> {
        let dir = tempfile::tempdir()?;
        let engine = Engine::with_sessions(
            dir.path().join("config.toml"),
            crate::chatgpt::Sessions::isolated(),
        )?;
        engine.control.send_modify(|s| {
            s.active = true;
            s.phase = "acting".into();
            s.seq = 3;
        });
        Ok((dir, engine))
    }

    // Poll in a fixed order without scheduler sleeps or a live socket.
    fn watch(engine: &Engine) -> impl Future<Output = Result<String>> + '_ {
        let mut poll = Box::pin(engine.handle(Command::WatchControlJson {
            after_seq: Some(engine.control.borrow().seq),
        }));
        assert!(poll.as_mut().now_or_never().is_none());
        assert_eq!(engine.hud_watchers.load(Ordering::Relaxed), 1);
        poll
    }

    fn pointer(engine: &Engine, action: &str) {
        engine.control.send_modify(|s| {
            s.seq += 1;
            s.active = true;
            s.freeze_epoch = 0;
            s.phase = "acting".into();
            s.action = action.into();
            s.points = if action == "Drag" {
                vec![[100, 200], [700, 800]]
            } else {
                vec![[100, 200]]
            };
        });
    }

    #[tokio::test]
    async fn pointer_actions_wait_for_arrival_then_recheck_but_other_actions_do_not() -> Result<()>
    {
        use std::cell::Cell;
        let (_dir, engine) = setup()?;
        let checks = Cell::new(0);
        for action in [
            "Move",
            "Click",
            "Double-click",
            "Right-click",
            "Middle-click",
            "Drag",
            "Scroll",
        ] {
            let watcher = watch(&engine);
            pointer(&engine, action);
            let mut pending = Box::pin(engine.wait_for_pointer_arrival(
                0,
                || {},
                || async {
                    checks.set(checks.get() + 1);
                    Ok(true)
                },
            ));
            assert!(pending.as_mut().now_or_never().is_none(), "{action}");
            let before = checks.get();
            let control: ControlState = serde_json::from_str(&watcher.now_or_never().unwrap()?)?;
            engine
                .handle(Command::HudFrozen {
                    epoch: control.seq,
                    seq: control.seq,
                })
                .await?;
            assert!(pending.now_or_never().unwrap()?);
            assert_eq!(checks.get(), before + 1);
        }
        for action in [
            "Type",
            "Key",
            "Launch",
            "Focus",
            "Place",
            "Workspace",
            "Wait",
        ] {
            let _watcher = watch(&engine);
            engine.control.send_modify(|s| {
                s.seq += 1;
                s.phase = if action == "Wait" {
                    "waiting"
                } else {
                    "acting"
                }
                .into();
                s.action = action.into();
                s.points.clear();
            });
            assert!(
                engine
                    .wait_for_pointer_arrival(
                        0,
                        || {},
                        || async {
                            panic!("Non-pointer steps must not add a HUD wait or a scene read");
                        }
                    )
                    .now_or_never()
                    .unwrap()?
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn arrival_keeps_its_subscriber_snapshot_when_announcement_finishes_a_long_poll()
    -> Result<()> {
        let (_dir, engine) = setup()?;
        let mut watcher = Some(watch(&engine));
        let mut pending = Box::pin(engine.wait_for_pointer_arrival(
            0,
            || {
                pointer(&engine, "Click");
                watcher.take().unwrap().now_or_never().unwrap().unwrap();
                assert_eq!(engine.hud_watchers.load(Ordering::Relaxed), 0);
            },
            || async { Ok(true) },
        ));
        assert!(pending.as_mut().now_or_never().is_none());
        let seq = engine.control.borrow().seq;
        engine
            .handle(Command::HudFrozen { epoch: seq, seq })
            .await?;
        assert!(pending.now_or_never().unwrap()?);
        Ok(())
    }

    fn complete_poll(engine: &Engine, phase: &str) -> Result<()> {
        let poll = watch(engine);
        engine.control.send_modify(|s| {
            s.seq += 1;
            s.phase = phase.into();
        });
        let state: ControlState = serde_json::from_str(&poll.now_or_never().unwrap()?)?;
        assert_eq!(state.phase, phase);
        assert_eq!(engine.hud_watchers.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[tokio::test]
    async fn arrival_waits_between_control_polls_before_rechecking() -> Result<()> {
        for phase in ["observing", "thinking"] {
            let (_dir, engine) = setup()?;
            complete_poll(&engine, phase)?;
            let checked = std::cell::Cell::new(false);
            let mut pending = Box::pin(engine.wait_for_pointer_arrival(
                0,
                || pointer(&engine, "Click"),
                || async {
                    checked.set(true);
                    Ok(true)
                },
            ));
            assert!(pending.as_mut().now_or_never().is_none());
            assert!(!checked.get());
            let seq = engine.control.borrow().seq;
            engine
                .handle(Command::HudFrozen { epoch: seq, seq })
                .await?;
            assert!(pending.now_or_never().unwrap()?);
            assert!(checked.get());
        }
        Ok(())
    }

    #[tokio::test]
    async fn capture_freeze_timeout_preserves_reconnect_grace_for_next_arrival() -> Result<()> {
        let (_dir, engine) = setup()?;
        complete_poll(&engine, "thinking")?;
        engine.freeze_hud_for_capture(0, 1).await?;
        assert!(engine.hud_connected());
        let mut pending = Box::pin(engine.wait_for_pointer_arrival(
            0,
            || pointer(&engine, "Click"),
            || async { Ok(true) },
        ));
        assert!(pending.as_mut().now_or_never().is_none());
        let seq = engine.control.borrow().seq;
        engine
            .handle(Command::HudFrozen { epoch: seq, seq })
            .await?;
        assert!(pending.now_or_never().unwrap()?);
        Ok(())
    }

    #[tokio::test]
    async fn killed_hud_after_reply_only_delays_one_arrival() -> Result<()> {
        let (_dir, engine) = setup()?;
        complete_poll(&engine, "thinking")?;
        let arrival = || {
            engine.wait_for_pointer_arrival(0, || pointer(&engine, "Click"), || async { Ok(true) })
        };
        let start = Instant::now();
        assert!(
            tokio::time::timeout(HUD_ARRIVAL_TIMEOUT + Duration::from_millis(250), arrival())
                .await??
        );
        assert!(start.elapsed() >= HUD_ARRIVAL_TIMEOUT);
        assert!(!engine.hud_connected());
        assert!(arrival().now_or_never().unwrap()?);
        Ok(())
    }

    #[tokio::test]
    async fn live_tools_read_scene_after_pointer_arrival_or_immediately_for_text() -> Result<()> {
        use crate::live::LiveToolCall;
        let (_dir, engine) = setup()?;
        let _watcher = watch(&engine);
        let mut call = LiveToolCall {
            id: "1".into(),
            name: "click".into(),
            step_command: "click 123 456".into(),
        };
        let reads = std::cell::Cell::new(0);
        let read = || async {
            reads.set(reads.get() + 1);
            Ok(())
        };
        let mut pending = Box::pin(engine.prepare_live_tool(0, 1, &call, read()));
        assert!(pending.as_mut().now_or_never().is_none());
        assert_eq!(reads.get(), 0);
        let state = engine.control.borrow().clone();
        assert_eq!((state.phase.as_str(), state.step), ("acting", 1));
        assert_eq!(state.action, "Click");
        assert_eq!(state.points, [[123, 456]]);
        engine
            .handle(Command::HudFrozen {
                epoch: state.seq,
                seq: state.seq,
            })
            .await?;
        pending.now_or_never().unwrap()?;
        assert_eq!(reads.get(), 1);
        call.step_command = "type hello".into();
        engine
            .prepare_live_tool(0, 2, &call, read())
            .now_or_never()
            .unwrap()?;
        assert_eq!(reads.get(), 2);
        let state = engine.control.borrow();
        assert_eq!(state.action, "Type");
        assert!(state.points.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn headless_pointer_arrival_rechecks_without_yielding() -> Result<()> {
        let (_dir, engine) = setup()?;
        engine
            .handle(Command::HudFrozen { epoch: 3, seq: 3 })
            .await?;
        assert!(engine.hud_connected());
        drop(watch(&engine));
        pointer(&engine, "Click");
        assert!(
            engine
                .wait_for_pointer_arrival(0, || {}, || async { Ok(true) })
                .now_or_never()
                .unwrap()?
        );
        Ok(())
    }

    #[tokio::test]
    async fn silent_and_killed_hud_pointer_waits_have_a_fixed_deadline() -> Result<()> {
        for killed in [false, true] {
            let (_dir, engine) = setup()?;
            let mut watcher = Some(watch(&engine));
            pointer(&engine, "Click");
            let start = Instant::now();
            let mut pending =
                Box::pin(engine.wait_for_pointer_arrival(0, || {}, || async { Ok(true) }));
            assert!(pending.as_mut().now_or_never().is_none());
            if killed {
                drop(watcher.take());
            }
            assert!(
                tokio::time::timeout(HUD_ARRIVAL_TIMEOUT + Duration::from_millis(250), pending)
                    .await??
            );
            drop(watcher);
            assert!(start.elapsed() >= HUD_ARRIVAL_TIMEOUT);
        }
        Ok(())
    }

    #[tokio::test]
    async fn stop_during_arrival_prevents_input_even_when_ack_is_ready() -> Result<()> {
        use std::cell::Cell;
        for (gap, acknowledge) in [(false, false), (false, true), (true, false), (true, true)] {
            let (_dir, engine) = setup()?;
            let _watcher = if gap {
                complete_poll(&engine, "observing")?;
                None
            } else {
                Some(watch(&engine))
            };
            pointer(&engine, "Click");
            let seq = engine.control.borrow().seq;
            let inputs = Cell::new(0);
            let mut action = Box::pin(async {
                if engine
                    .wait_for_pointer_arrival(0, || {}, || async { Ok(true) })
                    .await?
                {
                    Permit {
                        state: &engine.state,
                        epoch: 0,
                    }
                    .dispatch(|| {
                        inputs.set(inputs.get() + 1);
                        Ok(())
                    })?;
                }
                Ok::<_, anyhow::Error>(())
            });
            assert!(action.as_mut().now_or_never().is_none());
            engine.handle(Command::Stop).await?;
            if acknowledge {
                engine
                    .handle(Command::HudFrozen { epoch: seq, seq })
                    .await?;
            }
            assert_eq!(
                action.now_or_never().unwrap().unwrap_err().to_string(),
                "Cancelled"
            );
            assert_eq!(inputs.get(), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn scene_change_or_sensitive_field_during_arrival_prevents_input() -> Result<()> {
        use std::cell::Cell;
        for sensitive in [false, true] {
            let (_dir, engine) = setup()?;
            let _watcher = watch(&engine);
            pointer(&engine, "Click");
            let seq = engine.control.borrow().seq;
            let changed = Cell::new(false);
            let inputs = Cell::new(0);
            let mut action = Box::pin(async {
                if engine
                    .wait_for_pointer_arrival(
                        0,
                        || {},
                        || async {
                            if sensitive && changed.get() {
                                bail!("Close sensitive fields before desktop control");
                            }
                            Ok(!changed.get())
                        },
                    )
                    .await?
                {
                    Permit {
                        state: &engine.state,
                        epoch: 0,
                    }
                    .dispatch(|| {
                        inputs.set(inputs.get() + 1);
                        Ok(())
                    })?;
                }
                Ok::<_, anyhow::Error>(())
            });
            assert!(action.as_mut().now_or_never().is_none());
            changed.set(true);
            engine
                .handle(Command::HudFrozen { epoch: seq, seq })
                .await?;
            let result = action.now_or_never().unwrap();
            if sensitive {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "Close sensitive fields before desktop control"
                );
            } else {
                result?;
            }
            assert_eq!(inputs.get(), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn spoken_publishes_redacted_heard_before_task_validation() -> Result<()> {
        let (_dir, engine) = setup()?;
        for secret in ["password=planted-password", "Verification code 123-456"] {
            // Oversize goals fail validation before touching the desktop or a provider.
            let text = format!("{secret} {}", "x".repeat(1024));
            let result = engine.spoken((text, None), 0).now_or_never().unwrap();
            assert_eq!(
                result.unwrap_err().root_cause().to_string(),
                "Expected a plain text goal"
            );
            let control = engine.control.borrow().clone();
            assert_eq!(control.phase, "thinking");
            assert!(!control.active && control.points.is_empty());
            assert_eq!(control.heard, "[redacted]");
            let json = serde_json::to_string(&control)?;
            assert!(!json.contains("planted-password") && !json.contains("123-456"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn spoken_waits_for_its_presented_frame_before_starting_the_task() -> Result<()> {
        let (_dir, engine) = setup()?;
        let watcher = watch(&engine);
        // Too long for a task, so it fails validation. One long word would be redacted.
        let text = "open downloads ".repeat(80);
        let mut spoken = Box::pin(engine.spoken((text, None), 0));
        assert!(spoken.as_mut().now_or_never().is_none());
        let state: ControlState = serde_json::from_str(&watcher.now_or_never().unwrap()?)?;
        assert_eq!(state.phase, "thinking");
        assert!(!state.active && state.points.is_empty());
        assert!(state.heard.starts_with("open downloads"));
        assert_eq!(
            state.freeze_epoch, 0,
            "A presentation barrier must not hide the transcript"
        );
        engine
            .handle(Command::HudFrozen {
                epoch: state.seq,
                seq: state.seq,
            })
            .await?;
        let error = spoken.now_or_never().unwrap().unwrap_err();
        assert_eq!(error.root_cause().to_string(), "Expected a plain text goal");
        Ok(())
    }

    #[tokio::test]
    async fn stop_interrupts_the_transcript_presentation_barrier() -> Result<()> {
        let (_dir, engine) = setup()?;
        let _watcher = watch(&engine);
        let mut spoken = Box::pin(engine.spoken(("open downloads".into(), None), 0));
        assert!(spoken.as_mut().now_or_never().is_none());
        engine.handle(Command::Stop).await?;
        assert_eq!(
            spoken.now_or_never().unwrap().unwrap_err().to_string(),
            "Cancelled"
        );
        Ok(())
    }

    #[tokio::test]
    async fn headless_freeze_never_yields_after_disconnect() -> Result<()> {
        let (_dir, engine) = setup()?;
        drop(watch(&engine));
        assert_eq!(engine.hud_watchers.load(Ordering::Relaxed), 0);
        let start = Instant::now();
        engine
            .freeze_hud_for_capture(0, 1)
            .now_or_never()
            .unwrap()?;
        assert!(start.elapsed() < Duration::from_millis(10));
        let first = engine.control.borrow().clone();
        assert_eq!(first.seq, 4);
        assert!(first.freeze_epoch > 0);
        engine
            .control
            .send_replace(ControlState::idle(first.seq + 1));
        engine
            .freeze_hud_for_capture(0, 2)
            .now_or_never()
            .unwrap()?;
        assert!(engine.control.borrow().freeze_epoch > first.freeze_epoch);
        Ok(())
    }

    #[tokio::test]
    async fn freeze_waits_for_both_coordinates_while_busy() -> Result<()> {
        let (_dir, engine) = setup()?;
        let _busy = engine.busy.lock().await;
        let _provider = engine.provider.lock().await;
        let watcher = watch(&engine);
        let mut freeze = std::pin::pin!(engine.freeze_hud_for_capture(0, 2));
        assert!(freeze.as_mut().now_or_never().is_none());
        let state: ControlState = serde_json::from_str(&watcher.now_or_never().unwrap()?)?;
        assert_eq!(engine.hud_watchers.load(Ordering::Relaxed), 0);
        assert_eq!((state.phase.as_str(), state.step), ("observing", 2));
        let (epoch, seq) = (state.freeze_epoch, state.seq);
        for (epoch, seq) in [(epoch - 1, seq), (epoch, seq - 1)] {
            engine.handle(Command::HudFrozen { epoch, seq }).await?;
            assert!(freeze.as_mut().now_or_never().is_none());
        }
        let start = Instant::now();
        assert_eq!(
            engine
                .handle(Command::HudFrozen { epoch, seq })
                .now_or_never()
                .unwrap()?,
            "ok"
        );
        freeze.now_or_never().unwrap()?;
        assert!(start.elapsed() < Duration::from_millis(20));
        engine
            .handle(Command::HudFrozen { epoch: 0, seq: 0 })
            .await?;
        assert_eq!(*engine.hud_frozen.borrow(), (epoch, seq));
        Ok(())
    }

    #[tokio::test]
    async fn stop_interrupts_stalled_hud() -> Result<()> {
        let (_dir, engine) = setup()?;
        let _watcher = watch(&engine);
        let mut freeze = std::pin::pin!(engine.freeze_hud_for_capture(0, 1));
        assert!(freeze.as_mut().now_or_never().is_none());
        let start = Instant::now();
        engine.handle(Command::Stop).await?;
        assert_eq!(
            freeze.now_or_never().unwrap().unwrap_err().to_string(),
            "Cancelled"
        );
        assert!(start.elapsed() < Duration::from_millis(25));
        assert!(engine.freeze_hud_for_capture(0, 2).await.is_err());
        assert_eq!(engine.control.borrow().freeze_epoch, 0);
        Ok(())
    }

    #[tokio::test]
    async fn stalled_hud_times_out_without_stop() -> Result<()> {
        let (_dir, engine) = setup()?;
        let _watcher = watch(&engine);
        let start = Instant::now();
        tokio::time::timeout(Duration::from_secs(1), engine.freeze_hud_for_capture(0, 1)).await??;
        assert!(start.elapsed() >= Duration::from_millis(80));
        Ok(())
    }
}

#[cfg(test)]
mod ipc_tests {
    use super::*;

    #[tokio::test]
    async fn logout_clears_chatgpt_without_changing_the_active_backend() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let sessions = crate::chatgpt::Sessions::isolated();
        sessions.sign_in_session_only().await;
        let engine = Engine::with_sessions(dir.path().join("config.toml"), sessions.clone())?;
        *engine.provider.lock().await =
            Provider::Disabled(crate::safe_message::SafeMessage::PROVIDER_CONFIG);
        assert!(sessions.signed_in());
        engine.handle(Command::Logout).await?;
        assert!(!sessions.signed_in());
        assert_eq!(
            engine.provider.lock().await.status(),
            crate::safe_message::SafeMessage::PROVIDER_CONFIG.to_string()
        );
        Ok(())
    }

    #[tokio::test]
    async fn detached_effort_commits_after_serve_returns() -> Result<()> {
        use wisp_protocol::{Request, RequestOwnership, write};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let server = std::sync::Arc::new(crate::Server {
            engine: Engine::with_sessions(path.clone(), crate::chatgpt::Sessions::isolated())?,
            session: Uuid::new_v4(),
        });
        let guard = server.engine.provider.lock().await;
        let (mut client, peer) = tokio::net::UnixStream::pair()?;
        let req = Request::with_ownership(
            Command::Effort {
                effort: Some("high".into()),
            },
            0,
            RequestOwnership::Detached,
        );
        write(&mut client, &req).await?;
        drop(client);
        tokio::time::timeout(Duration::from_secs(1), crate::serve(peer, server.clone())).await??;
        assert!(!path.exists());
        drop(guard);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !path.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert_eq!(server.engine.provider.lock().await.effort(), Some("high"));
        Ok(())
    }

    #[tokio::test]
    async fn typed_and_text_status_share_probes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let engine = Engine::with_sessions(
            dir.path().join("config.toml"),
            crate::chatgpt::Sessions::isolated(),
        )?;
        let status: StatusSnapshot =
            serde_json::from_str(&engine.handle(Command::StatusJson).await?)?;
        assert_eq!(status.version, VERSION);
        assert_eq!(status.build_id, BUILD_ID);
        assert_eq!(status.mode, DaemonMode::Idle);
        assert_eq!(status.provider.kind, ProviderKind::ChatGpt);
        assert!(!status.provider.signed_in);
        assert_eq!(status.stt.preference, SttBackend::Auto);
        assert_eq!(
            status.microphone.current,
            engine.source_override.as_deref().unwrap_or("default")
        );
        assert_eq!(
            status.microphone.env_override,
            engine.source_override.is_some()
        );
        assert_eq!(status.speech.mode, SpeechMode::default());
        assert_eq!(
            status.capabilities.desktop,
            crate::linux::desktop::Desktop::current().name()
        );
        assert!(matches!(
            status.capabilities.desktop.as_str(),
            "niri" | "gnome" | "kde" | "hyprland" | "sway" | "unknown"
        ));
        assert!(
            status
                .capabilities
                .items
                .iter()
                .any(|item| item.name == "capture")
        );
        assert_eq!(
            engine.handle(Command::Status).await?,
            format!(
                "Wisp idle\n{}\n{}\nMicrophone: {}\n{}\n{}",
                status.provider.summary,
                status.stt.summary,
                status.microphone.current,
                status.speech.summary,
                status.capabilities.summary
            )
        );
        let _busy = engine.busy.lock().await;
        let _provider = engine.provider.lock().await;
        let status: StatusSnapshot =
            serde_json::from_str(&engine.handle(Command::StatusJson).await?)?;
        assert_eq!(status.mode, DaemonMode::Busy);
        assert_eq!(status.provider.kind, ProviderKind::Busy);
        assert!(status.provider.busy);
        assert_eq!(status.provider.summary, "Provider busy");
        Ok(())
    }
}
