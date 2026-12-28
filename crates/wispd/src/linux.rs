pub mod atspi;
pub mod desktop;
pub(crate) mod gnome;
mod niri;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail, ensure};
use desktop::Desktop;
use std::{
    env,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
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
pub async fn focus_id() -> Option<u64> {
    desktop::focus_id().await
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
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share")));
    let paths =
        env::var_os("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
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

pub(crate) fn desktop_named(name: &str) -> Result<(String, String)> {
    for dir in data_dirs() {
        let Ok(entries) = std::fs::read_dir(dir.join("applications")) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "desktop") || !path.is_file() {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if id.eq_ignore_ascii_case(name)
                || std::fs::read_to_string(&path).is_ok_and(|s| {
                    s.lines()
                        .find_map(|l| l.strip_prefix("Name="))
                        .is_some_and(|n| n.eq_ignore_ascii_case(name))
                })
            {
                return Ok((
                    id.into(),
                    path.to_str().context("Invalid desktop path")?.into(),
                ));
            }
        }
    }
    bail!("No installed desktop entry for {name}")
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

/// Apps shown in menus. An entry in an earlier directory hides later ones with its ID.
fn menu_apps(dirs: &[PathBuf]) -> Vec<App> {
    let mut seen = std::collections::HashSet::new();
    let mut apps = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir.join("applications")) else {
            continue;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            let (Some(id), Some(file)) = (path.file_stem().and_then(|s| s.to_str()), path.to_str())
            else {
                continue;
            };
            if path.extension().is_none_or(|e| e != "desktop") || !seen.insert(id.to_owned()) {
                continue;
            }
            let Ok(contents) = std::fs::read_to_string(&path) else {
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
            if field("Name").is_empty() || field("NoDisplay") == "true" || field("Hidden") == "true"
            {
                continue;
            }
            let mut title = words(id);
            title.extend(words(field("Name")));
            let mut about = words(field("GenericName"));
            about.extend(words(field("Keywords")));
            apps.push(App {
                id: id.into(),
                path: file.into(),
                name: field("Name")
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(40)
                    .collect(),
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
        .map(|(_, app)| format!("{} ({})", app.name, app.id))
        .collect();
    bail!(
        "No single installed app matches {query}. Similar apps, with the ID to launch in brackets: {}",
        names.join(", ")
    )
}

/// `skip` hides apps that Wisp must never open or name.
pub(crate) fn desktop_similar(name: &str, skip: fn(&str) -> bool) -> Result<(String, String)> {
    let mut apps = menu_apps(&data_dirs());
    apps.retain(|app| !skip(&app.id) && !skip(&app.name));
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
    use wisp_protocol::{CapabilityItem, CapabilityMap, CapabilityState::*};
    let desktop = Desktop::current();
    let tools: &[&str] = match desktop {
        Desktop::Niri => &["niri", "gio"],
        Desktop::Gnome => &["gio"],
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
    let (desktop, summary) = match desktop {
        Desktop::Niri => {
            let socket = env::var_os("NIRI_SOCKET").is_some_and(|p| {
                Path::new(&p)
                    .metadata()
                    .is_ok_and(|m| m.file_type().is_socket())
            });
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
            (
                "niri",
                format!("Desktop control\nNiri socket: {status} · Missing tools: {missing}"),
            )
        }
        Desktop::Gnome => {
            let installed = data_dirs().iter().any(|d| {
                d.join("gnome-shell/extensions/wisp@fr-anz.github.io/metadata.json")
                    .is_file()
            });
            let status = if installed {
                "installed"
            } else {
                "missing (run `wisp gnome install`, then log out and back in)"
            };
            item("gnome_extension", available(installed), status);
            let portal = env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some();
            item(
                "capture",
                unverified(portal),
                "GNOME Remote Desktop portal and PipeWire untested",
            );
            item(
                "virtual_input",
                unverified(portal),
                "Native GNOME Remote Desktop portal input (EIS or Notify*) untested",
            );
            (
                "gnome",
                format!(
                    "Desktop control\nGNOME Shell extension: {status} · Screen and input: GNOME Remote Desktop portal · Missing tools: {missing}"
                ),
            )
        }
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
        desktop: desktop.into(),
        summary: format!("{summary}\nAudio: {detail}"),
        items,
    }
}
