//! The one place that picks the desktop backend. Callers read a typed snapshot
//! and focus windows or workspaces without knowing which compositor runs.
use super::{gnome, hyprland, kde, niri, sway};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{env, ffi::OsStr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Desktop {
    Niri,
    Gnome,
    Kde,
    Hyprland,
    Sway,
    Unknown,
}

impl Desktop {
    pub fn current() -> Self {
        Self::choose(
            env::var_os("NIRI_SOCKET").as_deref(),
            env::var_os("HYPRLAND_INSTANCE_SIGNATURE").as_deref(),
            env::var_os("SWAYSOCK").as_deref(),
            env::var_os("XDG_CURRENT_DESKTOP").as_deref(),
        )
    }

    fn choose(
        niri: Option<&OsStr>,
        hyprland: Option<&OsStr>,
        sway: Option<&OsStr>,
        desktop: Option<&OsStr>,
    ) -> Self {
        for (value, backend) in [
            (niri, Self::Niri),
            (hyprland, Self::Hyprland),
            (sway, Self::Sway),
        ] {
            if value.is_some_and(|s| !s.is_empty()) {
                return backend;
            }
        }
        let tokens = desktop.and_then(OsStr::to_str).unwrap_or_default();
        let has = |name| tokens.split(':').any(|s| s.eq_ignore_ascii_case(name));
        if has("kde") || has("plasma") {
            Self::Kde
        } else if has("gnome") {
            Self::Gnome
        } else {
            Self::Unknown
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Niri => "niri",
            Self::Gnome => "gnome",
            Self::Kde => "kde",
            Self::Hyprland => "hyprland",
            Self::Sway => "sway",
            Self::Unknown => "unknown",
        }
    }

    pub fn uses_portal(self) -> bool {
        matches!(self, Self::Gnome | Self::Kde)
    }
    pub fn uses_wlr_protocols(self) -> bool {
        matches!(self, Self::Niri | Self::Hyprland | Self::Sway)
    }
    pub fn supports_automation(self) -> bool {
        self != Self::Unknown
    }

    pub const UNSUPPORTED: &str = "Unsupported Wayland compositor. Desktop automation is disabled (fail-closed); voice, settings, and diagnostics remain available.";
}

pub(super) const TRANSFORMS: [&str; 8] = [
    "Normal",
    "90",
    "180",
    "270",
    "Flipped",
    "Flipped90",
    "Flipped180",
    "Flipped270",
];

impl Output {
    pub(super) fn layout(&self, [x, y]: [i32; 2], size: [u32; 2]) -> Value {
        json!({"tile_pos_in_workspace_view":[i64::from(x)-i64::from(self.x), i64::from(y)-i64::from(self.y)], "window_offset_in_tile":[0,0], "window_size":size})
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

impl Window {
    /// Whether the desktop can place this window directly. Older extensions do not say.
    pub fn movable(&self) -> bool {
        self.layout["movable"] == true
    }

    /// Visible edges [left, top, right, bottom] in thousandths of the output.
    pub fn frame(&self, output: &Output) -> Option<[u32; 4]> {
        let pair = |key: &str| {
            let value = &self.layout[key];
            Some([value[0].as_f64()?, value[1].as_f64()?])
        };
        let [x, y] = pair("tile_pos_in_workspace_view")?;
        let [dx, dy] = pair("window_offset_in_tile")?;
        let [width, height] = pair("window_size")?;
        let scale =
            |at: f64, size: u32| (1000. * at / f64::from(size)).round().clamp(0., 999.) as u32;
        Some([
            scale(x + dx, output.width),
            scale(y + dy, output.height),
            scale(x + dx + width, output.width),
            scale(y + dy + height, output.height),
        ])
    }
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

/// Task-local metadata notifications. A stream failure wakes the caller for an
/// immediate snapshot before falling back to the same polling as other desktops.
pub struct Watcher(Option<niri::NiriCache>);

impl Watcher {
    pub fn new() -> Self {
        Self(if Desktop::current() == Desktop::Niri {
            niri::NiriCache::start().ok()
        } else {
            None
        })
    }

    pub async fn changed(&mut self) {
        if let Some(cache) = &mut self.0 {
            if !cache.changed().await {
                self.0 = None;
            }
        } else {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }
}

pub async fn snapshot() -> Result<Snapshot> {
    match Desktop::current() {
        Desktop::Niri => niri::snapshot().await,
        Desktop::Gnome => gnome::snapshot().await,
        Desktop::Kde => kde::snapshot().await,
        Desktop::Hyprland => hyprland::snapshot().await,
        Desktop::Sway => sway::snapshot().await,
        Desktop::Unknown => anyhow::bail!(Desktop::UNSUPPORTED),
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
        Desktop::Kde => kde::focus_window(id).await,
        Desktop::Hyprland => hyprland::focus_window(id).await,
        Desktop::Sway => sway::focus_window(id).await,
        Desktop::Unknown => anyhow::bail!(Desktop::UNSUPPORTED),
    }
}

/// Moves a window's top-left corner to a point in thousandths of the output. False means it is
/// still being restored from a maximized state, so the call must be repeated.
/// Only windows whose layout says `movable` support this.
pub async fn place_window(id: u64, x: u32, y: u32) -> Result<bool> {
    match Desktop::current() {
        Desktop::Gnome => gnome::place_window(id, x, y).await,
        _ => anyhow::bail!("This desktop cannot place windows"),
    }
}

pub async fn focus_workspace(index: u8) -> Result<()> {
    match Desktop::current() {
        Desktop::Niri => niri::focus_workspace(index).await,
        Desktop::Gnome => gnome::focus_workspace(index).await,
        Desktop::Kde => kde::focus_workspace(index).await,
        Desktop::Hyprland => hyprland::focus_workspace(index).await,
        Desktop::Sway => sway::focus_workspace(index).await,
        Desktop::Unknown => anyhow::bail!(Desktop::UNSUPPORTED),
    }
}

pub async fn focus_id() -> Option<u64> {
    match Desktop::current() {
        Desktop::Niri => niri::focus_id().await,
        Desktop::Unknown => None,
        Desktop::Gnome | Desktop::Kde | Desktop::Hyprland | Desktop::Sway => snapshot()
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
    fn detection_and_capability_priority() {
        let set = Some(OsStr::new("socket"));
        let empty = Some(OsStr::new(""));
        let mixed = Some(OsStr::new("ubuntu:GNOME:kDe"));
        for (desktop, expected, name, portal, wlr) in [
            (
                Desktop::choose(set, set, set, mixed),
                Desktop::Niri,
                "niri",
                false,
                true,
            ),
            (
                Desktop::choose(empty, set, set, mixed),
                Desktop::Hyprland,
                "hyprland",
                false,
                true,
            ),
            (
                Desktop::choose(None, empty, set, mixed),
                Desktop::Sway,
                "sway",
                false,
                true,
            ),
            (
                Desktop::choose(None, None, empty, mixed),
                Desktop::Kde,
                "kde",
                true,
                false,
            ),
            (
                Desktop::choose(None, None, None, Some(OsStr::new("Plasma"))),
                Desktop::Kde,
                "kde",
                true,
                false,
            ),
            (
                Desktop::choose(None, None, None, Some(OsStr::new("ubuntu:gNoMe"))),
                Desktop::Gnome,
                "gnome",
                true,
                false,
            ),
            (
                Desktop::choose(None, None, None, Some(OsStr::new("GNOMEish:KDEish"))),
                Desktop::Unknown,
                "unknown",
                false,
                false,
            ),
            (
                Desktop::choose(None, None, None, None),
                Desktop::Unknown,
                "unknown",
                false,
                false,
            ),
        ] {
            assert_eq!(desktop, expected);
            assert_eq!(desktop.name(), name);
            assert_eq!(desktop.uses_portal(), portal);
            assert_eq!(desktop.uses_wlr_protocols(), wlr);
            assert_eq!(desktop.supports_automation(), portal || wlr);
        }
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
