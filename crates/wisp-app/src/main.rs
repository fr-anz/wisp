mod backend;
mod pages;
mod system;

use adw::prelude::*;
use anyhow::Result;
use backend::*;
use gtk::{gio, glib};
use pages::*;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use wisp_protocol::{Command, ControlState, DaemonMode};

fn main() -> glib::ExitCode {
    let smoke = std::env::args().any(|arg| arg == "--smoke-test");
    let app = adw::Application::builder()
        .application_id("dev.wisp.App")
        .flags(if smoke {
            gio::ApplicationFlags::NON_UNIQUE
        } else {
            gio::ApplicationFlags::empty()
        })
        .build();
    app.connect_activate(move |app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceDark);
        let css = gtk::CssProvider::new();
        css.load_from_string(include_str!("style.css"));
        gtk::style_context_add_provider_for_display(
            &gtk::gdk::Display::default().unwrap(),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        build(app, smoke);
    });
    if !smoke {
        // Ctrl+C in a terminal closes the window like its button. A second one quits at once.
        for signal in [2, 15] {
            let app = app.downgrade();
            glib::unix_signal_add_local(signal, move || {
                if let Some(app) = app.upgrade() {
                    match app.active_window() {
                        Some(window) => window.close(),
                        None => app.quit(),
                    }
                }
                glib::ControlFlow::Continue
            });
        }
    }
    app.run_with_args(&["wisp-app"])
}

/// The mascot leaves with the app, but not in the middle of a task, because it holds the Stop button.
async fn close_mascot(app: adw::Application, _running: gio::ApplicationHoldGuard) {
    let mut idle = 0;
    // Local Live is idle for a moment between turns, so one idle answer is not enough.
    while idle < 2 {
        let working = gio::spawn_blocking(system::working)
            .await
            .expect("worker panicked");
        idle = if working { 0 } else { idle + 1 };
        glib::timeout_future(Duration::from_millis(400)).await;
        if app.active_window().is_some() {
            return; // Opened again.
        }
    }
    let _ = gio::spawn_blocking(system::close_hud).await;
}

fn combo(group: &adw::PreferencesGroup, title: &str, options: &[&str]) -> adw::ComboRow {
    let row = adw::ComboRow::builder()
        .title(title)
        .model(&gtk::StringList::new(options))
        .use_markup(false)
        .build();
    group.add(&row);
    row
}

fn selected(row: &adw::ComboRow) -> String {
    row.selected_item()
        .and_downcast::<gtk::StringObject>()
        .map(|v| v.string().to_string())
        .unwrap_or_default()
}

fn button(title: &str) -> gtk::Button {
    gtk::Button::builder()
        .label(title)
        .valign(gtk::Align::Center)
        .build()
}

struct Ui {
    path: PathBuf,
    saved: RefCell<Option<Provider>>,
    chat_effort: RefCell<String>,
    smoke: bool,
    polling: Cell<bool>,
    sources_requested: Cell<bool>,
    pending_poll: Cell<bool>,
    live_mode: Cell<Option<DaemonMode>>,
    signed: Cell<bool>,
    lookup_id: Cell<u64>,
    page: gtk::Stack,
    control: Control,
    status: gtk::Label,
    footer: gtk::Box,

    note: gtk::Label,
    preset: adw::ComboRow,
    auth: adw::ActionRow,
    login: gtk::Button,
    url: adw::EntryRow,
    key: adw::PasswordEntryRow,
    keyring: adw::SwitchRow,
    clear: gtk::Button,
    vision: adw::SwitchRow,
    models: adw::ComboRow,
    slug: adw::EntryRow,
    effort: adw::ComboRow,
    stt: adw::ComboRow,
    mic: adw::ComboRow,
    speech: adw::ComboRow,
}

fn build(app: &adw::Application, smoke: bool) {
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Wisp")
        .icon_name("wisp")
        .default_width(780)
        .default_height(560)
        .width_request(620)
        .height_request(460)
        .css_classes(["wisp"])
        .build();
    let split = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    window.set_content(Some(&split));
    let nav = gtk::ListBox::new();
    let status = label("●  Offline", "state");
    split.append(&rail(&status, &nav));
    let view = gtk::Box::new(gtk::Orientation::Vertical, 0);
    view.set_hexpand(true);
    split.append(&view);
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    header.add_css_class("app-header");
    let title = label("Control", "headline");
    title.set_hexpand(true);
    header.append(&title);
    let controls = gtk::WindowControls::builder()
        .side(gtk::PackType::End)
        .decoration_layout(":minimize,maximize,close")
        .valign(gtk::Align::Center)
        .build();
    header.append(&controls);
    view.append(&gtk::WindowHandle::builder().child(&header).build());
    let page = gtk::Stack::new();
    page.set_vexpand(true);
    view.append(&page);
    let [home, provider, audio, system] = TABS.map(|(name, _)| pages::page(&page, name));
    let control = Control::new(&home);
    shortcuts(&system);
    let providers = section(&provider, "Account", None);
    let preset = combo(&providers, "Provider", &PRESETS.map(|p| p.0));
    let auth = adw::ActionRow::builder()
        .title("Signed out")
        .subtitle("Use your subscription")
        .build();
    let login = button("Sign in with ChatGPT");

    auth.add_suffix(&login);
    providers.add(&auth);
    let url = adw::EntryRow::builder()
        .title("Endpoint URL")
        .input_purpose(gtk::InputPurpose::Url)
        .build();
    providers.add(&url);
    let key = adw::PasswordEntryRow::builder().title("API key").build();
    providers.add(&key);
    let keyring = adw::SwitchRow::builder()
        .title("Use system keyring")
        .build();
    let clear = gtk::Button::builder()
        .icon_name("user-trash-symbolic")
        .tooltip_text("Clear saved key")
        .valign(gtk::Align::Center)
        .css_classes(["flat", "clear-key"])
        .build();
    key.add_suffix(&clear);
    providers.add(&keyring);
    let vision = adw::SwitchRow::builder()
        .title("Allow desktop images")
        .subtitle("Required for desktop control")
        .build();
    providers.add(&vision);

    let refresh = button("Refresh");
    refresh.set_child(Some(
        &adw::ButtonContent::builder()
            .icon_name("view-refresh-symbolic")
            .label("Refresh")
            .build(),
    ));
    refresh.add_css_class("flat");
    let model = section(&provider, "Model", Some(&refresh));
    let models = combo(&model, "Model", &["Custom"]);
    models.set_enable_search(true);
    models.set_visible(false);
    models.connect_model_notify(|row| {
        row.set_visible(row.model().is_some_and(|list| list.n_items() > 1))
    });
    let slug = adw::EntryRow::builder().title("Model ID").build();
    model.add(&slug);
    let effort = combo(
        &model,
        "Thinking effort",
        &["Default", "Low", "Medium", "High", "Max", "XHigh"],
    );
    let voice = section(&audio, "Input", None);
    let stt = combo(&voice, "Speech-to-text", &["Auto", "Parakeet", "Whisper"]);
    let mic = combo(&voice, "Microphone", &["default"]);
    let replies = section(&audio, "Output", None);
    let speech = combo(&replies, "Spoken replies", &["Off", "Contextual", "Always"]);
    let footer = gtk::Box::new(gtk::Orientation::Vertical, 8);
    footer.add_css_class("footer");
    let note = gtk::Label::builder()
        .visible(false)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .max_width_chars(38)
        .lines(3)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["feedback"])
        .build();
    footer.append(&note);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let test = button("Test Connection");
    let save = button("Save & Apply");
    save.add_css_class("primary");
    actions.append(&test);
    actions.append(&gtk::Box::builder().hexpand(true).build());
    actions.append(&save);
    footer.append(&actions);
    view.append(&footer);
    nav.connect_row_selected(glib::clone!(
        #[weak]
        page,
        #[weak]
        footer,
        #[weak]
        test,
        #[weak]
        note,
        move |_, row| {
            let Some(row) = row else { return };
            let i = row.index() as usize;
            let name = TABS[i].0;
            title.set_label(name);
            page.set_visible_child_name(name);
            footer.set_visible(matches!(i, 1 | 2));
            test.set_visible(i == 1);
            note.set_visible(false);
        }
    ));
    footer.set_visible(false);
    nav.select_row(nav.row_at_index(0).as_ref());
    let root = glib::user_config_dir().join("wisp");
    let path = root.join("provider.toml");
    let saved = if smoke { Ok(None) } else { read(&path) };
    let settings = if smoke {
        Ok(None)
    } else {
        read::<Settings>(&root.join("config.toml"))
    };
    let invalid = saved.is_err();
    let problem = saved
        .as_ref()
        .err()
        .or(settings.as_ref().err())
        .map(ToString::to_string);
    let settings = settings.unwrap_or_default().unwrap_or_default();
    stt.set_selected(index(STT, &settings.stt));
    speech.set_selected(index(SPEECH, &settings.speech));
    let saved = saved.unwrap_or_default();
    preset.set_selected(if invalid {
        5
    } else {
        saved.as_ref().map_or(0, Provider::preset) as u32
    });
    let ui = Rc::new(Ui {
        path,
        saved: RefCell::new(saved),
        chat_effort: RefCell::new(settings.reasoning_effort.clone()),
        smoke,
        polling: Cell::new(false),
        sources_requested: Cell::new(false),
        pending_poll: Cell::new(false),
        live_mode: Cell::new(None),
        signed: Cell::new(false),
        lookup_id: Cell::new(0),
        page,
        footer,
        control,
        status,

        note,
        preset,
        auth,
        login,
        url,
        key,
        keyring,
        clear,
        vision,
        models,
        slug,
        effort,
        stt,
        mic,
        speech,
    });
    ui.preset.connect_selected_notify(glib::clone!(
        #[weak]
        ui,
        move |_| ui.switch()
    ));
    ui.url.connect_changed(glib::clone!(
        #[weak]
        ui,
        move |row| {
            ui.key.set_text("");
            ui.models
                .set_model(Some(&gtk::StringList::new(&["Custom"])));
            ui.keyring.set_active(row.text().starts_with("https://"));
            ui.lookup();
        }
    ));
    ui.keyring.connect_active_notify(glib::clone!(
        #[weak]
        ui,
        move |row| {
            ui.key.set_sensitive(row.is_active());
            if !row.is_active() {
                ui.key.set_text("");
            }
        }
    ));
    ui.models.connect_selected_notify(glib::clone!(
        #[weak]
        ui,
        move |row| {
            if row.selected() != 0
                && row.selected_item().is_some()
                && ui.slug.text().as_str() != selected(row)
            {
                ui.slug.set_text(&selected(row));
            }
        }
    ));
    ui.slug.connect_changed(glib::clone!(
        #[weak]
        ui,
        move |_| ui.sync_model()
    ));
    refresh.connect_clicked(glib::clone!(
        #[weak]
        ui,
        move |_| ui.refresh(false)
    ));
    test.connect_clicked(glib::clone!(
        #[weak]
        ui,
        move |_| ui.refresh(true)
    ));
    save.connect_clicked(glib::clone!(
        #[weak]
        ui,
        move |_| ui.save()
    ));
    ui.login.connect_clicked(glib::clone!(
        #[weak]
        ui,
        move |_| ui.authenticate()
    ));
    ui.clear.connect_clicked(glib::clone!(
        #[weak]
        ui,
        move |_| {
            let Ok(url) = endpoint(&ui.url.text()) else {
                return;
            };
            let dialog = adw::AlertDialog::new(
                Some("Clear saved API key?"),
                Some(
                    "This removes the saved key and reloads the provider, cancelling active work.",
                ),
            );
            dialog.add_response("cancel", "Cancel");
            dialog.add_response("clear", "Clear key");
            dialog.set_response_appearance("clear", adw::ResponseAppearance::Destructive);
            dialog.set_default_response(Some("cancel"));
            dialog.set_close_response("cancel");
            glib::spawn_future_local(async move {
                if dialog.choose_future(Some(&ui.page)).await != "clear" {
                    return;
                }
                ui.run(
                    "Clearing key…",
                    move || backend::clear(&url),
                    |ui, ()| {
                        ui.lookup();
                        ui.message("Saved key cleared", false);
                    },
                );
            });
        }
    ));
    if !settings.reasoning_effort.is_empty() {
        ui.control.values[2].set_label(&settings.reasoning_effort);
    }
    if let Some(p) = ui.saved.borrow().as_ref() {
        ui.control.values[0].set_label(PRESETS[p.preset()].0);
        ui.control.values[1].set_label(&p.model);
        ui.control.values[2].set_label(p.reasoning_effort.as_deref().unwrap_or("default"));
    }
    if !settings.audio_source.is_empty() {
        ui.control.values[4].set_label(&settings.audio_source);
    }
    if !settings.stt.is_empty() {
        ui.control.values[3].set_label(&settings.stt);
    }
    ui.switch();
    ui.sources("", &settings.audio_source);
    if let Some(problem) = problem {
        nav.select_row(nav.row_at_index(1).as_ref());
        ui.message(&problem, true);
    }
    window.present();
    let closed = Arc::new(AtomicBool::new(false));
    if smoke {
        for i in [1, 2, 3, 0, 1] {
            nav.select_row(nav.row_at_index(i).as_ref());
            assert_eq!(
                ui.page.visible_child_name().as_deref(),
                Some(TABS[i as usize].0)
            );
        }
        assert!(ui.login.is_sensitive());
        for (i, (_, url, model)) in PRESETS.iter().enumerate() {
            ui.preset.set_selected(i as u32);
            assert_eq!(ui.url.text().as_str(), *url);
            assert_eq!(ui.slug.text().as_str(), *model);
            assert_eq!(ui.url.is_visible(), i != 0);
            assert_eq!(ui.keyring.is_active(), !matches!(i, 0 | 4));
        }
        ui.preset.set_selected(1);
        assert_eq!(ui.effort.selected(), 1);
        ui.models.set_model(Some(&gtk::StringList::new(&[
            "Custom",
            "subq-savant-latest",
            "subq-savant-1.5",
        ])));
        assert!(ui.models.is_visible());
        ui.models.set_selected(2);
        assert_eq!(ui.slug.text().as_str(), "subq-savant-1.5");
        ui.slug.set_text("my-custom-model");
        assert_eq!(ui.models.selected(), 0);
        ui.key.set_text("smoke-test-key");
        ui.preset.set_selected(2);
        assert!(ui.key.text().is_empty());
        assert!(!ui.models.is_visible());
        ui.preset.set_selected(0);
        assert!(ui.login.is_sensitive());
        glib::timeout_add_local_once(
            Duration::from_millis(200),
            glib::clone!(
                #[strong]
                window,
                move || {
                    println!("PASS  Native Wisp app and provider presets");
                    window.close();
                }
            ),
        );
    } else {
        watch(Rc::downgrade(&ui), closed.clone());
        ui.poll();
        let opened = Rc::downgrade(&ui);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(system::open)
                .await
                .expect("worker panicked");
            let Some(ui) = opened.upgrade() else { return };
            if let Err(e) = result {
                ui.control.problem(&e.to_string());
            }
            ui.poll();
        });
        glib::timeout_add_seconds_local(
            5,
            glib::clone!(
                #[weak]
                ui,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move || {
                    if !ui.polling.get() {
                        ui.poll();
                    }
                    glib::ControlFlow::Continue
                }
            ),
        );
    }
    // The window owns the controller. Widget callbacks hold only weak references.
    let app = app.downgrade();
    window.connect_destroy(move |_| {
        closed.store(true, Ordering::Relaxed);
        ui.lookup_id.set(ui.lookup_id.get() + 1);
        if !smoke && let Some(app) = app.upgrade() {
            // Held here, because the app quits before a spawned future first runs.
            let running = app.hold();
            glib::spawn_future_local(close_mascot(app, running));
        }
    });
}

fn badge(mode: DaemonMode) -> &'static str {
    match mode {
        DaemonMode::Listening => "●  Listening",
        DaemonMode::Busy => "●  Working",
        DaemonMode::Idle | DaemonMode::CaptureFailed => "●  Running",
    }
}

#[derive(Default)]
struct Watch {
    after_seq: Option<u64>,
    active: bool,
}

impl Watch {
    fn observe(&mut self, state: &ControlState) -> Option<(DaemonMode, bool)> {
        if self.after_seq == Some(state.seq) {
            return None; // Long-poll heartbeat.
        }
        let refresh = self.after_seq.is_none()
            || (self.active && !state.active)
            || (!state.active && matches!(state.phase.as_str(), "done" | "error"));
        self.after_seq = Some(state.seq);
        self.active = state.active;
        let mode = if !state.active {
            DaemonMode::Idle
        } else if state.phase == "listening" {
            DaemonMode::Listening
        } else {
            DaemonMode::Busy
        };
        Some((mode, refresh))
    }
}

fn watch(ui: std::rc::Weak<Ui>, closed: Arc<AtomicBool>) {
    // Keep at most one blocking request outstanding. Each await resumes on GTK's
    // main context, without holding the window or queuing audio level events.
    glib::spawn_future_local(async move {
        let mut cursor = Watch::default();
        while !closed.load(Ordering::Relaxed) {
            let after = cursor.after_seq;
            let result = gio::spawn_blocking(move || backend::watch_control(after))
                .await
                .expect("watch worker panicked");
            if closed.load(Ordering::Relaxed) {
                break;
            }
            let Some(ui) = ui.upgrade() else { break };
            match result {
                Ok(state) => {
                    if let Some((mode, refresh)) = cursor.observe(&state) {
                        ui.live_mode.set(mode.is_active().then_some(mode));
                        ui.status.set_label(badge(mode));
                        ui.control.set_connected(true);
                        ui.control.apply_control_state(&state);
                        if refresh {
                            ui.poll();
                        }
                    }
                }
                Err(_) => {
                    if cursor.after_seq.is_some() {
                        cursor = Watch::default();
                        ui.live_mode.set(None);
                        ui.poll();
                    }
                    drop(ui);
                    glib::timeout_future(Duration::from_secs(1)).await;
                }
            }
        }
    });
}

fn status(label: &gtk::Label, text: &str, error: bool) {
    label.set_label(text);
    label.remove_css_class(if error { "good" } else { "bad" });
    label.add_css_class(if error { "bad" } else { "good" });
    label.set_visible(true);
}

impl Ui {
    fn message(&self, text: &str, error: bool) {
        let text: String = text.chars().take(240).collect();
        self.note.set_tooltip_text(Some(&text));
        status(&self.note, &text, error);
    }

    fn run<T: Send + 'static>(
        self: &Rc<Self>,
        progress: &str,
        task: impl FnOnce() -> Result<T> + Send + 'static,
        done: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        for name in [TABS[1].0, TABS[2].0] {
            self.page.child_by_name(name).unwrap().set_sensitive(false);
        }
        self.footer.set_sensitive(false);
        status(&self.note, progress, false);
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(task).await.expect("worker panicked");
            for name in [TABS[1].0, TABS[2].0] {
                ui.page.child_by_name(name).unwrap().set_sensitive(true);
            }
            ui.footer.set_sensitive(true);
            match result {
                Ok(value) => done(&ui, value),
                Err(e) => ui.message(&e.to_string(), true),
            }
            if ui.pending_poll.get() {
                ui.poll();
            }
        });
    }

    fn switch(self: &Rc<Self>) {
        let i = self.preset.selected() as usize;
        let api = i != 0;
        let (_, url, model) = PRESETS[i];
        let saved = self.saved.borrow();
        let p = saved.as_ref().filter(|p| p.preset() == i);
        self.auth.set_visible(!api);
        self.url.set_visible(api);
        self.url.set_editable(i >= 4);
        self.key.set_visible(api);
        self.keyring.set_visible(api);
        self.vision.set_visible(api);
        self.key.set_text("");
        self.url.set_text(p.map_or(url, |p| &p.endpoint));
        self.keyring
            .set_active(p.map_or(!matches!(i, 0 | 4), |p| p.keyring));
        self.key.set_sensitive(self.keyring.is_active());
        self.vision.set_active(p.is_none_or(|p| p.vision));
        self.lookup();
        self.models
            .set_model(Some(&gtk::StringList::new(&["Custom"])));
        self.slug.set_text(p.map_or(model, |p| &p.model));
        let chat = self.chat_effort.borrow();
        let value = if !api {
            chat.as_str()
        } else if i == 1 && p.is_none() {
            "low"
        } else {
            p.and_then(|p| p.reasoning_effort.as_deref())
                .unwrap_or("default")
        };
        let options = gtk::StringList::new(&["Default", "Low", "Medium", "High", "Max", "XHigh"]);
        let mut pos = index(EFFORT, value);
        if !value.is_empty() && !EFFORT.contains(&value) {
            options.append(value);
            pos = EFFORT.len() as u32;
        }
        self.effort.set_model(Some(&options));
        self.effort.set_selected(pos);
        self.note.set_visible(false);
        if !api && self.signed.get() {
            self.refresh(false);
        }
    }

    fn lookup(self: &Rc<Self>) {
        let id = self.lookup_id.get() + 1;
        self.lookup_id.set(id);
        self.clear.set_visible(false);
        self.keyring.set_subtitle("No saved key");
        if self.smoke {
            return;
        }
        let Ok(url) = endpoint(&self.url.text()) else {
            return;
        };
        let ui = self.clone();
        glib::spawn_future_local(async move {
            glib::timeout_future(Duration::from_millis(400)).await;
            if id != ui.lookup_id.get() {
                return;
            }
            let found = gio::spawn_blocking(move || stored(&url))
                .await
                .unwrap_or(false);
            if id == ui.lookup_id.get() && found {
                ui.clear.set_visible(true);
                ui.keyring
                    .set_subtitle("Saved in system keyring — leave blank to keep");
            }
        });
    }

    fn sources(&self, output: &str, current: &str) {
        let list = microphones(output, current);
        let names: Vec<_> = list.iter().map(String::as_str).collect();
        self.mic.set_model(Some(&gtk::StringList::new(&names)));
        self.mic.set_selected(index(&names, current));
    }

    fn poll(self: &Rc<Self>) {
        // A watch event can arrive during an older status read or a settings
        // change. Coalesce those refreshes and discard the stale snapshot.
        if !self.footer.is_sensitive() || self.polling.replace(true) {
            self.pending_poll.set(true);
            return;
        }
        self.pending_poll.set(false);
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(backend::status).await.unwrap();
            ui.polling.set(false);
            if ui.pending_poll.get() || !ui.footer.is_sensitive() {
                ui.poll();
                return;
            }
            let connected = result.is_ok();
            ui.control.set_connected(connected);
            // A newly started daemon may not have bound its socket when open() returns.
            if !ui.sources_requested.replace(connected) && connected {
                let ui = ui.clone();
                glib::spawn_future_local(async move {
                    match gio::spawn_blocking(|| send(Command::AudioSource { source: None })).await
                    {
                        Ok(Ok(output)) => ui.sources(&output, &selected(&ui.mic)),
                        _ => ui.sources_requested.set(false),
                    }
                });
            }
            let signed = if let Ok(snap) = result {
                ui.status
                    .set_label(badge(ui.live_mode.get().unwrap_or(snap.mode)));
                ui.control.update(&snap);
                let installed = |available: bool| {
                    if available {
                        "installed"
                    } else {
                        "unavailable"
                    }
                };
                ui.stt.set_subtitle(&format!(
                    "Parakeet {} · Whisper {}",
                    installed(snap.stt.parakeet_available),
                    installed(snap.stt.whisper_available)
                ));
                if snap.provider.busy {
                    return;
                }
                chat_signed_in(&snap.provider)
            } else {
                ui.status.set_label("●  Offline");
                ui.stt
                    .set_subtitle("Start the daemon to check installed engines");
                false
            };

            ui.login.set_label(if signed {
                "Sign out"
            } else {
                "Sign in with ChatGPT"
            });
            ui.auth.set_title(if !connected {
                "Daemon offline"
            } else if signed {
                "Signed in"
            } else {
                "Signed out"
            });
            if !ui.signed.replace(signed) && signed && ui.preset.selected() == 0 {
                ui.refresh(false);
            }
        });
    }

    fn authenticate(self: &Rc<Self>) {
        let signed = self.signed.get();
        let path = self.path.clone();
        self.run(
            if signed {
                "Signing out…"
            } else {
                "Complete sign-in in your browser…"
            },
            move || {
                if signed {
                    backend::send(Command::Logout)
                } else {
                    sign_in(&path, backend::send)
                }
            },
            |ui, _| {
                ui.saved.replace(None);
                ui.models
                    .set_model(Some(&gtk::StringList::new(&["Custom"])));
                ui.slug.set_text("");
                ui.note.set_visible(false);
                ui.poll();
            },
        );
    }

    fn sync_model(&self) {
        let Some(list) = self.models.model().and_downcast::<gtk::StringList>() else {
            return;
        };
        let slug = self.slug.text();
        let pos = (1..list.n_items())
            .find(|&i| list.string(i).as_ref() == Some(&slug))
            .unwrap_or(0);
        self.models.set_selected(pos);
    }

    fn refresh(self: &Rc<Self>, test: bool) {
        let chat = self.preset.selected() == 0;
        if chat && !self.signed.get() {
            self.message("Sign in with ChatGPT first", true);
            return;
        }
        let url = self.url.text().trim().to_owned();
        let key = self.key.text().trim().to_owned();
        let keyring = self.keyring.is_active();
        let active = self
            .saved
            .borrow()
            .as_ref()
            .is_some_and(|p| p.endpoint == url && p.keyring == keyring && key.is_empty());
        let start = Instant::now();
        self.run(
            if test {
                "Checking connection…"
            } else {
                "Fetching models…"
            },
            move || {
                if chat || (active && !test) {
                    Ok(models(&backend::send(Command::Model { slug: None })?, chat))
                } else {
                    catalog(&url, keyring, key)
                }
            },
            move |ui, items| {
                let list = gtk::StringList::new(&["Custom"]);
                for slug in &items {
                    list.append(slug);
                }
                ui.models.set_model(Some(&list));
                if ui.slug.text().is_empty()
                    && let Some(first) = items.first()
                {
                    ui.slug.set_text(first);
                }
                ui.sync_model();
                let result = if test { "Connected" } else { "Models loaded" };
                ui.message(
                    &format!(
                        "{result} · {} models · {} ms",
                        items.len(),
                        start.elapsed().as_millis()
                    ),
                    false,
                );
            },
        );
    }

    fn save(self: &Rc<Self>) {
        let model = self.slug.text().trim().to_owned();
        let settings = Settings {
            reasoning_effort: EFFORT
                .get(self.effort.selected() as usize)
                .map_or_else(|| selected(&self.effort), |s| s.to_string()),
            stt: STT[self.stt.selected() as usize].into(),
            speech: SPEECH[self.speech.selected() as usize].into(),
            audio_source: selected(&self.mic),
        };
        if self.page.visible_child_name().as_deref() == Some(TABS[2].0) {
            self.run(
                "Applying voice settings…",
                move || apply_voice(&settings),
                |ui, ()| {
                    ui.message("Saved and applied", false);
                    ui.poll();
                },
            );
            return;
        }
        let provider = if self.preset.selected() == 0 {
            None
        } else {
            let url = match endpoint(self.url.text().trim()) {
                Ok(url) => url,
                Err(e) => return self.message(&e.to_string(), true),
            };
            let max_tokens = self
                .saved
                .borrow()
                .as_ref()
                .filter(|p| p.endpoint == url)
                .and_then(|p| p.max_tokens);
            Some(Provider {
                endpoint: url,
                model: model.clone(),
                max_tokens,
                vision: self.vision.is_active(),
                keyring: self.keyring.is_active(),
                reasoning_effort: (settings.reasoning_effort != "default")
                    .then(|| settings.reasoning_effort.clone()),
            })
        };
        let path = self.path.clone();
        let key = self.key.text().trim().to_owned();
        self.run(
            "Applying settings…",
            move || {
                apply(&path, provider.as_ref(), &key, &model, &settings)?;
                Ok((provider, settings.reasoning_effort))
            },
            |ui, (provider, effort)| {
                if provider.is_none() {
                    ui.chat_effort.replace(effort);
                }
                ui.saved.replace(provider);
                ui.key.set_text("");
                ui.lookup();
                ui.message("Saved and applied", false);
                ui.poll();
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_filters_heartbeats_and_refreshes_on_connect_and_completion() {
        let mut cursor = Watch::default();
        let mut state = ControlState::idle(5);
        assert_eq!(cursor.observe(&state), Some((DaemonMode::Idle, true)));
        assert_eq!(cursor.observe(&state), None);
        state.active = true;
        state.phase = "listening".into();
        state.seq += 1;
        assert_eq!(cursor.observe(&state), Some((DaemonMode::Listening, false)));
        state.phase = "thinking".into();
        state.seq += 1;
        assert_eq!(cursor.observe(&state), Some((DaemonMode::Busy, false)));
        state.active = false;
        state.phase = "done".into();
        state.seq += 1;
        assert_eq!(cursor.observe(&state), Some((DaemonMode::Idle, true)));
        assert_eq!(
            cursor.observe(&ControlState::idle(9)),
            Some((DaemonMode::Idle, false))
        );
        assert_eq!(
            Watch::default().observe(&ControlState::idle(9)),
            Some((DaemonMode::Idle, true))
        );
    }
}
