//! The one place that picks the desktop backend. Callers read a typed snapshot
//! and focus windows or workspaces without knowing which compositor runs.
use super::{gnome, niri};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{env, ffi::OsStr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Desktop {
    Niri,
    Gnome,
}

impl Desktop {
    pub fn current() -> Self {
        Self::choose(
            env::var_os("NIRI_SOCKET").as_deref(),
            env::var_os("XDG_CURRENT_DESKTOP").as_deref(),
        )
    }

    /// Niri keeps priority, so a GNOME variable leaking into a Niri session
    /// changes nothing. Anything else keeps today's Niri errors.
    fn choose(niri_socket: Option<&OsStr>, current_desktop: Option<&OsStr>) -> Self {
        let gnome = current_desktop
            .and_then(OsStr::to_str)
            .is_some_and(|d| d.split(':').any(|d| d.eq_ignore_ascii_case("gnome")));
        if niri_socket.is_none_or(OsStr::is_empty) && gnome {
            Self::Gnome
        } else {
            Self::Niri
        }
    }
}

#[derive(Deserialize, Serialize, PartialEq, Clone, Debug)]
pub struct Window {
    pub id: u64,
    pub pid: u32,
    pub app_id: String,
    pub title: String,
    pub is_focused: bool,
    pub workspace_id: u64,
    #[serde(default)]
    pub layout: Value,
}

/// The active output in logical pixels. `transform` uses Niri's names.
#[derive(Deserialize, Serialize, PartialEq, Clone, Debug)]
pub struct Output {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub transform: String,
    /// A nested compositor window, whose capture may be upside down.
    #[serde(skip)]
    pub nested: bool,
}

#[derive(Debug, PartialEq)]
pub struct Snapshot {
    pub overview: bool,
    pub output: Output,
    pub outputs: usize,
    pub workspace: u64,
    /// Windows on the active workspace, sorted by id.
    pub windows: Vec<Window>,
}

impl Snapshot {
    /// Keep only the active workspace. Unidentified windows elsewhere never block it.
    pub(super) fn windows_on(all: Vec<Value>, workspace: u64) -> Result<Vec<Window>> {
        let mut windows = all
            .into_iter()
            .filter(|v| v["workspace_id"] == workspace)
            .map(|mut v| {
                for key in ["app_id", "title"] {
                    if v[key].is_null() {
                        v[key] = json!("");
                    }
                }
                if v["pid"].is_null() {
                    v["pid"] = json!(0);
                }
                serde_json::from_value::<Window>(v)
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("Unidentified workspace window")?;
        windows.sort_by_key(|w| w.id);
        Ok(windows)
    }
}

pub async fn snapshot() -> Result<Snapshot> {
    match Desktop::current() {
        Desktop::Niri => niri::snapshot().await,
        Desktop::Gnome => gnome::snapshot().await,
    }
}

/// GNOME keeps windows opened by a background process behind the current one.
pub fn launches_unfocused() -> bool {
    Desktop::current() == Desktop::Gnome
}

pub async fn focus_window(id: u64) -> Result<()> {
    match Desktop::current() {
        Desktop::Niri => niri::focus_window(id).await,
        Desktop::Gnome => gnome::focus_window(id).await,
    }
}

pub async fn focus_workspace(index: u8) -> Result<()> {
    match Desktop::current() {
        Desktop::Niri => niri::focus_workspace(index).await,
        Desktop::Gnome => gnome::focus_workspace(index).await,
    }
}

pub async fn focus_id() -> Option<u64> {
    match Desktop::current() {
        Desktop::Niri => niri::focus_id().await,
        Desktop::Gnome => gnome::snapshot()
            .await
            .ok()?
            .windows
            .into_iter()
            .find(|w| w.is_focused)
            .map(|w| w.id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn niri_socket_wins_and_gnome_needs_its_desktop_name() {
        let pick = |socket: Option<&str>, desktop: Option<&str>| {
            Desktop::choose(socket.map(OsStr::new), desktop.map(OsStr::new))
        };
        assert_eq!(pick(Some("/run/niri.sock"), Some("GNOME")), Desktop::Niri);
        assert_eq!(pick(None, Some("GNOME")), Desktop::Gnome);
        assert_eq!(pick(Some(""), Some("ubuntu:GNOME")), Desktop::Gnome);
        assert_eq!(pick(None, Some("gnome-classic:gnome")), Desktop::Gnome);
        assert_eq!(pick(None, Some("KDE")), Desktop::Niri);
        assert_eq!(pick(None, Some("GNOMEish")), Desktop::Niri);
        assert_eq!(pick(None, None), Desktop::Niri);
    }

    #[test]
    fn active_workspace_windows_tolerate_missing_names() {
        let windows = Snapshot::windows_on(
            vec![
                json!({"id": 9, "pid": null, "app_id": null, "title": null, "is_focused": false, "workspace_id": 1}),
                json!({"id": 3, "pid": 4, "app_id": "a", "title": "t", "is_focused": true, "workspace_id": 1}),
                json!({"id": 5, "workspace_id": 2}),
            ],
            1,
        )
        .unwrap();
        assert_eq!(windows.iter().map(|w| w.id).collect::<Vec<_>>(), [3, 9]);
        assert_eq!((windows[1].pid, windows[1].app_id.as_str()), (0, ""));
        assert!(Snapshot::windows_on(vec![json!({"workspace_id": 1})], 1).is_err());
    }
}
