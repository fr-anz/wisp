pub mod atspi;
pub mod desktop;
mod gnome;
mod niri;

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
pub fn capabilities() -> String {
    let desktop = Desktop::current();
    let tools: &[&str] = match desktop {
        Desktop::Niri => &["niri", "wtype", "gio"],
        Desktop::Gnome => &["busctl", "gio", "python3"],
    };
    let missing: Vec<_> = tools.iter().copied().filter(|name| !tool(name)).collect();
    let missing = if missing.is_empty() {
        "none".into()
    } else {
        missing.join(", ")
    };
    match desktop {
        Desktop::Niri => format!(
            "Desktop control\nNiri socket: {} · Missing tools: {missing}",
            if env::var_os("NIRI_SOCKET").is_some_and(|p| Path::new(&p)
                .metadata()
                .is_ok_and(|m| m.file_type().is_socket()))
            {
                "present"
            } else {
                "missing"
            },
        ),
        Desktop::Gnome => format!(
            "Desktop control\nGNOME Shell extension: {} · Screen and input: GNOME Remote Desktop portal · Missing tools: {missing}",
            if data_dirs().iter().any(|d| {
                d.join("gnome-shell/extensions/wisp@fr-anz.github.io/metadata.json")
                    .is_file()
            }) {
                "installed"
            } else {
                "missing (run `wisp gnome install`, then log out and back in)"
            },
        ),
    }
}
