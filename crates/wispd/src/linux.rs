use crate::{
    action::{Action, Operation, Plan},
    engine::{Desktop, Permit},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    env,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    time::timeout,
};

pub struct Linux;
#[derive(Deserialize, PartialEq)]
struct Window {
    pid: Option<u32>,
    id: u64,
    app_id: Option<String>,
    workspace_id: u64,
}
#[derive(Deserialize)]
struct Workspace {
    id: u64,
    idx: u8,
    output: Option<String>,
}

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
    focused().await.ok().map(|w| w.id)
}
async fn focused() -> Result<Window> {
    let data = query("niri", &["msg", "-j", "focused-window"]).await?;
    serde_json::from_str::<Option<Window>>(&data)?.context("No focused window")
}
pub async fn page() -> Result<crate::engine::screen::Page> {
    let win = focused().await?;
    let app = win.app_id.as_deref().context("Missing app identity")?;
    ensure!(browser(app), "Focus a supported browser page");
    let pid = win.pid.context("Missing browser process ID")?;
    let data=query("/usr/bin/python3",&["-I","-c",include_str!("read_page.py"),&pid.to_string()]).await
        .context("Cannot inspect page. Focus the document outside editable fields and check AT-SPI and python-gobject.")?;
    ensure!(win == focused().await?, "Focus changed during observation");
    crate::engine::screen::Page::parse(win.id, pid, app, &data)
}

async fn destination(from: u64, index: u8) -> Result<u64> {
    let data = query("niri", &["msg", "-j", "workspaces"]).await?;
    let workspaces: Vec<Workspace> = serde_json::from_str(&data)?;
    let current = workspaces
        .iter()
        .find(|ws| ws.id == from)
        .context("Workspace changed")?;
    let dest = workspaces
        .iter()
        .find(|ws| ws.output == current.output && ws.idx == index)
        .context("No such workspace on the focused output")?;
    ensure!(dest.id != from, "Already on that workspace");
    Ok(dest.id)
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
fn browser(app: &str) -> bool {
    matches!(
        app,
        "zen"
            | "app.zen_browser.zen"
            | "zen-browser"
            | "firefox"
            | "org.mozilla.firefox"
            | "brave-browser"
            | "brave-origin"
            | "com.brave.Browser"
            | "chromium"
            | "google-chrome"
    )
}
pub(crate) fn safe_window(app: &str) -> bool {
    browser(app)
        || matches!(
            app,
            "org.gnome.Nautilus"
                | "org.kde.dolphin"
                | "thunar"
                | "Thunar"
                | "org.gnome.Calculator"
                | "org.kde.kcalc"
                | "galculator"
                | "qalculate-gtk"
                | "spotify"
                | "Spotify"
                | "com.spotify.Client"
        )
}

async fn launch(action: &Action) -> Result<Plan> {
    ensure!(tool("gio"), "gio is unavailable");
    let (id, desktop, directory, description, cap) = match action {
        Action::Downloads => {
            let directory = query("xdg-user-dir", &["DOWNLOAD"]).await?;
            let path = Path::new(&directory);
            ensure!(
                path.is_absolute()
                    && path.is_dir()
                    && !directory.chars().any(char::is_control)
                    && env::var_os("HOME").is_none_or(|h| Path::new(&h) != path),
                "Downloads directory is unavailable or disabled"
            );
            let handler = query("xdg-mime", &["query", "default", "inode/directory"]).await?;
            let id = handler
                .strip_suffix(".desktop")
                .context("No file manager configured")?;
            ensure!(
                application("files")?.contains(&id),
                "Unsupported directory handler"
            );
            let (id, desktop) = desktop_file(&[id])?;
            let label = format!("Open {directory} with {id}");
            (id, desktop, Some(directory), label, "downloads")
        }
        Action::Launch(name) => {
            let (id, desktop) = desktop_file(application(name)?)?;
            let label = format!("Launch {id}");
            (id, desktop, None, label, "launch")
        }
        _ => unreachable!(),
    };
    Ok(Plan {
        grant: format!("{id}:{cap}"),
        description,
        operation: Operation::Launch { desktop, directory },
    })
}
impl Desktop for Linux {
    fn capabilities(&self) -> String {
        let missing: Vec<_> = [
            "niri",
            "wtype",
            "gio",
            "xdg-user-dir",
            "xdg-mime",
            "playerctl",
        ]
        .into_iter()
        .filter(|name| !tool(name))
        .collect();
        format!(
            "Launch, Downloads, scroll, tabs, workspaces, media\nNiri socket: {} · Missing tools: {}",
            if env::var_os("NIRI_SOCKET").is_some_and(|p| Path::new(&p)
                .metadata()
                .is_ok_and(|m| m.file_type().is_socket()))
            {
                "present"
            } else {
                "missing"
            },
            if missing.is_empty() {
                "none".into()
            } else {
                missing.join(", ")
            }
        )
    }
    async fn resolve(&self, action: &Action) -> Result<Plan> {
        match action {
            Action::Github(name) => {
                let mut url = reqwest::Url::parse("https://github.com/search")?;
                url.query_pairs_mut()
                    .append_pair("type", "repositories")
                    .append_pair("q", name);
                return Ok(Plan {
                    grant: "github.com:search".into(),
                    description: format!(
                        "send {name} to GitHub and open {url} in the default browser"
                    ),
                    operation: Operation::Github(url.into()),
                });
            }
            Action::Downloads | Action::Launch(_) => return launch(action).await,
            Action::Media(command) => {
                let players = query("playerctl", &["-l"])
                    .await
                    .context("No available media player")?;
                let mut lines = players.lines();
                let player = lines.next().context("No active player")?;
                ensure!(
                    lines.next().is_none(),
                    "Multiple media players. Close unused players first."
                );
                ensure!(
                    player
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                        && !player.starts_with('-'),
                    "Unsupported player ID"
                );
                return Ok(Plan {
                    grant: format!("{player}:media"),
                    description: format!("{command} on {player}"),
                    operation: Operation::Media {
                        player: player.into(),
                        command,
                    },
                });
            }
            _ => (),
        }
        let window = focused().await?;
        let id = window.id;
        let app = window.app_id.context("Unknown focused application")?;
        ensure!(
            safe_window(&app),
            "Unsupported or protected focused app. Focus a supported browser or desktop app."
        );
        let (cap, label, operation) = match *action {
            Action::Move(index) => {
                let from = window.workspace_id;
                let to = destination(from, index).await?;
                (
                    "workspace",
                    format!("Move to workspace {index}"),
                    Operation::Move {
                        window: id,
                        from,
                        to,
                        index,
                    },
                )
            }
            Action::Scroll(down) | Action::Tab(down) => {
                ensure!(
                    browser(&app),
                    "Focus a supported browser for scrolling or tab navigation"
                );
                ensure!(tool("wtype"), "wtype is unavailable");
                let (cap, label, keys) = match action {
                    Action::Scroll(true) => ("scroll", "Scroll down", vec!["-k", "Page_Down"]),
                    Action::Scroll(false) => ("scroll", "Scroll up", vec!["-k", "Page_Up"]),
                    _ if down => (
                        "tabs",
                        "Next tab",
                        vec!["-M", "ctrl", "-k", "Tab", "-m", "ctrl"],
                    ),
                    _ => (
                        "tabs",
                        "Previous tab",
                        vec![
                            "-M", "ctrl", "-M", "shift", "-k", "Tab", "-m", "shift", "-m", "ctrl",
                        ],
                    ),
                };
                (cap, label.into(), Operation::Keys { window: id, keys })
            }
            _ => unreachable!(),
        };
        Ok(Plan {
            grant: format!("{app}:{cap}"),
            description: format!("{label} in {app} (window {id})"),
            operation,
        })
    }

    async fn execute(&self, plan: &Plan, permit: Permit<'_>) -> Result<String> {
        let mut cmd = match &plan.operation {
            Operation::Github(url) => process("xdg-open", &[url]),
            Operation::Launch { desktop, directory } => {
                let mut cmd = process("gio", &["launch", desktop]);
                if let Some(path) = directory {
                    cmd.arg(path);
                }
                cmd
            }
            Operation::Keys { keys, .. } => process("wtype", keys),
            Operation::Move { window, index, .. } => process(
                "niri",
                &[
                    "msg",
                    "action",
                    "move-window-to-workspace",
                    "--window-id",
                    &window.to_string(),
                    &index.to_string(),
                ],
            ),
            Operation::Media { player, command } => {
                process("playerctl", &["--player", player, command])
            }
        };
        cmd.stdout(Stdio::null());
        if let Operation::Move { window, .. } | Operation::Keys { window, .. } = plan.operation {
            let last = focused().await?;
            let app = plan
                .grant
                .split_once(':')
                .context("Missing app identity")?
                .0;
            ensure!(
                last.id == window && last.app_id.as_deref() == Some(app),
                "Focus changed before dispatch"
            );
            if let Operation::Move { from, .. } = plan.operation {
                ensure!(last.workspace_id == from, "Source workspace changed");
            }
        }
        let mut child: Child = permit.dispatch(|| Ok(cmd.spawn()?))?;
        let status = timeout(Duration::from_secs(3), child.wait())
            .await
            .context("Dispatched, outcome unknown after timeout")??;
        ensure!(status.success(), "Desktop tool failed. Outcome unverified.");
        let verified = match &plan.operation {
            Operation::Move { window, to, .. } => focused()
                .await
                .is_ok_and(|w| w.id == *window && w.workspace_id == *to),
            Operation::Media {
                player,
                command: "play" | "pause",
            } => {
                let expected = if matches!(
                    plan.operation,
                    Operation::Media {
                        command: "play",
                        ..
                    }
                ) {
                    "Playing"
                } else {
                    "Paused"
                };
                query("playerctl", &["--player", player, "status"])
                    .await
                    .is_ok_and(|s| s == expected)
            }
            _ => false,
        };
        Ok(format!(
            "{}: {}",
            if verified {
                "Verified"
            } else {
                "Dispatched, result unverified"
            },
            plan.description
        ))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn allowlists() {
        for app in [
            "kitty",
            "org.gnome.Terminal",
            "KeePassXC",
            "zen;sh",
            "../../bin/sh",
            "password-manager",
        ] {
            assert!(!safe_window(app));
            assert!(application(app).is_err());
        }
        assert!(browser("app.zen_browser.zen"));
        assert!(!browser("zen.fake"));
    }
}
