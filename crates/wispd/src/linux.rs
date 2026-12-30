pub mod atspi;
pub mod desktop;
pub(crate) mod gnome;
mod hyprland;
mod kde;
mod niri;
mod sway;
#[cfg(test)]
mod tests;
#[cfg(test)]
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use desktop::Desktop;
use std::{
    env,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, time::timeout};

pub fn tool(name: &str) -> bool {
    env::split_paths(&env::var_os("PATH").unwrap_or_default()).any(|p| {
        p.join(name)
            .metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}
fn process(program: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    cmd
}
pub(crate) async fn query(program: &str, args: &[&str]) -> Result<String> {
    let out = timeout(Duration::from_secs(2), process(program, args).output())
        .await
        .with_context(|| format!("{program} timed out"))?
        .with_context(|| format!("Cannot run {program}"))?;
    ensure!(
        out.status.success(),
        "{program} query failed. Check the session or available devices."
    );
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}
pub(crate) fn application(name: &str) -> Result<&'static [&'static str]> {
    Ok(match name {
        "calculator" => &[
            "org.gnome.Calculator",
            "org.kde.kcalc",
            "galculator",
            "qalculate-gtk",
        ],
        "zen" | "zen browser" => &["app.zen_browser.zen", "zen", "zen-browser"],
        "firefox" => &["firefox", "org.mozilla.firefox"],
        "brave" => &["brave-browser", "brave-origin", "com.brave.Browser"],
        "spotify" => &["spotify", "com.spotify.Client"],
        "files" | "file manager" => &["org.gnome.Nautilus", "org.kde.dolphin", "thunar"],
        _ => bail!("Unsupported app. Try calculator, Zen, Firefox, Brave, Spotify or Files."),
    })
}
fn data_dirs() -> Vec<PathBuf> {
    let home = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share")));
    let paths = env::var_os("XDG_DATA_DIRS")
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let dirs: Vec<_> = home
        .into_iter()
        .chain(env::split_paths(&paths))
        .filter(|p| p.is_absolute())
        .collect();
    dirs
}
pub(crate) fn startup_wm_class(path: &str) -> Option<String> {
    let contents = std::fs::read_to_string(path).ok()?;
    let mut lines = contents.lines().map(str::trim);
    lines.find(|line| *line == "[Desktop Entry]")?;
    lines
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.split_once('='))
        .find(|(key, _)| key.trim() == "StartupWMClass")
        .map(|(_, value)| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

// Includes JSON framing, escaping and the truncation flag, not just display text.
const APP_LIST_BYTES: usize = 8192;
const APP_LIST_COUNT: usize = 256;
const APP_NAME_CHARS: usize = 64;

fn direction(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
}

pub(crate) fn desktop_id(id: &str) -> bool {
    crate::provider::safe(id, 255) && !id.contains('/') && !id.chars().any(direction)
}

fn app_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control() && !direction(*c) && !matches!(*c, '\u{2028}' | '\u{2029}'))
        .take(APP_NAME_CHARS)
        .collect()
}

fn entry_text(value: &str) -> String {
    let mut chars = value.chars();
    let mut text = String::with_capacity(value.len());
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('s') => text.push(' '),
                Some('n') => text.push('\n'),
                Some('t') => text.push('\t'),
                Some('r') => text.push('\r'),
                Some(c) => text.push(c),
                None => text.push('\\'),
            }
        } else {
            text.push(c);
        }
    }
    text
}

/// Unusual IDs are exact-only. Never interpret spaces or punctuation as arguments.
fn resolve_app(
    apps: Vec<App>,
    name: &str,
    aliases: &[&str],
    skip: fn(&str) -> bool,
) -> Result<(String, String)> {
    ensure!(desktop_id(name), "Invalid desktop ID");
    let id = name.strip_suffix(".desktop").unwrap_or(name);
    let legacy = name.len() <= 64
        && name.bytes().any(|c| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c));
    let exact = apps.iter().find(|app| app.id == name);
    let app = if legacy {
        exact
            .or_else(|| apps.iter().find(|app| app.id == id))
            .or_else(|| {
                aliases
                    .iter()
                    .find_map(|id| apps.iter().find(|app| app.id == *id))
            })
            .or_else(|| {
                apps.iter().find(|app| {
                    app.id.eq_ignore_ascii_case(id) || app.name.eq_ignore_ascii_case(id)
                })
            })
    } else {
        exact
    }
    .context("No installed desktop entry matches the requested app")?;
    ensure!(
        !skip(&app.id) && !skip(&app.name) && !skip(&app_name(&app.name)),
        crate::safe_message::SafeMessage::PASSWORD_MANAGER_BLOCKED
    );
    Ok((app.id.clone(), app.path.clone()))
}

pub(crate) fn desktop_launch(
    name: &str,
    aliases: &[&str],
    skip: fn(&str) -> bool,
) -> Result<(String, String)> {
    resolve_app(menu_apps(&data_dirs()), name, aliases, skip)
}

/// A task snapshot: stateless providers need it on every request.
pub(crate) fn installed_apps(skip: fn(&str) -> bool) -> String {
    app_list(menu_apps(&data_dirs()), skip)
}

fn app_list(mut apps: Vec<App>, skip: fn(&str) -> bool) -> String {
    apps.retain(|app| !skip(&app.id) && !skip(&app.name) && !skip(&app_name(&app.name)));
    // Stable ID order makes both truncation and provider request prefixes predictable.
    apps.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    let mut list = String::from("{\"apps\":[");
    let mut truncated = false;
    for (count, app) in apps.into_iter().enumerate() {
        let item = serde_json::to_string(&[app.id, app_name(&app.name)])
            .expect("app IDs and names serialize as JSON strings");
        if count == APP_LIST_COUNT
            || list.len() + usize::from(count > 0) + item.len() + "],\"truncated\":false}".len()
                > APP_LIST_BYTES
        {
            truncated = true;
            break;
        }
        if count > 0 {
            list.push(',');
        }
        list.push_str(&item);
    }
    list.push_str(if truncated {
        "],\"truncated\":true}"
    } else {
        "],\"truncated\":false}"
    });
    list
}

struct App {
    id: String,
    path: String,
    name: String,
    /// Words of the ID and name, which identify the app.
    title: Vec<String>,
    /// Words that only describe it.
    about: Vec<String>,
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn desktop_entries(dir: &std::path::Path, prefix: &str, files: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            desktop_entries(&path, &format!("{prefix}{name}-"), files);
        } else if let Some(stem) = name.strip_suffix(".desktop")
            && path.is_file()
        {
            files.push((format!("{prefix}{stem}"), path));
        }
    }
}

fn executable(program: &str, paths: &[PathBuf]) -> bool {
    let runnable = |path: PathBuf| {
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let path = PathBuf::from(program);
    if path.is_absolute() {
        runnable(path)
    } else {
        !program.contains('/') && paths.iter().any(|dir| runnable(dir.join(program)))
    }
}

/// Apps shown in menus. An entry in an earlier directory hides later ones with its ID.
fn menu_apps(dirs: &[PathBuf]) -> Vec<App> {
    let desktop = env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let paths: Vec<_> = env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect();
    menu_apps_with(dirs, &desktop, &paths)
}

fn menu_apps_with(dirs: &[PathBuf], desktop: &str, paths: &[PathBuf]) -> Vec<App> {
    let mut seen = std::collections::HashSet::new();
    let mut apps = Vec::new();
    for dir in dirs {
        let mut files = Vec::new();
        desktop_entries(&dir.join("applications"), "", &mut files);
        // Resolve collisions between a nested ID and a literal hyphenated filename.
        files.sort_unstable();
        for (id, path) in files {
            if !seen.insert(id.clone()) || !desktop_id(&id) {
                continue;
            }
            let (Some(file), Ok(contents)) = (path.to_str(), std::fs::read_to_string(&path)) else {
                continue;
            };
            let fields: std::collections::HashMap<_, _> = contents
                .lines()
                .map(str::trim)
                .skip_while(|line| *line != "[Desktop Entry]")
                .skip(1)
                .take_while(|line| !line.starts_with('['))
                .filter_map(|line| line.split_once('='))
                .map(|(key, value)| (key.trim(), value.trim()))
                .collect();
            let field = |key| fields.get(key).copied().unwrap_or_default();
            let on_desktop = |value: &str| {
                value
                    .split(';')
                    .filter(|s| !s.is_empty())
                    .any(|name| desktop.split(':').any(|current| name == current))
            };
            if field("Type") != "Application"
                || field("Name").is_empty()
                || field("NoDisplay") == "true"
                || field("Hidden") == "true"
                || (fields.contains_key("OnlyShowIn") && !on_desktop(field("OnlyShowIn")))
                || on_desktop(field("NotShowIn"))
                || (!field("TryExec").is_empty()
                    && !executable(&entry_text(field("TryExec")), paths))
            {
                continue;
            }
            let name = entry_text(field("Name"));
            let mut title = words(&id);
            title.extend(words(&name));
            let mut about = words(field("GenericName"));
            about.extend(words(field("Keywords")));
            apps.push(App {
                id,
                path: file.into(),
                name,
                title,
                about,
            });
        }
    }
    apps
}

/// The one app whose ID and name contain every word of `query`, or an error naming close ones.
fn similar(apps: Vec<App>, query: &str) -> Result<(String, String)> {
    let wanted = words(query);
    let full = |app: &App| wanted.iter().all(|word| app.title.contains(word));
    let mut found = apps.iter().filter(|app| !wanted.is_empty() && full(app));
    if let (Some(app), None) = (found.next(), found.next()) {
        return Ok((app.id.clone(), app.path.clone()));
    }
    let close = |a: &str, b: &str| {
        a == b || a.chars().zip(b.chars()).take_while(|(a, b)| a == b).count() >= 4
    };
    let score = |app: &App| {
        wanted
            .iter()
            .filter(|word| app.title.iter().chain(&app.about).any(|w| close(word, w)))
            .count()
    };
    let mut ranked: Vec<_> = apps
        .iter()
        .map(|app| (score(app), app))
        .filter(|(score, _)| *score > 0)
        .collect();
    ranked.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.name.cmp(&y.name)));
    ensure!(!ranked.is_empty(), "No installed app matches {query}");
    let names: Vec<_> = ranked
        .iter()
        .take(5)
        .map(|(_, app)| format!("{} ({})", app_name(&app.name), app.id))
        .collect();
    bail!(
        "No single installed app matches {query}. Similar apps, with the ID to launch in brackets: {}",
        names.join(", ")
    )
}

/// `skip` hides apps that Wisp must never open or name.
pub(crate) fn desktop_similar(name: &str, skip: fn(&str) -> bool) -> Result<(String, String)> {
    let mut apps = menu_apps(&data_dirs());
    apps.retain(|app| !skip(&app.id) && !skip(&app.name) && !skip(&app_name(&app.name)));
    similar(apps, name)
}
pub(crate) fn desktop_file(ids: &[&str]) -> Result<(String, String)> {
    let dirs = data_dirs();
    for id in ids {
        for dir in &dirs {
            let path = dir.join("applications").join(format!("{id}.desktop"));
            if path.is_file() {
                return Ok((
                    id.to_string(),
                    path.to_str().context("Invalid desktop path")?.into(),
                ));
            }
        }
    }
    bail!(
        "No supported installed desktop entry found for {}",
        ids.join(", ")
    )
}

pub(crate) fn audio_status() -> (bool, &'static str) {
    let backend = wisp_audio::probe_backend();
    if backend.pipewire_library {
        (true, "native audio (PipeWire, device access untested)")
    } else if backend.pulseaudio_fallback {
        (
            true,
            "native audio (PulseAudio fallback, device access untested)",
        )
    } else {
        (
            false,
            "native audio unavailable (no PipeWire library or PulseAudio socket)",
        )
    }
}

pub fn capability_map() -> wisp_protocol::CapabilityMap {
    capabilities(Desktop::current())
}

fn capabilities(desktop: Desktop) -> wisp_protocol::CapabilityMap {
    use wisp_protocol::{CapabilityItem, CapabilityMap, CapabilityState::*};
    let tools: &[&str] = match desktop {
        Desktop::Niri => &["niri", "gio"],
        Desktop::Unknown => &[],
        _ => &["gio"],
    };
    let missing: Vec<_> = tools.iter().copied().filter(|name| !tool(name)).collect();
    let missing = if missing.is_empty() {
        "none".into()
    } else {
        missing.join(", ")
    };
    let mut items = Vec::new();
    let mut item = |name: &str, state, detail: &str| {
        items.push(CapabilityItem {
            name: name.into(),
            state,
            detail: detail.into(),
        })
    };
    let available = |ok| if ok { Available } else { Unavailable };
    // Static probes cannot confirm portal consent or compositor protocols.
    let unverified = |ok| if ok { Degraded } else { Unavailable };
    let summary = if desktop.uses_wlr_protocols() {
        let path = match desktop {
            Desktop::Niri => env::var_os("NIRI_SOCKET").map(PathBuf::from),
            Desktop::Hyprland => hyprland::socket().ok(),
            Desktop::Sway => sway::socket().ok(),
            _ => None,
        };
        let socket = path.is_some_and(|p| p.metadata().is_ok_and(|m| m.file_type().is_socket()));
        let status = if socket { "present" } else { "missing" };
        item("desktop_ipc", available(socket), status);
        let wayland = env::var_os("WAYLAND_DISPLAY").is_some();
        item(
            "capture",
            unverified(wayland),
            "Wayland screencopy protocol untested",
        );
        item(
            "virtual_input",
            unverified(wayland),
            "Native Wayland zwp_virtual_keyboard_v1 and zwlr_virtual_pointer_v1 untested",
        );
        format!(
            "Desktop control\n{} socket: {status} · Missing tools: {missing}",
            desktop.name()
        )
    } else if desktop.uses_portal() {
        let (key, label, installed, instructions) = if desktop == Desktop::Kde {
            ("kwin_script", "KWin script", kde::installed(), kde::INSTALL)
        } else {
            (
                "gnome_extension",
                "GNOME Shell extension",
                data_dirs().iter().any(|d| {
                    d.join("gnome-shell/extensions/wisp@fr-anz.github.io/metadata.json")
                        .is_file()
                }),
                "Run `wisp gnome install`, then log out and back in.",
            )
        };
        let status = if installed {
            "installed".into()
        } else {
            format!("missing or outdated. {instructions}")
        };
        item(key, available(installed), &status);
        let portal = env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some();
        item(
            "capture",
            unverified(portal),
            "Remote Desktop portal and PipeWire untested",
        );
        item(
            "virtual_input",
            unverified(portal),
            "Native Remote Desktop portal input (EIS or Notify*) untested",
        );
        format!(
            "Desktop control\n{label}: {status} · Screen and input: Remote Desktop portal · Missing tools: {missing}"
        )
    } else {
        for name in ["desktop_ipc", "capture", "virtual_input"] {
            item(name, Unavailable, Desktop::UNSUPPORTED);
        }
        Desktop::UNSUPPORTED.to_owned()
    };
    item(
        "accessibility",
        Degraded,
        "Native Rust AT-SPI worker. Run wisp doctor to check the at-spi2-core bus.",
    );
    let (playback, detail) = audio_status();
    item("audio_capture", available(playback), detail);
    item("audio_playback", available(playback), detail);
    let tts = tool("espeak-ng")
        || tool("spd-say")
        || (tool("piper") && env::var_os("WISP_PIPER_MODEL").is_some());
    item(
        "speech",
        if !playback {
            Unavailable
        } else if tts {
            Available
        } else {
            Degraded
        },
        "Fixed prompts use native audio. Spoken text needs a synthesizer.",
    );
    CapabilityMap {
        desktop: desktop.name().into(),
        summary: format!("{summary}\nAudio: {detail}"),
        items,
    }
}

#[test]
fn unknown_desktop_disables_control_and_keeps_audio_diagnostics() {
    let map = capabilities(Desktop::Unknown);
    assert_eq!(map.desktop, "unknown");
    assert!(map.summary.contains(Desktop::UNSUPPORTED));
    for key in ["desktop_ipc", "capture", "virtual_input"] {
        let item = map.items.iter().find(|item| item.name == key).unwrap();
        assert_eq!(item.state, wisp_protocol::CapabilityState::Unavailable);
    }
    assert!(map.items.iter().any(|item| item.name == "audio_capture"));
}
