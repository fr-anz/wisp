//! Settings and control. Only the window thread mutates the draft. Blocking
//! operations return continuations through a channel and wake the event loop.
use crate::{
    app_backend::{
        self as backend, EFFORT, LiveMode, PRESETS, Provider, SPEECH, STT, Settings, Toggle,
    },
    app_instance::Instance,
    app_system as system,
    avatar::{Avatar, MINT, Motion, Pose},
    renderer::{AvatarRenderer, wordmark},
};
use anyhow::{Result, ensure};
use egui::{
    Button, Color32, ComboBox, Context, Frame, Key, RichText, TextEdit, Ui, ViewportId, vec2,
};
use egui_wgpu::winit::Painter;
use egui_winit::accesskit_winit;
use std::{
    io::Write,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::signal::unix::{SignalKind, signal};
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    platform::wayland::WindowAttributesExtWayland,
    window::{UserAttentionType, Window, WindowId},
};
use wisp_protocol::{Command, ControlState, DaemonMode, ProviderKind, StatusSnapshot};

const TABS: [&str; 4] = [
    "Control",
    "Provider & Models",
    "Voice & Audio",
    "Shortcuts & System",
];
const BG: Color32 = Color32::from_rgb(8, 21, 15);
const CARD: Color32 = Color32::from_rgb(14, 31, 23);
const INPUT: Color32 = Color32::from_rgb(21, 44, 34);
const ACCENT: Color32 = Color32::from_rgb(108, 229, 181);
const TEXT: Color32 = Color32::from_rgb(238, 246, 242);
const MUTED: Color32 = Color32::from_rgb(158, 181, 170);
const ERROR: Color32 = Color32::from_rgb(255, 160, 154);

fn theme(ctx: &Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = vec2(10., 9.);
        s.spacing.button_padding = vec2(12., 7.);
        s.spacing.interact_size.y = 32.;
        let v = &mut s.visuals;
        v.panel_fill = BG;
        v.window_fill = CARD;
        v.extreme_bg_color = INPUT;
        v.selection.bg_fill = Color32::from_rgb(29, 83, 62);
        v.selection.stroke.color = ACCENT;
        v.hyperlink_color = ACCENT;
        for item in [
            &mut v.widgets.noninteractive,
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
            &mut v.widgets.open,
        ] {
            item.fg_stroke.color = TEXT;
            item.bg_fill = INPUT;
            item.weak_bg_fill = INPUT;
            item.bg_stroke.color = Color32::from_rgb(38, 65, 53);
            item.corner_radius = 7.into();
        }
        v.widgets.hovered.bg_stroke.color = ACCENT;
        v.widgets.active.bg_stroke.color = ACCENT;
    });
}

fn card(ui: &mut Ui, content: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(CARD)
        .corner_radius(12)
        .inner_margin(16)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui);
        });
}
fn primary(label: &str) -> Button<'_> {
    Button::new(RichText::new(label).strong().color(BG)).fill(ACCENT)
}
/// The bundled fonts have no dot character, so it is painted beside the label.
fn status(ui: &mut Ui, label: &str) {
    let rect = ui.colored_label(ACCENT, label).rect;
    ui.painter()
        .circle_filled(rect.left_center() - vec2(9., 0.), 3.5, ACCENT);
}
fn caption(ui: &mut Ui, label: &str) {
    ui.label(RichText::new(label).color(MUTED));
}
fn choice(ui: &mut Ui, title: &str, current: &mut usize, labels: &[&str]) {
    let id = ui.label(title).id;
    ComboBox::from_id_salt(title)
        .width(ui.available_width())
        .selected_text(labels[*current])
        .show_ui(ui, |ui| {
            for (i, label) in labels.iter().enumerate() {
                ui.selectable_value(current, i, *label);
            }
        })
        .response
        .labelled_by(id);
}

#[derive(Default)]
struct Draft {
    saved: Option<Provider>,
    chat_effort: String,
    preset: usize,
    url: String,
    key: String,
    keyring: bool,
    vision: bool,
    model: String,
    models: Vec<String>,
    search: String,
    effort: String,
    generation: u64,
    lookup: Option<Instant>,
    stored: bool,
}
impl Draft {
    fn api(&self) -> bool {
        self.preset != 0
    }
    fn switch(&mut self, preset: usize) {
        self.preset = preset;
        let (_, url, model) = PRESETS[preset];
        let saved = self.saved.as_ref().filter(|p| p.preset() == preset);
        self.url = saved.map_or(url, |p| &p.endpoint).into();
        self.model = saved.map_or(model, |p| &p.model).into();
        self.vision = saved.is_none_or(|p| p.vision);
        self.keyring = saved.map_or(!matches!(preset, 0 | 4), |p| p.keyring);
        self.effort = match preset {
            0 if !self.chat_effort.is_empty() => &self.chat_effort,
            1 if saved.is_none() => "low",
            _ => saved
                .and_then(|p| p.reasoning_effort.as_deref())
                .unwrap_or("default"),
        }
        .into();
        self.endpoint_changed();
    }
    fn endpoint_changed(&mut self) {
        self.key.clear();
        self.models.clear();
        self.search.clear();
        self.queue_lookup();
    }
    fn queue_lookup(&mut self) {
        self.generation += 1;
        self.stored = false;
        self.lookup = self
            .api()
            .then(|| Instant::now() + Duration::from_millis(400));
    }
    fn selected_model(&self) -> &str {
        self.models
            .iter()
            .find(|m| **m == self.model)
            .map_or("Custom", String::as_str)
    }
    fn provider(&self) -> Result<Option<Provider>> {
        if !self.api() {
            return Ok(None);
        }
        let endpoint = backend::endpoint(self.url.trim())?;
        let max_tokens = self
            .saved
            .as_ref()
            .filter(|p| p.endpoint == endpoint)
            .and_then(|p| p.max_tokens);
        Ok(Some(Provider {
            endpoint,
            max_tokens,
            model: self.model.trim().into(),
            keyring: self.keyring,
            vision: self.vision,
            reasoning_effort: (self.effort != "default").then(|| self.effort.clone()),
        }))
    }
}

#[derive(Default)]
struct Stream {
    seq: Option<u64>,
    mode: Option<DaemonMode>,
    detail: Option<ControlState>,
}
impl Stream {
    fn observe(&mut self, state: ControlState) -> bool {
        if self.seq == Some(state.seq) {
            return false;
        }
        self.seq = Some(state.seq);
        self.mode = Some(if !state.active {
            DaemonMode::Idle
        } else if state.phase == "listening" {
            DaemonMode::Listening
        } else {
            DaemonMode::Busy
        });
        if state.active || matches!(state.phase.as_str(), "done" | "error") {
            self.detail = Some(state);
        } else if self.detail.as_ref().is_some_and(|s| s.active) {
            self.detail = None;
        }
        true
    }
}

struct Preview {
    avatar: Avatar,
    renderer: AvatarRenderer,
    texture: Option<egui::TextureHandle>,
    last: Instant,
    hex: String,
    dirty: bool,
}
fn hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}
fn rgb(text: &str) -> Option<[u8; 3]> {
    let digits = text.strip_prefix('#').unwrap_or(text);
    if digits.len() != 6 || !digits.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(digits, 16).ok()?.to_be_bytes();
    Some([r, g, b])
}
impl Preview {
    fn new(renderer: AvatarRenderer) -> Self {
        Self {
            avatar: Avatar::default(),
            renderer,
            texture: None,
            last: Instant::now(),
            hex: hex(MINT),
            dirty: false,
        }
    }
    fn tint(&mut self, color: [u8; 3]) {
        self.avatar.color = color;
        self.hex = hex(color);
        self.dirty = true;
    }
    fn show(&mut self, ui: &mut Ui, pose: Pose, size: f32, smoke: bool) {
        let n = (size * ui.ctx().pixels_per_point()).round().clamp(1., 384.) as usize;
        let interval = Duration::from_millis(50);
        let elapsed = self.last.elapsed();
        if self.dirty
            || self
                .texture
                .as_ref()
                .is_none_or(|tex| tex.resolution()[0] != n)
            || (!smoke && elapsed >= interval)
        {
            self.avatar.step(
                Motion {
                    pose,
                    ..Default::default()
                },
                if smoke {
                    0.
                } else {
                    elapsed.as_secs_f32().min(0.1)
                },
            );
            let pixels = self.renderer.render(&self.avatar.uniforms(n as u32));
            let image = egui::ColorImage::from_rgba_premultiplied([n, n], pixels);
            if let Some(tex) = &mut self.texture {
                tex.set(image, Default::default());
            } else {
                self.texture = Some(ui.ctx().load_texture("Wisp", image, Default::default()));
            }
            self.last = Instant::now();
            self.dirty = false;
        }
        if let Some(tex) = &self.texture {
            ui.image((tex.id(), vec2(size, size)));
        }
        if !smoke {
            ui.ctx()
                .request_repaint_after(interval.saturating_sub(self.last.elapsed()));
        }
    }
}

enum Confirm {
    Live(LiveMode),
    Clear(String),
}
type Update = Box<dyn FnOnce(&mut WispApp) + Send>;
#[derive(Clone)]
struct Mailbox {
    tx: mpsc::Sender<Update>,
    proxy: EventLoopProxy<Event>,
}
impl Mailbox {
    fn post(&self, update: impl FnOnce(&mut WispApp) + Send + 'static) -> bool {
        self.tx.send(Box::new(update)).is_ok() && self.proxy.send_event(Event::Wake).is_ok()
    }
    fn watch(self) {
        let mut seq = None;
        let mut active = false;
        let mut last = Instant::now();
        loop {
            match backend::watch_control(seq) {
                Ok(state) => {
                    let changed = seq != Some(state.seq);
                    let refresh = seq.is_none()
                        || (active && !state.active)
                        || last.elapsed() >= Duration::from_secs(5);
                    seq = Some(state.seq);
                    active = state.active;
                    if refresh {
                        last = Instant::now();
                    }
                    if (changed || refresh)
                        && !self.post(move |app| {
                            if !app.mismatch {
                                app.stream.observe(state);
                            }
                            if refresh && !app.polling {
                                app.poll();
                            }
                        })
                    {
                        break;
                    }
                }
                Err(_) => {
                    if !self.post(|app| app.watch_failed()) {
                        break;
                    }
                    seq = None;
                    thread::sleep(Duration::from_secs(1));
                }
            }
        }
    }
}

struct WispApp {
    mailbox: Option<Mailbox>,
    smoke: bool,
    tab: usize,
    preview: Preview,
    wordmark: Option<egui::TextureHandle>,
    draft: Draft,
    root: PathBuf,
    snapshot: Option<StatusSnapshot>,
    mismatch: bool,
    restarting: bool,
    restart_error: Option<String>,
    /// A restart was tried, so a mismatch that stays means systemd does not own the daemon.
    restarted: bool,
    stream: Stream,
    polling: bool,
    pending: bool,
    busy: bool,
    notice: Option<(String, bool)>,
    confirm: Option<Confirm>,
    goal: String,
    stt: usize,
    speech: usize,
    microphones: Vec<String>,
    mic: usize,
    login: Option<bool>,
    keep_mascot: bool,
    animate_mascot: bool,
    mascot_speed: u32,
    show_heard: bool,
    copied: Option<Instant>,
    opening: Option<thread::JoinHandle<()>>,
    colors: Option<(mpsc::Sender<String>, thread::JoinHandle<()>)>,
}

fn notice_text(message: &str) -> (String, &str) {
    (message.chars().take(240).collect(), message)
}

impl WispApp {
    fn new(renderer: AvatarRenderer, mailbox: Option<Mailbox>) -> Result<Self> {
        let smoke = mailbox.is_none();
        let root = if smoke {
            PathBuf::new()
        } else {
            backend::config_dir()?
        };
        let mut draft = Draft::default();
        let mut settings = Settings::default();
        let mut preview = Preview::new(renderer);
        let mut notice = None;
        let mut login = None;
        let mut keep_mascot = true;
        let mut animate_mascot = true;
        let mut mascot_speed = 100;
        let mut preset = 0;
        if !smoke {
            match backend::read::<Provider>(&root.join("provider.toml")) {
                Ok(saved) => {
                    preset = saved.as_ref().map_or(0, Provider::preset);
                    draft.saved = saved;
                }
                Err(e) => {
                    preset = 5;
                    notice = Some((backend::error_notice(&e), true));
                }
            }
            match backend::read::<Settings>(&root.join("config.toml")) {
                Ok(s) => settings = s.unwrap_or_default(),
                Err(e) => notice = Some((backend::error_notice(&e), true)),
            }
            if let Ok(color) = backend::mascot_color(None)
                && let Some(c) = rgb(&color)
            {
                preview.tint(c);
            }
            match system::enabled(&system::autostart_dir()?.join("wisp.desktop")) {
                Ok(enabled) => login = Some(enabled),
                Err(e) => notice = Some((backend::error_notice(&e), true)),
            }
            match backend::read_toggle(&root, Toggle::KeepMascot) {
                Ok(keep) => keep_mascot = keep,
                Err(e) => notice = Some((backend::error_notice(&e), true)),
            }
            match backend::read_toggle(&root, Toggle::AnimateMascot) {
                Ok(animate) => animate_mascot = animate,
                Err(e) => notice = Some((backend::error_notice(&e), true)),
            }
            match backend::read_mascot_speed(&root) {
                Ok(speed) => mascot_speed = speed,
                Err(e) => notice = Some((backend::error_notice(&e), true)),
            }
        }
        draft.chat_effort = settings.reasoning_effort;
        draft.switch(preset);
        let microphones = backend::microphones_from_sources(&[], &settings.audio_source);
        let mut app = Self {
            mailbox,
            smoke,
            root,
            draft,
            preview,
            wordmark: None,
            notice,
            login,
            keep_mascot,
            animate_mascot,
            mascot_speed,
            show_heard: false,
            tab: 0,
            snapshot: None,
            mismatch: false,
            restarting: false,
            restart_error: None,
            restarted: false,
            stream: Stream::default(),
            polling: false,
            pending: false,
            busy: false,
            confirm: None,
            goal: String::new(),
            stt: backend::index(STT, &settings.stt) as usize,
            speech: backend::index(SPEECH, &settings.speech) as usize,
            mic: microphones.len() - 1,
            microphones,
            copied: None,
            opening: None,
            colors: None,
        };
        if !smoke {
            app.reload_show_heard();
        }
        Ok(app)
    }
    fn start(&mut self) {
        let Some(mail) = self.mailbox.clone() else {
            return;
        };
        let watcher = mail.clone();
        thread::spawn(move || watcher.watch());
        self.poll();
        let current = self.microphones[self.mic].clone();
        self.worker(
            move || backend::list_microphones(&current),
            |app, items| {
                app.mic = items
                    .iter()
                    .position(|s| s == &app.microphones[app.mic])
                    .unwrap_or(0);
                app.microphones = items;
            },
        );
        // Serialize color writes so an older fsync cannot undo a newer tint.
        // Closing the sender flushes the last drag even on immediate window close.
        let (tx, rx) = mpsc::channel::<String>();
        let feedback = mail.clone();
        self.colors = Some((
            tx,
            thread::spawn(move || {
                while let Ok(mut color) = rx.recv() {
                    while let Ok(next) = rx.recv_timeout(Duration::from_millis(120)) {
                        color = next;
                    }
                    if let Err(error) = backend::mascot_color(Some(&color)) {
                        feedback.post(move |app| app.error(error));
                    }
                }
            }),
        ));
        self.opening = Some(thread::spawn(move || {
            let result = system::open();
            mail.post(move |app| {
                if let Err(e) = result {
                    app.error(e);
                }
                app.poll();
            });
        }));
    }
    fn worker<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&mut Self, T) + Send + 'static,
    ) {
        if let Some(mail) = self.mailbox.clone() {
            thread::spawn(move || {
                let value = work();
                mail.post(move |app| done(app, value));
            });
        }
    }
    fn error(&mut self, e: anyhow::Error) {
        self.notice = Some((backend::error_notice(&e), true));
    }
    fn set_keep_mascot(&mut self, keep: bool) {
        match backend::write_toggle(&self.root, Toggle::KeepMascot, keep) {
            Ok(()) => self.keep_mascot = keep,
            Err(e) => self.error(e),
        }
    }
    fn set_animate_mascot(&mut self, animate: bool) {
        match backend::write_toggle(&self.root, Toggle::AnimateMascot, animate) {
            Ok(()) => self.animate_mascot = animate,
            Err(e) => self.error(e),
        }
    }
    fn set_mascot_speed(&mut self, speed: u32) {
        match backend::write_mascot_speed(&self.root, speed) {
            Ok(()) => self.mascot_speed = speed,
            Err(e) => self.error(e),
        }
    }
    fn reload_show_heard(&mut self) {
        match backend::read_toggle(&self.root, Toggle::ShowHeard) {
            Ok(show) => self.show_heard = show,
            Err(e) => {
                self.show_heard = false;
                self.error(e);
            }
        }
    }
    fn set_show_heard(&mut self, show: bool) {
        match backend::write_toggle(&self.root, Toggle::ShowHeard, show) {
            Ok(()) => self.show_heard = show,
            Err(e) => self.error(e),
        }
    }
    fn poll(&mut self) {
        if self.polling {
            self.pending = true;
            return;
        }
        self.polling = true;
        self.worker(backend::status, |app, result| {
            app.polling = false;
            if std::mem::take(&mut app.pending) {
                app.poll();
                return;
            }
            app.status_result(result);
        });
    }
    fn watch_failed(&mut self) {
        self.stream = Stream::default();
        if !self.polling {
            self.poll();
        }
    }
    fn status_result(&mut self, result: Result<StatusSnapshot>) {
        let was_signed = self.signed();
        self.mismatch = result
            .as_ref()
            .is_err_and(|e| e.downcast_ref::<wisp_protocol::BuildMismatch>().is_some());
        self.snapshot = result.ok().map(|mut snap| {
            if (snap.provider.busy || snap.provider.kind == ProviderKind::Busy)
                && let Some(old) = &self.snapshot
            {
                snap.provider = old.provider.clone();
            }
            snap
        });
        if self.snapshot.is_none() {
            self.stream = Stream::default();
        } else {
            self.restart_error = None;
            self.restarted = false;
        }
        if !was_signed && self.signed() && !self.draft.api() && !self.busy {
            self.refresh(false);
        }
    }
    fn restart(&mut self) {
        if self.restarting {
            return;
        }
        self.restarting = true;
        self.restart_error = None;
        self.worker(
            || system::daemon(true),
            |app, result| {
                app.restarting = false;
                app.restarted = true;
                if let Err(e) = result {
                    app.restart_error = Some(backend::error_notice(&e));
                }
                app.poll();
            },
        );
    }
    fn signed(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|s| backend::chat_signed_in(&s.provider))
    }
    fn action(&mut self, work: impl FnOnce() -> Result<String> + Send + 'static) {
        self.worker(work, |app, result| {
            match result {
                Ok(text) => app.notice = Some((text, false)),
                Err(e) => app.error(e),
            }
            app.poll();
        });
    }
    fn settings_job<T: Send + 'static>(
        &mut self,
        label: &str,
        work: impl FnOnce() -> Result<T> + Send + 'static,
        done: impl FnOnce(&mut Self, T) -> String + Send + 'static,
    ) {
        self.busy = true;
        self.notice = Some((label.into(), false));
        self.worker(work, move |app, result| {
            app.busy = false;
            match result {
                Ok(value) => app.notice = Some((done(app, value), false)),
                Err(e) => app.error(e),
            }
            app.poll();
        });
    }
    fn refresh(&mut self, test: bool) {
        let chat = !self.draft.api();
        if chat && !self.signed() {
            self.notice = Some(("Sign in with ChatGPT first".into(), true));
            return;
        }
        let url = self.draft.url.trim().to_owned();
        let keyring = self.draft.keyring;
        let key = self.draft.key.trim().to_owned();
        self.settings_job(
            if test {
                "Checking connection…"
            } else {
                "Fetching models…"
            },
            move || {
                let start = Instant::now();
                let models = if chat {
                    backend::models(&backend::send(Command::Model { slug: None })?, true)
                } else {
                    backend::catalog(&url, keyring, key)?
                };
                Ok((models, start.elapsed().as_millis()))
            },
            move |app, (models, ms)| {
                let d = &mut app.draft;
                if d.model.is_empty()
                    && let Some(first) = models.first()
                {
                    d.model.clone_from(first);
                }
                d.models = models;
                d.search.clear();
                let message = if test { "Connected" } else { "Models loaded" };
                format!("{message} · {} models · {ms} ms", d.models.len())
            },
        );
    }
    fn save(&mut self) {
        let settings = Settings {
            reasoning_effort: self.draft.effort.clone(),
            stt: STT[self.stt].into(),
            speech: SPEECH[self.speech].into(),
            audio_source: self.microphones[self.mic].clone(),
        };
        if self.tab == 2 {
            self.settings_job(
                "Applying voice settings…",
                move || backend::apply_voice(&settings),
                |_, ()| "Saved and applied".into(),
            );
            return;
        }
        let provider = match self.draft.provider() {
            Ok(p) => p,
            Err(e) => return self.error(e),
        };
        let key = self.draft.key.trim().to_owned();
        let model = self.draft.model.trim().to_owned();
        let path = self.root.join("provider.toml");
        self.settings_job(
            "Applying settings…",
            move || {
                backend::apply(&path, provider.as_ref(), &key, &model, &settings)?;
                Ok((provider, settings.reasoning_effort))
            },
            |app, (provider, effort)| {
                if provider.is_none() {
                    app.draft.chat_effort = effort;
                }
                app.draft.saved = provider;
                app.draft.key.clear();
                app.draft.queue_lookup();
                "Saved and applied".into()
            },
        );
    }
    fn lookup(&mut self, ctx: &Context) {
        if self.smoke || self.tab != 1 {
            return;
        }
        let Some(deadline) = self.draft.lookup else {
            return;
        };
        if deadline > Instant::now() {
            ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
            return;
        }
        self.draft.lookup = None;
        let generation = self.draft.generation;
        if let Ok(url) = backend::endpoint(self.draft.url.trim()) {
            self.worker(
                move || crate::keyring::has_secret(&url),
                move |app, stored| {
                    if generation == app.draft.generation {
                        app.draft.stored = stored;
                    }
                },
            );
        }
    }
    fn wordmark(&mut self, ui: &mut Ui) {
        const WIDTH: f32 = 76.;
        let width = (WIDTH * ui.ctx().pixels_per_point()).round().max(1.) as usize;
        if self
            .wordmark
            .as_ref()
            .is_none_or(|t| t.resolution()[0] != width)
        {
            let (pixels, size) = wordmark(width);
            let image = egui::ColorImage::from_rgba_premultiplied(size, &pixels);
            self.wordmark = Some(ui.ctx().load_texture("wordmark", image, Default::default()));
        }
        if let Some(texture) = &self.wordmark {
            let size = texture.resolution_vec2() * (WIDTH / width as f32);
            ui.add(egui::Image::new((texture.id(), size)).alt_text("Wisp"));
        }
    }
    fn badge(&self) -> (&'static str, Pose) {
        if self.mismatch {
            return ("Update required", Pose::Idle);
        }
        let mode = self
            .stream
            .mode
            .filter(DaemonMode::is_active)
            .or_else(|| self.snapshot.as_ref().map(|s| s.mode))
            .or(self.stream.mode);
        match mode {
            Some(DaemonMode::Listening) => ("Listening", Pose::Listening),
            Some(DaemonMode::Busy) => ("Working", Pose::Thinking),
            Some(_) => ("Running", Pose::Idle),
            None => ("Offline", Pose::Idle),
        }
    }
    fn ui(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        if self.confirm.is_none() {
            ctx.input_mut(|input| {
                for (i, key) in [Key::Num1, Key::Num2, Key::Num3, Key::Num4]
                    .into_iter()
                    .enumerate()
                {
                    if input.consume_key(egui::Modifiers::CTRL, key) {
                        self.tab = i;
                    }
                }
                // egui's shortcut matcher permits extra Shift modifiers.
                if input.consume_key(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, Key::Tab) {
                    self.tab = (self.tab + 3) % 4;
                } else if input.consume_key(egui::Modifiers::CTRL, Key::Tab) {
                    self.tab = (self.tab + 1) % 4;
                }
            });
        }
        self.lookup(&ctx);
        let compact = ui.available_width() < 700.;
        let (badge, pose) = self.badge();
        let nav = if compact {
            egui::Panel::top("compact")
        } else {
            egui::Panel::left("rail").exact_size(202.)
        };
        nav.resizable(false)
            .frame(Frame::new().fill(BG).inner_margin(14))
            .show(ui, |ui| {
                if compact {
                    ui.horizontal(|ui| {
                        self.preview.show(ui, pose, 40., self.smoke);
                        ui.add_space(8.);
                        status(ui, badge);
                        ComboBox::from_id_salt("page")
                            .selected_text(TABS[self.tab])
                            .show_ui(ui, |ui| {
                                for (i, title) in TABS.iter().enumerate() {
                                    ui.selectable_value(&mut self.tab, i, *title);
                                }
                            });
                    });
                } else {
                    ui.vertical_centered(|ui| {
                        self.preview.show(ui, pose, 92., self.smoke);
                        self.wordmark(ui);
                        status(ui, badge);
                    });
                    ui.add_space(18.);
                    for (i, title) in TABS.iter().enumerate() {
                        if ui
                            .add_sized(
                                [ui.available_width(), 38.],
                                Button::new(*title).selected(self.tab == i),
                            )
                            .on_hover_text(format!("Ctrl+{}", i + 1))
                            .clicked()
                        {
                            self.tab = i;
                        }
                    }
                }
            });
        egui::Panel::bottom("actions")
            .resizable(false)
            .frame(Frame::new().fill(BG).inner_margin(14))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if matches!(self.tab, 1 | 2) {
                        ui.add_enabled_ui(!self.busy, |ui| {
                            if self.tab == 1 && ui.button("Test Connection").clicked() {
                                self.refresh(true);
                            }
                            if ui.add(primary("Save & Apply")).clicked() {
                                self.save();
                            }
                        });
                    }
                    if ui
                        .add(Button::new(RichText::new("Stop").color(ERROR)))
                        .clicked()
                    {
                        self.action(|| backend::send(Command::Stop));
                    }
                    if let Some((message, error)) = &self.notice {
                        let (visible, hover) = notice_text(message);
                        ui.add(
                            egui::Label::new(RichText::new(visible).color(if *error {
                                ERROR
                            } else {
                                MUTED
                            }))
                            .truncate(),
                        )
                        .on_hover_text(hover);
                    }
                });
            });
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG).inner_margin(16))
            .show(ui, |ui| {
                if self.mismatch {
                    ui.strong("Wisp was updated. Restart it to continue.");
                    ui.label("A running task will stop. ChatGPT may ask you to sign in again.");
                    if self.restarted {
                        ui.label("Still the old version? If you started the daemon in a terminal, stop it there, then choose Restart.");
                    }
                    if ui.add_enabled(!self.restarting, primary("Restart")).clicked() {
                        self.restart();
                    }
                }
                if let Some(error) = &self.restart_error {
                    ui.colored_label(ERROR, error);
                }
                ui.heading(RichText::new(TABS[self.tab]).size(23.));
                ui.add_space(4.);
                egui::ScrollArea::vertical()
                    .id_salt(self.tab)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.push_id(self.tab, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add_enabled_ui(!self.busy || !matches!(self.tab, 1 | 2), |ui| {
                                match self.tab {
                                    0 => self.control(ui),
                                    1 => self.provider(ui),
                                    2 => self.voice(ui),
                                    _ => self.shortcuts(ui),
                                }
                            });
                        });
                    });
            });
        self.dialog(&ctx);
    }
    fn control(&mut self, ui: &mut Ui) {
        card(ui, |ui| {
            let values = self
                .snapshot
                .as_ref()
                .map(summary)
                .unwrap_or_else(|| std::array::from_fn(|_| "—".into()));
            let labels = [
                "Provider",
                "Model",
                "Effort",
                "Speech-to-text",
                "Microphone",
            ];
            let count = if ui.available_width() < 460. { 2 } else { 3 };
            for start in (0..labels.len()).step_by(count) {
                ui.columns(count, |cols| {
                    for (i, col) in cols.iter_mut().enumerate() {
                        if let Some(label) = labels.get(start + i) {
                            caption(col, label);
                            let value = &values[start + i];
                            col.add(egui::Label::new(value).truncate())
                                .on_hover_text(value);
                        }
                    }
                });
            }
        });
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.add(primary("Start Live")).clicked() {
                    match LiveMode::read(&self.root.join("live.toml")) {
                        Ok(mode) => self.confirm = Some(Confirm::Live(mode)),
                        Err(e) => self.error(e),
                    }
                }
                if ui.button("Push-to-Talk").clicked() {
                    self.action(|| backend::send(Command::Ptt));
                }
            });
            if let Some(state) = &self.stream.detail {
                let mut line = state.phase.clone();
                if state.step > 0 {
                    line.push_str(&format!(" · Step {}", state.step));
                }
                if !state.action.is_empty() {
                    line.push_str(&format!(" · {}", state.action));
                }
                ui.colored_label(
                    if state.phase == "error" {
                        ERROR
                    } else {
                        ACCENT
                    },
                    line,
                );
                for (label, text) in [("Heard", &state.heard), ("Reply", &state.reply)] {
                    if !text.is_empty() {
                        ui.label(format!("{label} · {text}"));
                    }
                }
            }
            ui.separator();
            let label = ui.strong("Run command");
            ui.horizontal(|ui| {
                let edit = ui
                    .add(
                        TextEdit::singleline(&mut self.goal)
                            .hint_text("Ask Wisp to do something on your desktop…")
                            .desired_width((ui.available_width() - 76.).max(80.)),
                    )
                    .labelled_by(label.id);
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                let ready = !self.goal.trim().is_empty();
                if (ui.add_enabled(ready, primary("Run")).clicked() || enter) && ready {
                    let goal = std::mem::take(&mut self.goal);
                    self.action(move || backend::send(Command::Drive { goal }));
                }
            });
            caption(
                ui,
                "Commands share desktop images with the provider and run immediately.",
            );
        });
        ui.strong("System");
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if !self.mismatch {
                    let restart = self.snapshot.is_some();
                    if ui
                        .button(if restart { "Restart" } else { "Start Daemon" })
                        .clicked()
                    {
                        self.action(move || system::daemon(restart));
                    }
                }
                if ui.button("Launch / Reload HUD").clicked() {
                    self.action(|| system::hud(true));
                }
            });
            ui.separator();
            let label = ui.label("Mascot color");
            ui.horizontal_wrapped(|ui| {
                let mut color = self.preview.avatar.color;
                ui.color_edit_button_srgb(&mut color).labelled_by(label.id);
                let edit = ui
                    .add(
                        TextEdit::singleline(&mut self.preview.hex)
                            .char_limit(7)
                            .desired_width(80.),
                    )
                    .labelled_by(label.id);
                if edit.changed()
                    && let Some(value) = rgb(&self.preview.hex)
                {
                    color = value;
                }
                if edit.lost_focus() && rgb(&self.preview.hex).is_none() {
                    self.preview.hex = hex(color);
                }
                for (name, value) in [
                    ("Mint", MINT),
                    ("Sky", [113, 192, 255]),
                    ("Lilac", [193, 158, 255]),
                    ("Peach", [255, 169, 130]),
                ] {
                    let [r, g, b] = value;
                    if ui
                        .add(
                            Button::new(RichText::new(name).color(BG))
                                .fill(Color32::from_rgb(r, g, b)),
                        )
                        .clicked()
                    {
                        color = value;
                    }
                }
                if ui.button("Reset").clicked() {
                    color = MINT;
                }
                if color != self.preview.avatar.color {
                    self.preview.tint(color);
                    ui.ctx().request_repaint();
                    if let Some((tx, _)) = &self.colors {
                        let _ = tx.send(self.preview.hex.clone());
                    }
                }
            });
            let mut keep = self.keep_mascot;
            if ui
                .checkbox(&mut keep, "Keep mascot when the app closes")
                .changed()
            {
                self.set_keep_mascot(keep);
            }
            let mut animate = self.animate_mascot;
            if ui
                .checkbox(&mut animate, "Animate mascot movement")
                .changed()
            {
                self.set_animate_mascot(animate);
            }
            ui.add_enabled_ui(self.animate_mascot, |ui| {
                ui.horizontal(|ui| {
                    let label = ui.label("Movement speed");
                    let mut speed = self.mascot_speed;
                    if ui
                        .add(
                            egui::Slider::new(&mut speed, wisp_protocol::MASCOT_SPEEDS)
                                .step_by(25.)
                                .suffix("%"),
                        )
                        .labelled_by(label.id)
                        .changed()
                        && speed != self.mascot_speed
                    {
                        self.set_mascot_speed(speed);
                    }
                });
            });
        });
    }
    fn provider(&mut self, ui: &mut Ui) {
        card(ui, |ui| {
            let mut preset = self.draft.preset;
            choice(ui, "Provider", &mut preset, &PRESETS.map(|p| p.0));
            if preset != self.draft.preset {
                self.draft.switch(preset);
                self.notice = None;
                if preset == 0 && self.signed() {
                    self.refresh(false);
                }
            }
            if self.draft.api() {
                let d = &mut self.draft;
                let url = ui.label("Endpoint URL");
                if ui
                    .add_enabled(
                        d.preset >= 4,
                        TextEdit::singleline(&mut d.url).desired_width(f32::INFINITY),
                    )
                    .labelled_by(url.id)
                    .changed()
                {
                    d.keyring = d.url.starts_with("https://");
                    d.endpoint_changed();
                }
                ui.horizontal_wrapped(|ui| {
                    if ui.checkbox(&mut d.keyring, "Use system keyring").changed() && !d.keyring {
                        d.key.clear();
                        d.generation += 1;
                        d.lookup = Some(Instant::now());
                    }
                    if d.stored
                        && ui.button("Clear saved key").clicked()
                        && let Ok(url) = backend::endpoint(d.url.trim())
                    {
                        self.confirm = Some(Confirm::Clear(url));
                    }
                });
                let label = ui.label("API key");
                ui.add_enabled(
                    d.keyring,
                    TextEdit::singleline(&mut d.key)
                        .id_salt(("secret", d.generation))
                        .password(true)
                        .desired_width(f32::INFINITY)
                        .char_limit(4096)
                        .hint_text(if d.stored {
                            "Saved in system keyring — leave blank to keep"
                        } else {
                            "No saved key"
                        }),
                )
                .labelled_by(label.id);
                ui.checkbox(&mut d.vision, "Allow desktop images");
                caption(ui, "Required for desktop control.");
            } else {
                let signed = self.signed();
                ui.horizontal_wrapped(|ui| {
                    ui.label(self.snapshot.as_ref().map_or(
                        if self.mismatch {
                            "Update required"
                        } else {
                            "Daemon offline"
                        },
                        |snap| chat_account_text(&snap.provider),
                    ));
                    if ui
                        .button(if signed {
                            "Sign out"
                        } else if self.snapshot.as_ref().is_some_and(|snap| {
                            snap.provider.kind == ProviderKind::ChatGpt
                                && snap.provider.signed_in
                                && snap.provider.plan_use_disabled
                        }) {
                            "Give plan consent"
                        } else {
                            "Sign in with ChatGPT"
                        })
                        .clicked()
                    {
                        let path = self.root.join("provider.toml");
                        self.settings_job(
                            if signed {
                                "Signing out…"
                            } else {
                                "Complete sign-in in your browser…"
                            },
                            move || {
                                if signed {
                                    backend::send(Command::Logout)
                                } else {
                                    backend::sign_in(&path, backend::send)
                                }
                            },
                            |app, message| {
                                app.draft.saved = None;
                                app.draft.switch(0);
                                message
                            },
                        );
                    }
                });
                caption(
                    ui,
                    "Use your subscription. Signing in switches the active provider to ChatGPT.",
                );
            }
        });
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Model");
                if ui.button("Refresh").clicked() {
                    self.refresh(false);
                }
            });
            let d = &mut self.draft;
            if !d.models.is_empty() {
                ComboBox::from_id_salt("models")
                    .width(ui.available_width())
                    .selected_text(d.selected_model())
                    .show_ui(ui, |ui| {
                        ui.add(TextEdit::singleline(&mut d.search).hint_text("Search models"));
                        let query = d.search.to_lowercase();
                        for slug in &d.models {
                            if slug.to_lowercase().contains(&query)
                                && ui.selectable_label(d.model == *slug, slug).clicked()
                            {
                                d.model.clone_from(slug);
                                ui.close();
                            }
                        }
                    });
            }
            let label = ui.label("Model ID");
            ui.add(TextEdit::singleline(&mut d.model).desired_width(f32::INFINITY))
                .labelled_by(label.id);
            let mut labels = vec!["Default", "Low", "Medium", "High", "Max", "XHigh"];
            let mut selected = EFFORT
                .iter()
                .position(|v| *v == d.effort)
                .unwrap_or_else(|| {
                    labels.push(&d.effort);
                    EFFORT.len()
                });
            choice(ui, "Thinking effort", &mut selected, &labels);
            if let Some(value) = EFFORT.get(selected) {
                d.effort = (*value).into();
            }
        });
    }
    fn voice(&mut self, ui: &mut Ui) {
        card(ui, |ui| {
            choice(
                ui,
                "Speech-to-text",
                &mut self.stt,
                &["Auto", "Parakeet", "Whisper"],
            );
            if let Some(s) = &self.snapshot {
                let availability = |ok| if ok { "installed" } else { "unavailable" };
                caption(
                    ui,
                    &format!(
                        "Parakeet {} · Whisper {}",
                        availability(s.stt.parakeet_available),
                        availability(s.stt.whisper_available)
                    ),
                );
            } else {
                caption(ui, "Start the daemon to check installed engines");
            }
            ui.separator();
            let names = self
                .microphones
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            choice(ui, "Microphone", &mut self.mic, &names);
            ui.separator();
            choice(
                ui,
                "Spoken replies",
                &mut self.speech,
                &["Off", "Contextual", "Always"],
            );
            ui.separator();
            let mut show = self.show_heard;
            if ui.checkbox(&mut show, "Show what Wisp heard").changed() {
                self.set_show_heard(show);
            }
            caption(
                ui,
                "Show local voice commands in a separate bubble. Takes effect immediately; not used for typed goals or Gemini Live.",
            );
        });
    }
    fn shortcuts(&mut self, ui: &mut Ui) {
        let (title, snippet, description) = if !self.smoke
            && std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.contains("GNOME"))
        {
            (
                "GNOME setup",
                "wisp gnome install",
                "Run once in a terminal to install the Wisp Shell extension, enable accessibility and bind F8 to Stop if available. Log out and back in once.",
            )
        } else {
            (
                "Niri shortcuts",
                BINDS,
                "Paste into the binds block in ~/.config/niri/config.kdl.",
            )
        };
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong(title);
                let copied = self.copied.is_some_and(|t| t > Instant::now());
                if ui.button(if copied { "Copied" } else { "Copy" }).clicked() {
                    ui.ctx().copy_text(snippet.into());
                    self.copied = Some(Instant::now() + Duration::from_secs(2));
                }
            });
            caption(ui, description);
            ui.monospace(snippet);
        });
        card(ui, |ui| {
            let mut enabled = self.login.unwrap_or(false);
            if ui
                .add_enabled(
                    self.login.is_some(),
                    egui::Checkbox::new(&mut enabled, "Start Wisp on login"),
                )
                .changed()
            {
                let previous = self.login.take();
                self.worker(
                    move || {
                        system::autostart(&system::autostart_dir()?.join("wisp.desktop"), enabled)
                    },
                    move |app, result| match result {
                        Ok(()) => {
                            app.login = Some(enabled);
                            app.notice = Some(("Startup settings saved".into(), false));
                        }
                        Err(e) => {
                            app.login = previous;
                            app.error(e);
                        }
                    },
                );
            }
            caption(ui, "Run the daemon in the background.");
        });
        ui.strong("Diagnostics");
        card(ui, |ui| {
            if let Some(s) = &self.snapshot {
                ui.label(format!("Desktop · {}", s.capabilities.desktop));
                for item in &s.capabilities.items {
                    ui.separator();
                    ui.label(format!("{} · {:?}", item.name, item.state));
                    caption(ui, &item.detail);
                }
            } else {
                caption(ui, "Start the daemon to check desktop capabilities.");
            }
        });
    }
    fn dialog(&mut self, ctx: &Context) {
        let Some(confirm) = self.confirm.take() else {
            return;
        };
        let (title, body, accept) = match &confirm {
            Confirm::Live(LiveMode::Local) => (
                "Start local Live?",
                "Wisp transcribes microphone audio on this device. Desktop tasks can send text and screenshots to your configured vision provider.\n\nSay “stop” while listening or press Stop to end.".into(),
                "Start Live",
            ),
            Confirm::Live(LiveMode::Duplex(origin)) => (
                "Start Gemini Live?",
                format!("Duplex mode streams microphone audio and desktop images to {origin}.\n\nPress Stop to end sharing. Saying “stop” won’t reliably end the stream."),
                "Start Live",
            ),
            Confirm::Clear(_) => (
                "Clear saved API key?",
                "This removes the saved key and reloads the provider, cancelling active work.".into(),
                "Clear key",
            ),
        };
        let response = egui::Modal::new(egui::Id::unique("confirmation")).show(ctx, |ui| {
            ui.set_width(360.);
            ui.heading(title);
            ui.label(body);
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    ui.close();
                }
                if ui.button(RichText::new("Stop").color(ERROR)).clicked() {
                    self.action(|| backend::send(Command::Stop));
                    ui.close();
                }
                ui.add(primary(accept)).clicked()
            })
            .inner
        });
        if response.inner {
            match confirm {
                Confirm::Live(mode) => self.action(move || mode.start()),
                Confirm::Clear(url) => self.settings_job(
                    "Clearing key…",
                    move || backend::clear(&url),
                    |app, ()| {
                        app.draft.key.clear();
                        app.draft.queue_lookup();
                        "Saved key cleared".into()
                    },
                ),
            }
        } else if !response.should_close() {
            self.confirm = Some(confirm);
        }
    }
}

fn chat_account_text(provider: &wisp_protocol::ProviderStatus) -> &'static str {
    if provider.kind != ProviderKind::ChatGpt || !provider.signed_in {
        "Signed out"
    } else if provider.plan_use_disabled {
        "Signed in · consent required"
    } else {
        "Signed in"
    }
}

fn summary(snap: &StatusSnapshot) -> [String; 5] {
    let p = &snap.provider;
    let provider = match p.kind {
        ProviderKind::ChatCompletions => p
            .endpoint
            .as_deref()
            .and_then(|url| {
                backend::PRESETS
                    .iter()
                    .find(|preset| !url.is_empty() && preset.1 == url)
            })
            .map_or(p.label.as_str(), |preset| preset.0),
        ProviderKind::Disabled => "Unavailable",
        _ => &p.label,
    };
    let model = match p.kind {
        ProviderKind::ChatGpt if !p.signed_in || p.plan_use_disabled => chat_account_text(p),
        ProviderKind::Disabled => "—",
        _ => p.model.as_deref().unwrap_or("—"),
    };
    let stt = match snap.stt.active.as_deref() {
        None => "Unavailable",
        Some("parakeet") => "Parakeet",
        Some("whisper") => "Whisper",
        Some(other) => other,
    };
    let mut mic = snap.microphone.current.clone();
    if snap.microphone.env_override {
        mic.push_str(" (WISP_AUDIO_SOURCE)");
    }
    [
        provider.into(),
        model.into(),
        p.effort.clone(),
        stt.into(),
        mic,
    ]
}
const BINDS: &str = r#"Mod+Space repeat=false { spawn "wisp" "ptt"; }
Mod+Shift+Space repeat=false { spawn "wisp" "talk"; }
Mod+Alt+Space repeat=false { spawn "wisp" "live"; }
F8 repeat=false { spawn "wisp" "stop"; }"#;

enum Event {
    Wake,
    Access(accesskit_winit::Event),
    /// Another launch. Answer once the window is up.
    Reopen(UnixStream),
    Quit,
    Closed(Result<()>),
}
impl From<accesskit_winit::Event> for Event {
    fn from(value: accesskit_winit::Event) -> Self {
        Self::Access(value)
    }
}

struct Desktop {
    window: Arc<Window>,
    ctx: Context,
    input: egui_winit::State,
    painter: Painter,
    app: WispApp,
    rx: mpsc::Receiver<Update>,
    repaint: Option<Instant>,
}
impl Desktop {
    fn open(events: &ActiveEventLoop, proxy: EventLoopProxy<Event>) -> Result<Self> {
        let attrs = Window::default_attributes()
            .with_title("Wisp")
            .with_name("dev.wisp.App", "dev.wisp.App")
            .with_inner_size(LogicalSize::new(940., 760.))
            .with_min_inner_size(LogicalSize::new(460., 420.))
            .with_visible(false);
        let window = Arc::new(events.create_window(attrs)?);
        window.set_ime_allowed(true);
        let ctx = Context::default();
        theme(&ctx);
        let mut input = egui_winit::State::new(
            ctx.clone(),
            ViewportId::ROOT,
            events,
            Some(window.scale_factor() as f32),
            window.theme(),
            None,
        );
        input.init_accesskit(events, &window, proxy.clone());
        let mut config = egui_wgpu::WgpuConfiguration::default();
        if let egui_wgpu::WgpuSetup::CreateNew(setup) = &mut config.wgpu_setup {
            setup.instance_descriptor.backends = wgpu::Backends::VULKAN;
        }
        // Painter owns egui_wgpu::Renderer and handles surface loss, uploads and presentation.
        let (painter, renderer) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let mut painter =
                    Painter::new(ctx.clone(), config, false, Default::default()).await;
                painter
                    .set_window(ViewportId::ROOT, Some(window.clone()))
                    .await?;
                Ok::<_, anyhow::Error>((painter, AvatarRenderer::new().await))
            })?;
        if let Some(max) = painter.max_texture_side() {
            input.set_max_texture_side(max);
        }
        let (tx, rx) = mpsc::channel();
        let mut app = WispApp::new(renderer, Some(Mailbox { tx, proxy }))?;
        app.start();
        window.set_visible(true);
        window.request_redraw();
        Ok(Self {
            window,
            ctx,
            input,
            painter,
            app,
            rx,
            repaint: None,
        })
    }
    fn draw(&mut self, events: &ActiveEventLoop) {
        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 {
            self.repaint = None;
            return;
        }
        let mut raw = self.input.take_egui_input(&self.window);
        egui_winit::update_viewport_info(
            raw.viewports.entry(ViewportId::ROOT).or_default(),
            &self.ctx,
            &self.window,
            false,
        );
        let mut output = self.ctx.run_ui(raw, |ui| self.app.ui(ui));
        self.input.handle_platform_output_with_event_loop(
            &self.window,
            events,
            output.platform_output,
        );
        let scale = output.pixels_per_point;
        let primitives = self.ctx.tessellate(output.shapes, scale);
        self.painter.paint_and_update_textures(
            ViewportId::ROOT,
            scale,
            [0., 0., 0., 1.],
            &primitives,
            &mut output.textures_delta,
            vec![],
            &self.window,
        );
        self.repaint =
            Instant::now().checked_add(output.viewport_output[&ViewportId::ROOT].repaint_delay);
    }
}

/// The window is gone; wait for work before exiting, unless the app is reopened first.
struct Closing {
    reopened: Arc<AtomicBool>,
    job: thread::JoinHandle<()>,
}

struct Handler {
    proxy: EventLoopProxy<Event>,
    desktop: Option<Desktop>,
    closing: Option<Closing>,
    error: Option<anyhow::Error>,
}
impl Handler {
    fn show(&mut self, events: &ActiveEventLoop) {
        if let Some(d) = &self.desktop {
            // Wayland lets the desktop decide whether a window may take focus.
            d.window
                .request_user_attention(Some(UserAttentionType::Informational));
            return;
        }
        // Finish any mascot shutdown first, so opening can start a new one.
        if let Some(closing) = self.closing.take() {
            closing.reopened.store(true, Ordering::Relaxed);
            let _ = closing.job.join();
        }
        match Desktop::open(events, self.proxy.clone()) {
            Ok(desktop) => self.desktop = Some(desktop),
            Err(e) => {
                self.error = Some(e);
                events.exit();
            }
        }
    }
    fn close(&mut self) {
        let Some(mut desktop) = self.desktop.take() else {
            return;
        };
        let opening = desktop.app.opening.take();
        let colors = desktop.app.colors.take();
        let keep_mascot = desktop.app.keep_mascot;
        drop(desktop);
        let reopened = Arc::new(AtomicBool::new(false));
        let (flag, proxy) = (reopened.clone(), self.proxy.clone());
        let job = thread::spawn(move || {
            if let Some((tx, job)) = colors {
                drop(tx);
                let _ = job.join();
            }
            if let Some(job) = opening {
                let _ = job.join();
            }
            let result = system::finish(keep_mascot, || flag.load(Ordering::Relaxed));
            if !flag.load(Ordering::Relaxed) {
                let _ = proxy.send_event(Event::Closed(result));
            }
        });
        self.closing = Some(Closing { reopened, job });
    }
}
impl ApplicationHandler<Event> for Handler {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.desktop.is_none() && self.closing.is_none() {
            self.show(events);
        }
    }
    fn user_event(&mut self, events: &ActiveEventLoop, event: Event) {
        let event = match event {
            Event::Reopen(mut caller) => {
                self.show(events);
                if self.desktop.is_some() {
                    let _ = caller.write_all(&[1]);
                }
                return;
            }
            Event::Quit => return self.close(),
            Event::Closed(result) => {
                if self.desktop.is_none() {
                    self.error = result.err();
                    events.exit();
                }
                return;
            }
            event => event,
        };
        let Some(d) = &mut self.desktop else {
            return;
        };
        match event {
            Event::Wake => {
                while let Ok(update) = d.rx.try_recv() {
                    update(&mut d.app);
                }
            }
            Event::Access(event) => match event.window_event {
                accesskit_winit::WindowEvent::InitialTreeRequested => d.ctx.enable_accesskit(),
                accesskit_winit::WindowEvent::AccessibilityDeactivated => d.ctx.disable_accesskit(),
                accesskit_winit::WindowEvent::ActionRequested(request) => {
                    d.input.on_accesskit_action_request(request)
                }
            },
            Event::Reopen(_) | Event::Quit | Event::Closed(_) => unreachable!(),
        }
        d.window.request_redraw();
    }
    fn window_event(&mut self, events: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(d) = self.desktop.as_mut().filter(|d| d.window.id() == id) else {
            return;
        };
        // Forward all events, including IME composition and fractional scale changes.
        let response = d.input.on_window_event(&d.window, &event);
        match event {
            WindowEvent::CloseRequested => self.close(),
            WindowEvent::RedrawRequested => d.draw(events),
            WindowEvent::Focused(true) => {
                d.app.reload_show_heard();
                d.window.request_redraw();
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                let size = d.window.inner_size();
                if let (Ok(w), Ok(h)) = (size.width.try_into(), size.height.try_into()) {
                    d.painter.on_window_resized(ViewportId::ROOT, w, h);
                }
                d.window.request_redraw();
            }
            _ if response.repaint => d.window.request_redraw(),
            _ => {}
        }
    }
    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        events.set_control_flow(ControlFlow::Wait);
        if let Some(d) = &mut self.desktop
            && let Some(when) = d.repaint
        {
            if when <= Instant::now() {
                d.repaint = None;
                d.window.request_redraw();
            } else {
                events.set_control_flow(ControlFlow::WaitUntil(when));
            }
        }
    }
}

pub fn run_app(smoke_test: bool) -> Result<()> {
    if smoke_test {
        return run_smoke_test();
    }
    let Some(instance) = Instance::acquire(&system::runtime_dir()?)? else {
        return Ok(());
    };
    let events = EventLoop::<Event>::with_user_event().build()?;
    let proxy = events.create_proxy();
    watch_signals(proxy.clone())?;
    let reopen = proxy.clone();
    let _instance = instance.listen(move |caller| {
        let _ = reopen.send_event(Event::Reopen(caller));
    })?;
    let mut handler = Handler {
        proxy,
        desktop: None,
        closing: None,
        error: None,
    };
    let result = events.run_app(&mut handler);
    match handler.error {
        Some(e) => Err(e),
        None => Ok(result?),
    }
}

/// The first Ctrl+C or SIGTERM closes the window. A second one quits without waiting.
fn watch_signals(proxy: EventLoopProxy<Event>) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (mut interrupt, mut terminate) = {
        let _guard = runtime.enter();
        (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
        )
    };
    thread::spawn(move || {
        runtime.block_on(async {
            let mut next = async || {
                tokio::select! {
                    _ = interrupt.recv() => 130,
                    _ = terminate.recv() => 143,
                }
            };
            next().await;
            let _ = proxy.send_event(Event::Quit);
            std::process::exit(next().await)
        })
    });
    Ok(())
}

fn smoke_frame(
    ctx: &Context,
    app: &mut WispApp,
    events: Vec<egui::Event>,
) -> Result<egui::accesskit::TreeUpdate> {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            vec2(940., 850.),
        )),
        events,
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| app.ui(ui));
    // The headless harness has no surface to upload textures to.
    output.textures_delta.clear();
    ensure!(!output.shapes.is_empty(), "Empty settings page");
    output
        .platform_output
        .accesskit_update
        .ok_or_else(|| anyhow::anyhow!("Missing AccessKit tree"))
}

fn smoke_context() -> Context {
    let ctx = Context::default();
    theme(&ctx);
    ctx.enable_accesskit();
    ctx
}
fn tree_has(tree: &egui::accesskit::TreeUpdate, text: &str) -> bool {
    tree.nodes
        .iter()
        .any(|(_, node)| node.label() == Some(text) || node.value() == Some(text))
}
fn check_presets(ctx: &Context, app: &mut WispApp) -> Result<()> {
    app.tab = 1;
    for (i, (_, url, model)) in PRESETS.iter().enumerate() {
        app.draft.key = "discard-me".into();
        app.draft.switch(i);
        let d = &app.draft;
        ensure!(
            d.url == *url
                && d.model == *model
                && d.api() == (i != 0)
                && d.keyring == !matches!(i, 0 | 4)
                && d.key.is_empty()
        );
        ensure!(d.models.is_empty());
        if i == 1 {
            ensure!(d.effort == "low");
        }
        if i == 2 {
            app.draft.key = "secret-smoke-marker".into();
        }
        let tree = smoke_frame(ctx, app, vec![])?;
        ensure!(
            tree_has(&tree, "Endpoint URL") == (i != 0),
            "Endpoint visibility for preset {i}"
        );
        ensure!(
            tree_has(&tree, "Sign in with ChatGPT") == (i == 0),
            "Login visibility for preset {i}"
        );
        let password = tree
            .nodes
            .iter()
            .any(|(_, node)| node.role() == egui::accesskit::Role::PasswordInput);
        ensure!(password == (i != 0), "Password semantics for preset {i}");
        ensure!(
            !format!("{tree:?}").contains("secret-smoke-marker"),
            "Password disclosed to AccessKit"
        );
    }
    app.draft.switch(1);
    let d = &mut app.draft;
    d.models = vec!["subq-savant-latest".into(), "subq-savant-1.5".into()];
    d.model.clone_from(&d.models[1]);
    ensure!(d.selected_model() == "subq-savant-1.5");
    d.model = "my-custom-model".into();
    ensure!(d.selected_model() == "Custom");
    d.switch(0);
    ensure!(d.models.is_empty() && !d.api());
    Ok(())
}
fn check_preview(preview: &mut Preview) -> Result<()> {
    preview.tint(MINT);
    let before = preview
        .renderer
        .render(&preview.avatar.uniforms(64))
        .to_vec();
    preview.tint([255, 120, 80]);
    let after = preview.renderer.render(&preview.avatar.uniforms(64));
    ensure!(
        after.len() == 64 * 64 * 4
            && after != before
            && after.as_chunks::<4>().0.iter().any(|p| p[3] > 0)
    );
    Ok(())
}
fn run_smoke_test() -> Result<()> {
    let ctx = smoke_context();
    let mut app = WispApp::new(AvatarRenderer::software(), None)?;
    for tab in [0, 1, 2, 3, 0] {
        app.tab = tab;
        let tree = smoke_frame(&ctx, &mut app, vec![])?;
        let expected = [
            "Start Live",
            "Sign in with ChatGPT",
            "Spoken replies",
            "Niri shortcuts",
        ][tab];
        ensure!(tree_has(&tree, expected), "Missing {expected}");
        ensure!(tree_has(&tree, "Stop"), "Missing Stop on page {tab}");
        if tab == 0 {
            ensure!(
                tree_has(&tree, "Keep mascot when the app closes"),
                "Missing mascot setting"
            );
        }
        if tab == 2 {
            ensure!(
                tree_has(&tree, "Show what Wisp heard"),
                "Missing transcript setting"
            );
        }
    }
    check_presets(&ctx, &mut app)?;
    app.tab = 0;
    let mut state = ControlState::idle(7);
    state.active = true;
    state.phase = "listening".into();
    ensure!(app.stream.observe(state.clone()) && !app.stream.observe(state));
    ensure!(app.badge().0 == "Listening");
    smoke_frame(&ctx, &mut app, vec![])?;
    check_preview(&mut app.preview)?;
    app.preview.renderer = tokio::runtime::Builder::new_current_thread()
        .build()?
        .block_on(AvatarRenderer::new());
    let gpu = matches!(app.preview.renderer, AvatarRenderer::Gpu(_));
    check_preview(&mut app.preview)?;
    ensure!(
        !gpu || matches!(app.preview.renderer, AvatarRenderer::Gpu(_)),
        "GPU preview failed during rendering"
    );
    println!("PASS  Pure-Rust Wisp settings app, presets, and AccessKit");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_notices_and_hover_only_use_daemon_display_text() -> Result<()> {
        use wisp_protocol::{Reply, privacy::HIDDEN_ERROR};
        let mut app = WispApp::new(AvatarRenderer::software(), None)?;
        let secret = "Recognizer setup: /missing/token=planted-token";
        let safe = format!(
            "Error: {}",
            wisp_protocol::safe_message::SafeMessage::PASSWORD_CHECK_FAILED
        );
        for display in [None, Some(HIDDEN_ERROR), Some(safe.as_str())] {
            let mut reply = Reply::new(uuid::Uuid::nil(), uuid::Uuid::nil(), false, secret);
            reply.display_error = display.map(str::to_owned);
            let wire = serde_json::to_vec(&reply)?;
            let received: Reply = serde_json::from_slice(&wire)?;
            app.error(received.into_result().unwrap_err());
            let (message, true) = app.notice.as_ref().unwrap() else {
                panic!("expected error")
            };
            let (visible, hover) = notice_text(message);
            for text in [visible.as_str(), hover] {
                assert_eq!(text, display.unwrap_or(HIDDEN_ERROR));
                assert!(!text.contains("planted-token"));
            }
        }
        app.error(anyhow::anyhow!(secret));
        assert_eq!(app.notice.unwrap().0, HIDDEN_ERROR);
        Ok(())
    }

    #[test]
    fn mismatch_is_accessible_on_every_tab_and_worker_failures_do_not_clear_it() -> Result<()> {
        let mut app = WispApp::new(AvatarRenderer::software(), None)?;
        app.status_result(Err(wisp_protocol::BuildMismatch {
            message: "old build".into(),
        }
        .into()));
        app.watch_failed();
        assert_eq!(app.badge().0, "Update required");
        app.error(
            wisp_protocol::BuildMismatch {
                message: "Daemon build mismatch (client 0.1.0+f88201290437)".into(),
            }
            .into(),
        );
        assert_eq!(
            app.notice.take().unwrap().0,
            "Error: Wisp was updated. Restart it to continue."
        );
        for tab in 0..4 {
            let ctx = smoke_context();
            app.tab = tab;
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(460., 420.),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw, |ui| app.ui(ui));
            output.textures_delta.clear();
            let tree = output.platform_output.accesskit_update.unwrap();
            assert!(tree_has(&tree, "Wisp was updated. Restart it to continue."));
            assert!(tree_has(
                &tree,
                "A running task will stop. ChatGPT may ask you to sign in again."
            ));
            assert!(tree_has(&tree, "Restart"));
            assert!(tree_has(&tree, "Stop"));
            assert!(!tree_has(&tree, "Offline"));
        }
        assert!(
            !format!("{:?}", smoke_frame(&smoke_context(), &mut app, vec![])?)
                .contains("in a terminal")
        );
        app.restarted = true;
        assert!(
            format!("{:?}", smoke_frame(&smoke_context(), &mut app, vec![])?)
                .contains("in a terminal")
        );
        app.restarting = true;
        let tree = smoke_frame(&smoke_context(), &mut app, vec![])?;
        assert!(
            tree.nodes
                .iter()
                .any(|(_, node)| node.label() == Some("Restart") && node.is_disabled())
        );
        Ok(())
    }

    #[test]
    fn status_recovers_and_other_errors_are_not_mismatches() -> Result<()> {
        let mut app = WispApp::new(AvatarRenderer::software(), None)?;
        app.status_result(Err(wisp_protocol::BuildMismatch {
            message: "old build".into(),
        }
        .into()));
        let snap: StatusSnapshot = serde_json::from_value(serde_json::json!({
            "version": wisp_protocol::VERSION, "build_id": wisp_protocol::BUILD_ID, "mode": "idle",
            "provider": {"kind":"chat_completions","label":"Custom","endpoint":null,"model":"demo","effort":"low","signed_in":false,"plan_use_disabled":false,"busy":false,"summary":""},
            "stt":{"preference":"auto","active":"whisper","parakeet_available":false,"whisper_available":true,"summary":""},
            "microphone":{"current":"default","env_override":false},
            "speech":{"mode":"off","summary":""},
            "capabilities":{"desktop":"test","summary":"","items":[]}
        }))?;
        app.status_result(Ok(snap));
        assert_eq!(app.badge().0, "Running");
        assert_eq!(summary(app.snapshot.as_ref().unwrap())[1], "demo");
        for error in [
            anyhow::anyhow!(std::io::Error::from(std::io::ErrorKind::NotFound)),
            anyhow::anyhow!(std::io::Error::from(std::io::ErrorKind::TimedOut)),
        ] {
            app.stream = Stream::default();
            app.status_result(Err(error));
            assert!(!app.mismatch);
            assert_eq!(app.badge().0, "Offline");
            app.tab = 0;
            let tree = smoke_frame(&smoke_context(), &mut app, vec![])?;
            assert!(tree_has(&tree, "Start Daemon"));
            assert!(!tree_has(
                &tree,
                "Wisp was updated. Restart it to continue."
            ));
        }
        Ok(())
    }

    #[test]
    fn mascot_setting_only_changes_after_successful_save() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut app = WispApp::new(AvatarRenderer::software(), None)?;
        app.root = tmp.path().join("wisp");
        app.set_keep_mascot(false);
        assert!(!app.keep_mascot);
        assert!(!backend::read_toggle(&app.root, Toggle::KeepMascot)?);
        std::fs::remove_file(app.root.join("keep-mascot"))?;
        std::fs::create_dir(app.root.join("keep-mascot"))?;
        app.set_keep_mascot(true);
        assert!(!app.keep_mascot);
        assert!(app.notice.as_ref().is_some_and(|(_, error)| *error));
        Ok(())
    }

    #[test]
    fn motion_settings_only_change_after_successful_saves() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut app = WispApp::new(AvatarRenderer::software(), None)?;
        app.root = tmp.path().join("wisp");
        app.set_mascot_speed(50);
        app.set_animate_mascot(false);
        assert!(!app.animate_mascot && app.mascot_speed == 50);
        assert!(!backend::read_toggle(&app.root, Toggle::AnimateMascot)?);
        assert_eq!(backend::read_mascot_speed(&app.root)?, 50);
        for name in ["animate-mascot", "mascot-speed"] {
            std::fs::remove_file(app.root.join(name))?;
            std::fs::create_dir(app.root.join(name))?;
        }
        app.set_animate_mascot(true);
        assert!(app.notice.take().is_some_and(|(_, error)| error));
        app.set_mascot_speed(200);
        assert!(app.notice.is_some_and(|(_, error)| error));
        assert!(!app.animate_mascot && app.mascot_speed == 50);
        Ok(())
    }

    #[test]
    fn heard_setting_reports_failed_saves_without_changing_the_switch() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut app = WispApp::new(AvatarRenderer::software(), None)?;
        app.root = tmp.path().join("wisp");
        assert!(!app.show_heard);
        app.set_show_heard(true);
        assert!(app.show_heard && backend::read_toggle(&app.root, Toggle::ShowHeard)?);
        std::fs::remove_file(app.root.join("show-heard"))?;
        std::fs::create_dir(app.root.join("show-heard"))?;
        app.set_show_heard(false);
        assert!(app.show_heard);
        assert!(app.notice.as_ref().is_some_and(|(_, error)| *error));
        Ok(())
    }

    #[test]
    fn invalid_heard_setting_is_off_and_reports_an_app_error() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut app = WispApp::new(AvatarRenderer::software(), None)?;
        app.root = tmp.path().to_path_buf();
        backend::write_toggle(&app.root, Toggle::ShowHeard, true)?;
        app.reload_show_heard();
        assert!(app.show_heard);
        std::fs::write(app.root.join("show-heard"), "invalid")?;
        app.reload_show_heard();
        assert!(!app.show_heard);
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|(message, error)| { *error && message.contains("show-heard") })
        );
        Ok(())
    }

    #[test]
    fn settings_smoke() -> Result<()> {
        run_smoke_test()
    }

    #[test]
    fn compact_fractional_scale_keeps_stop_available_during_settings_jobs() -> Result<()> {
        let ctx = smoke_context();
        let mut app = WispApp::new(AvatarRenderer::software(), None)?;
        app.busy = true;
        for tab in 0..4 {
            app.tab = tab;
            let mut raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(460., 420.),
                )),
                ..Default::default()
            };
            raw.viewports
                .get_mut(&ViewportId::ROOT)
                .unwrap()
                .native_pixels_per_point = Some(1.5);
            let mut output = ctx.run_ui(raw, |ui| app.ui(ui));
            output.textures_delta.clear();
            assert_eq!(output.pixels_per_point, 1.5);
            assert_eq!(app.preview.texture.as_ref().unwrap().resolution(), [60, 60]);
            let tree = output.platform_output.accesskit_update.unwrap();
            assert!(
                tree.nodes
                    .iter()
                    .any(|(_, node)| node.label() == Some("Stop") && !node.is_disabled())
            );
        }
        Ok(())
    }

    #[test]
    fn summary_uses_typed_status_and_known_presets() -> Result<()> {
        let mut snap: StatusSnapshot = serde_json::from_value(serde_json::json!({
            "version":wisp_protocol::VERSION,"build_id":"test","mode":"idle",
            "provider":{"kind":"chat_gpt","label":"ChatGPT","endpoint":null,"model":"demo","effort":"low","signed_in":true,"plan_use_disabled":false,"busy":false,"summary":""},
            "stt":{"preference":"auto","active":"parakeet","parakeet_available":true,"whisper_available":false,"summary":""},
            "microphone":{"current":"usb","env_override":true},
            "speech":{"mode":"off","summary":""},
            "capabilities":{"desktop":"test","summary":"","items":[]}
        }))?;
        assert_eq!(
            summary(&snap),
            [
                "ChatGPT",
                "demo",
                "low",
                "Parakeet",
                "usb (WISP_AUDIO_SOURCE)"
            ]
        );
        assert_eq!(chat_account_text(&snap.provider), "Signed in");
        snap.provider.plan_use_disabled = true;
        assert_eq!(summary(&snap)[1], "Signed in · consent required");
        assert_eq!(
            chat_account_text(&snap.provider),
            "Signed in · consent required"
        );
        assert!(!backend::chat_signed_in(&snap.provider));
        snap.provider.signed_in = false;
        assert_eq!(summary(&snap)[1], "Signed out");
        assert_eq!(chat_account_text(&snap.provider), "Signed out");
        snap.provider.kind = ProviderKind::ChatCompletions;
        snap.provider.endpoint = Some(PRESETS[1].1.into());
        snap.stt.active = None;
        assert_eq!(summary(&snap)[0], "SubQ AI");
        assert_eq!(summary(&snap)[3], "Unavailable");
        Ok(())
    }

    #[test]
    fn keyboard_navigation() -> Result<()> {
        let mut app = WispApp::new(AvatarRenderer::software(), None)?;
        let ctx = smoke_context();
        let ctrl = egui::Modifiers::CTRL;
        for (key, modifiers, expected) in [
            (Key::Num4, ctrl, 3),
            (Key::Tab, ctrl, 0),
            (Key::Tab, ctrl | egui::Modifiers::SHIFT, 3),
            (Key::Num2, ctrl, 1),
        ] {
            let event = egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            };
            smoke_frame(&ctx, &mut app, vec![event])?;
            assert_eq!(app.tab, expected);
        }
        Ok(())
    }
    #[test]
    fn presets_and_accessible_password() -> Result<()> {
        let mut app = WispApp::new(AvatarRenderer::software(), None)?;
        check_presets(&smoke_context(), &mut app)?;
        let d = &mut app.draft;
        d.switch(5);
        d.url = "https://example.org/v1/chat/completions".into();
        d.key = "discard".into();
        d.models.push("old".into());
        d.stored = true;
        let generation = d.generation;
        d.endpoint_changed();
        assert!(d.key.is_empty() && d.models.is_empty() && !d.stored && d.generation != generation);
        Ok(())
    }
    #[test]
    fn saved_provider_retains_custom_effort_and_token_limit() -> Result<()> {
        let saved = Provider {
            endpoint: PRESETS[1].1.into(),
            model: "custom".into(),
            vision: false,
            keyring: true,
            reasoning_effort: Some("extended".into()),
            max_tokens: Some(300),
        };
        let mut draft = Draft {
            saved: Some(saved.clone()),
            ..Default::default()
        };
        draft.switch(1);
        assert_eq!(draft.provider()?, Some(saved));
        draft.switch(2);
        assert_eq!(draft.provider()?.unwrap().max_tokens, None);
        Ok(())
    }
    #[test]
    fn stream_filters_heartbeats_and_preserves_terminal_reply() {
        let mut stream = Stream::default();
        let mut state = ControlState::idle(1);
        state.active = true;
        state.phase = "listening".into();
        assert!(stream.observe(state.clone()));
        assert_eq!(stream.mode, Some(DaemonMode::Listening));
        assert!(!stream.observe(state.clone()));
        state.seq += 1;
        state.phase = "acting".into();
        assert!(stream.observe(state.clone()));
        assert_eq!(stream.mode, Some(DaemonMode::Busy));
        state.seq += 1;
        state.active = false;
        state.phase = "done".into();
        state.reply = "Complete".into();
        assert!(stream.observe(state));
        assert!(stream.observe(ControlState::idle(4)));
        assert_eq!(stream.mode, Some(DaemonMode::Idle));
        assert_eq!(stream.detail.unwrap().reply, "Complete");
    }
    #[test]
    fn tint_changes_pixels_and_round_trips() {
        let mut preview = Preview::new(AvatarRenderer::software());
        check_preview(&mut preview).unwrap();
        assert_eq!(rgb(&preview.hex), Some(preview.avatar.color));
        assert_eq!(rgb("#6CE5b5"), Some(MINT));
        for invalid in ["#000", "abcdefg", "##123456", "二二"] {
            assert_eq!(rgb(invalid), None);
        }
    }
}
