use crate::{
    backend::{self, LiveMode},
    button, system,
};
use adw::prelude::*;
use gtk::{
    Orientation::{Horizontal, Vertical},
    gio, glib,
};
use std::{cell::Cell, rc::Rc};
use wisp_protocol::{Command, ControlState, DEFAULT_MASCOT_COLOR, ProviderKind, StatusSnapshot};

pub const TABS: [(&str, &str); 4] = [
    ("Control", "go-home-symbolic"),
    ("Provider & Models", "network-server-symbolic"),
    ("Voice & Audio", "audio-input-microphone-symbolic"),
    ("Shortcuts & System", "input-keyboard-symbolic"),
];

pub fn label(text: &str, class: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.)
        .css_classes([class])
        .build()
}
pub fn page(stack: &gtk::Stack, name: &str) -> gtk::Box {
    let content = gtk::Box::new(Vertical, 20);
    content.add_css_class("page");
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&content)
        .build();
    stack.add_named(&scroll, Some(name));
    content
}

pub fn rail(status: &gtk::Label, nav: &gtk::ListBox) -> gtk::Box {
    let rail = gtk::Box::new(Vertical, 20);
    rail.add_css_class("rail");
    rail.set_width_request(196);
    let brand = gtk::Box::new(Horizontal, 8);
    brand.add_css_class("brand");
    let bytes = glib::Bytes::from_static(include_bytes!("../../../assets/wisp.svg"));
    let texture = gtk::gdk::Texture::from_bytes(&bytes).expect("Wisp icon");
    let mark = gtk::Image::from_paintable(Some(&texture));
    mark.set_pixel_size(40);
    brand.append(&mark);
    // Rendered at twice its shown size, so it is sharp at 100% and 200% scale.
    let svg = glib::Bytes::from_static(include_bytes!("../../../assets/brand/wordmark-dark.svg"));
    let pixels = gtk::gdk_pixbuf::Pixbuf::from_stream_at_scale(
        &gio::MemoryInputStream::from_bytes(&svg),
        100,
        -1,
        true,
        gio::Cancellable::NONE,
    )
    .expect("Wisp wordmark");
    let (width, height) = (pixels.width() as f32 / 2., pixels.height() as f32 / 2.);
    let half = gtk::Snapshot::new();
    half.append_texture(
        &gtk::gdk::Texture::for_pixbuf(&pixels),
        &gtk::graphene::Rect::new(0., 0., width, height),
    );
    let title = gtk::Picture::new();
    title.set_paintable(
        half.to_paintable(Some(&gtk::graphene::Size::new(width, height)))
            .as_ref(),
    );
    title.set_content_fit(gtk::ContentFit::ScaleDown);
    title.set_halign(gtk::Align::Start);
    title.set_alternative_text(Some("Wisp"));
    let wordmark = gtk::Box::new(Vertical, 2);
    wordmark.append(&title);
    wordmark.append(status);
    brand.append(&wordmark);
    rail.append(&gtk::WindowHandle::builder().child(&brand).build());
    nav.add_css_class("nav");
    nav.set_selection_mode(gtk::SelectionMode::Browse);
    for (title, icon) in TABS {
        let row = gtk::Box::new(Horizontal, 10);
        row.append(&gtk::Image::from_icon_name(icon));
        row.append(&label(title, "tab"));
        nav.append(&row);
    }
    rail.append(nav);
    rail
}

pub fn section(
    parent: &gtk::Box,
    title: &str,
    action: Option<&gtk::Button>,
) -> adw::PreferencesGroup {
    let block = gtk::Box::new(Vertical, 8);
    let header = gtk::Box::new(Horizontal, 8);
    let caption = label(title, "heading");
    caption.set_hexpand(true);
    header.append(&caption);
    if let Some(action) = action {
        header.append(action);
    }
    block.append(&header);
    let group = adw::PreferencesGroup::new();
    block.append(&group);
    parent.append(&block);
    group
}

fn action(title: &str, icon: &str) -> gtk::Button {
    let b = button(title);
    b.set_child(Some(
        &adw::ButtonContent::builder()
            .label(title)
            .icon_name(icon)
            .build(),
    ));
    b
}

fn execute(
    button: &gtk::Button,
    result: &gtk::Label,
    job: impl FnOnce() -> anyhow::Result<String> + Send + 'static,
) {
    let b = button.clone();
    b.set_sensitive(false);
    let result = result.clone();
    result.set_visible(true);
    result.set_label("Working…");
    glib::spawn_future_local(async move {
        let text = gio::spawn_blocking(job)
            .await
            .unwrap()
            .unwrap_or_else(|e| e.to_string());
        let excerpt = text.chars().take(240).collect::<String>();
        result.set_label(if excerpt.is_empty() { "Done" } else { &excerpt });
        result.set_lines(3);
        result.set_ellipsize(gtk::pango::EllipsizeMode::End);
        b.set_sensitive(true);
    });
}

fn confirm_live(button: &gtk::Button, feedback: &gtk::Label) {
    let button = button.clone();
    let feedback = feedback.clone();
    button.set_sensitive(false);
    glib::spawn_future_local(async move {
        let path = glib::user_config_dir().join("wisp/live.toml");
        let preview = gio::spawn_blocking(move || LiveMode::read(&path))
            .await
            .unwrap();
        let mode = match preview {
            Ok(mode) => mode,
            Err(error) => {
                feedback.set_label(&error.to_string());
                feedback.set_visible(true);
                button.set_sensitive(true);
                return;
            }
        };
        let (title, body) = match &mode {
            LiveMode::Local => (
                "Start local Live?",
                "Wisp transcribes microphone audio on this device. Desktop tasks can send text and screenshots to your configured vision provider.\n\nSay “stop” while listening or press Stop to end.".to_owned(),
            ),
            LiveMode::Duplex(origin) => (
                "Start Gemini Live?",
                format!("Duplex mode streams microphone audio and desktop images to {origin}.\n\nPress Stop to end sharing. Saying “stop” won’t reliably end the stream."),
            ),
        };
        let dialog = adw::AlertDialog::new(Some(title), Some(&body));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("start", "Start Live");
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        if dialog.choose_future(Some(&button)).await == "start" {
            execute(&button, &feedback, move || mode.start());
        } else {
            button.set_sensitive(true);
        }
    });
}

pub struct Control {
    pub values: [gtk::Label; 5],
    daemon: gtk::Button,
    connected: Rc<Cell<bool>>,
    feedback: gtk::Label,
}

/// Pick the HUD mascot color. The overlay updates as soon as it is saved.
fn mascot(feedback: &gtk::Label) -> adw::ActionRow {
    let dialog = gtk::ColorDialog::builder()
        .title("Mascot color")
        .with_alpha(false)
        .build();
    let picker = gtk::ColorDialogButton::new(Some(dialog));
    picker.set_valign(gtk::Align::Center);
    if let Some(rgba) = backend::mascot_color(None)
        .ok()
        .and_then(|c| c.parse().ok())
    {
        picker.set_rgba(&rgba);
    }
    let reset = button("Reset");
    picker.connect_rgba_notify(glib::clone!(
        #[weak]
        feedback,
        #[weak]
        reset,
        move |picker| {
            let c = picker.rgba();
            let [r, g, b] = [c.red(), c.green(), c.blue()].map(|v| (v * 255.).round() as u8);
            execute(&reset, &feedback, move || {
                backend::mascot_color(Some(&format!("{r:02x}{g:02x}{b:02x}")))
                    .map(|c| format!("Mascot color {c}"))
            });
        }
    ));
    reset.connect_clicked(glib::clone!(
        #[weak]
        picker,
        move |_| picker.set_rgba(&DEFAULT_MASCOT_COLOR.parse().expect("default color"))
    ));
    let row = adw::ActionRow::builder().title("Mascot color").build();
    row.add_suffix(&picker);
    row.add_suffix(&reset);
    row
}

impl Control {
    pub fn new(parent: &gtk::Box) -> Self {
        let block = gtk::Box::new(Vertical, 12);
        let card = gtk::Grid::builder()
            .column_homogeneous(true)
            .column_spacing(16)
            .row_spacing(16)
            .build();
        card.add_css_class("summary");
        let values = ["ChatGPT", "—", "default", "auto", "default"].map(|s| {
            let l = label(s, "value");
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            l.set_width_chars(3);
            l
        });
        for (value, (title, col, row, span)) in values.iter().zip([
            ("Provider", 0, 0, 1),
            ("Model", 1, 0, 1),
            ("Effort", 2, 0, 1),
            ("Speech-to-text", 0, 2, 1),
            ("Microphone", 1, 2, 2),
        ]) {
            let cell = gtk::Box::new(Vertical, 4);
            cell.append(&label(title, "caption"));
            cell.append(value);
            card.attach(&cell, col, row, span, 1);
        }
        card.attach(&gtk::Separator::new(Horizontal), 0, 1, 3, 1);
        block.append(&card);
        let actions = gtk::Box::new(Horizontal, 8);
        let feedback = label("", "feedback");
        feedback.set_wrap(true);
        feedback.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        feedback.set_visible(false);
        let live = action("Start Live", "media-playback-start-symbolic");
        live.set_hexpand(true);
        live.add_css_class("primary");
        let result = feedback.clone();
        live.connect_clicked(move |b| confirm_live(b, &result));
        actions.append(&live);
        for (title, icon, cmd) in [
            (
                "Push-to-Talk",
                "audio-input-microphone-symbolic",
                Command::Ptt,
            ),
            ("Stop", "media-playback-stop-symbolic", Command::Stop),
        ] {
            let b = action(title, icon);
            b.set_hexpand(true);
            let result = feedback.clone();
            b.connect_clicked(move |b| {
                let command = cmd.clone();
                execute(b, &result, move || backend::send(command))
            });
            actions.append(&b);
        }
        block.append(&actions);
        parent.append(&block);

        let command = gtk::Box::new(Vertical, 8);
        command.append(&label("Run command", "heading"));
        let row = gtk::Box::new(Horizontal, 8);
        let input = gtk::Entry::builder()
            .placeholder_text("Ask Wisp to do something on your desktop…")
            .hexpand(true)
            .build();
        let run = button("Run");
        run.add_css_class("primary");
        let result = feedback.clone();
        run.connect_clicked(glib::clone!(
            #[weak]
            input,
            move |b| {
                let goal = input.text().trim().to_owned();
                if !goal.is_empty() {
                    execute(b, &result, move || backend::send(Command::Drive { goal }));
                }
            }
        ));
        input.connect_activate(glib::clone!(
            #[weak]
            run,
            move |_| if run.is_sensitive() {
                run.emit_clicked()
            }
        ));
        row.append(&input);
        row.append(&run);
        command.append(&row);
        let hint = label(
            "Commands share desktop images with the provider and run immediately.",
            "caption",
        );
        hint.set_wrap(true);
        command.append(&hint);
        command.append(&feedback);
        parent.append(&command);
        let services = section(parent, "System", None);
        let daemon = button("Start Daemon");
        let connected = Rc::new(Cell::new(false));
        daemon.connect_clicked(glib::clone!(
            #[weak]
            feedback,
            #[strong]
            connected,
            move |b| {
                let restart = connected.get();
                execute(b, &feedback, move || system::daemon(restart))
            }
        ));
        let mascot = mascot(&feedback);
        let hud = button("Launch / Reload");
        let result = feedback.clone();
        hud.connect_clicked(move |b| execute(b, &result, || system::hud(true)));
        for (title, b) in [("Wisp daemon", &daemon), ("Desktop HUD", &hud)] {
            let row = adw::ActionRow::builder().title(title).build();
            row.add_suffix(b);
            services.add(&row);
        }
        services.add(&mascot);
        Self {
            values,
            daemon,
            connected,
            feedback,
        }
    }

    pub fn problem(&self, text: &str) {
        let text: String = text.chars().take(240).collect();
        self.feedback.set_label(&text);
        self.feedback.set_visible(true);
    }

    pub fn set_connected(&self, connected: bool) {
        self.connected.set(connected);
        self.daemon
            .set_label(if connected { "Restart" } else { "Start Daemon" });
    }

    pub fn update(&self, snap: &StatusSnapshot) {
        for (label, value) in self.values.iter().zip(format_summary(snap)) {
            if let Some(value) = value {
                label.set_label(&value);
                label.set_tooltip_text(Some(&value));
            }
        }
    }

    pub fn apply_control_state(&self, state: &ControlState) {
        if let Some(text) = control_feedback(state) {
            self.problem(&text);
        }
    }
}

fn control_feedback(state: &ControlState) -> Option<String> {
    if !state.active && !matches!(state.phase.as_str(), "done" | "error") {
        return None;
    }
    let detail = if state.reply.is_empty() {
        &state.action
    } else {
        &state.reply
    };
    Some(if detail.is_empty() {
        state.phase.clone()
    } else {
        format!("{} · {detail}", state.phase)
    })
}

// None preserves the previous label while the provider lock is held.
fn format_summary(snap: &StatusSnapshot) -> [Option<String>; 5] {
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
        ProviderKind::ChatGpt if !p.signed_in => "Signed out",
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
    let available = !p.busy && p.kind != ProviderKind::Busy;
    [
        available.then(|| provider.into()),
        available.then(|| model.into()),
        available.then(|| p.effort.clone()),
        Some(stt.into()),
        Some(mic),
    ]
}

const BINDS: &str = r#"Mod+Space repeat=false { spawn "wisp" "ptt"; }
Mod+Shift+Space repeat=false { spawn "wisp" "talk"; }
Mod+Alt+Space repeat=false { spawn "wisp" "live"; }
F8 repeat=false { spawn "wisp" "stop"; }"#;

/// A heading with a Copy button over selectable code.
fn snippet(parent: &gtk::Box, title: &str, text: &'static str, description: &str) {
    let copy = button("Copy");
    copy.connect_clicked(move |b| {
        b.clipboard().set_text(text);
        b.set_label("Copied");
        glib::timeout_add_local_once(
            std::time::Duration::from_secs(2),
            glib::clone!(
                #[weak]
                b,
                move || b.set_label("Copy")
            ),
        );
    });
    let group = section(parent, title, Some(&copy));
    let code = label(text, "code");
    code.set_selectable(true);
    let scroll = gtk::ScrolledWindow::builder()
        .child(&code)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .build();
    group.add(&scroll);
    group.set_description(Some(description));
}

pub fn shortcuts(parent: &gtk::Box) {
    if std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| desktop.contains("GNOME")) {
        snippet(
            parent,
            "GNOME setup",
            "wisp gnome install",
            "Run once in a terminal. It installs the Wisp Shell extension, turns on toolkit accessibility and binds F8 to wisp stop, unless F8 already has a custom shortcut. Then log out and back in once.",
        );
    } else {
        snippet(
            parent,
            "Niri shortcuts",
            BINDS,
            "Paste into the binds block in ~/.config/niri/config.kdl.",
        );
    }
    let startup = section(parent, "Startup", None);
    let toggle = adw::SwitchRow::builder()
        .title("Start Wisp on login")
        .subtitle("Run the daemon in the background")
        .build();
    startup.add(&toggle);
    let path = glib::user_config_dir().join("autostart/wisp.desktop");
    match system::enabled(&path) {
        Ok(active) => toggle.set_active(active),
        Err(e) => {
            toggle.set_subtitle(&e.to_string());
            toggle.set_sensitive(false);
            return;
        }
    }
    toggle.connect_active_notify(move |row| {
        if row.is_sensitive()
            && let Err(e) = system::autostart(&path, row.is_active())
        {
            row.set_sensitive(false);
            row.set_active(!row.is_active());
            row.set_subtitle(&e.to_string());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> StatusSnapshot {
        serde_json::from_value(serde_json::json!({
            "version":wisp_protocol::VERSION,"build_id":"test","mode":"idle",
            "provider":{"kind":"chat_gpt","label":"ChatGPT","endpoint":null,"model":"demo","effort":"low","signed_in":true,"plan_use_disabled":false,"busy":false,"summary":""},
            "stt":{"preference":"auto","active":"parakeet","parakeet_available":true,"whisper_available":false,"summary":""},
            "microphone":{"current":"usb","env_override":true},
            "speech":{"mode":"off","summary":""},
            "capabilities":{"desktop":"test","summary":"","items":[]}
        })).unwrap()
    }

    #[test]
    fn summary_tracks_account_and_voice_without_display_text_parsing() {
        let mut snap = snapshot();
        assert_eq!(
            format_summary(&snap),
            [
                "ChatGPT",
                "demo",
                "low",
                "Parakeet",
                "usb (WISP_AUDIO_SOURCE)"
            ]
            .map(|s| Some(s.into()))
        );
        assert!(backend::chat_signed_in(&snap.provider));
        snap.provider.plan_use_disabled = true;
        assert!(!backend::chat_signed_in(&snap.provider));
        snap.provider.plan_use_disabled = false;
        snap.provider.signed_in = false;
        assert!(!backend::chat_signed_in(&snap.provider));
        assert_eq!(format_summary(&snap)[1].as_deref(), Some("Signed out"));
        snap.provider.busy = true;
        snap.stt.active = Some("whisper".into());
        snap.microphone.env_override = false;
        assert_eq!(
            format_summary(&snap),
            [None, None, None, Some("Whisper".into()), Some("usb".into())]
        );
    }

    #[test]
    fn summary_uses_known_endpoint_or_provider_label() {
        let mut snap = snapshot();
        snap.provider.kind = ProviderKind::ChatCompletions;
        snap.provider.label = "Custom".into();
        snap.provider.endpoint = Some(backend::PRESETS[1].1.into());
        snap.stt.active = None;
        assert!(!backend::chat_signed_in(&snap.provider));
        assert_eq!(format_summary(&snap)[0].as_deref(), Some("SubQ AI"));
        assert_eq!(format_summary(&snap)[3].as_deref(), Some("Unavailable"));
        snap.provider.endpoint = None;
        assert_eq!(format_summary(&snap)[0].as_deref(), Some("Custom"));
    }

    #[test]
    fn feedback_keeps_terminal_reply_when_idle_follows() {
        let mut state = ControlState::idle(1);
        assert_eq!(control_feedback(&state), None);
        state.active = true;
        state.phase = "acting".into();
        state.action = "click".into();
        assert_eq!(control_feedback(&state).as_deref(), Some("acting · click"));
        state.active = false;
        for phase in ["done", "error"] {
            state.phase = phase.into();
            state.reply = "result".into();
            assert_eq!(control_feedback(&state), Some(format!("{phase} · result")));
        }
    }
}
