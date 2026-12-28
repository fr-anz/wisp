//! GNOME Shell through Wisp's extension (`dev.wisp.Shell`). Shell's own
//! Introspect interface refuses callers, and the extension never injects input.
use super::desktop::{Output, Snapshot};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::{process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

const INSTALL: &str = "Run `wisp gnome install`, then log out and back in.";

async fn call(method: &str, args: &[&str]) -> Result<String> {
    let out = timeout(
        Duration::from_secs(2),
        Command::new("busctl")
            .args([
                "--user",
                "--json=short",
                "call",
                "org.gnome.Shell",
                "/dev/wisp/Shell",
                "dev.wisp.Shell",
                method,
            ])
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("GNOME Shell did not answer")?
    .context("Cannot run busctl")?;
    if !out.status.success() {
        let reason = String::from_utf8_lossy(&out.stderr);
        bail!("{}", reason.trim().trim_start_matches("Call failed: "));
    }
    Ok(String::from_utf8(out.stdout)?)
}

pub(super) async fn snapshot() -> Result<Snapshot> {
    let reply = call("Snapshot", &[]).await.map_err(|e| {
        anyhow::anyhow!("Wisp's GNOME Shell extension is unavailable ({e}). {INSTALL}")
    })?;
    parse(&reply)
}

#[derive(Deserialize)]
struct Reply {
    data: (String,),
}

#[derive(Deserialize)]
pub(super) struct HudCapabilities {
    version: u32,
    // Snapshot predates the standalone HudCapabilities method.
    #[serde(default, alias = "hud_pinning_supported")]
    hud_pinning: Option<bool>,
}

impl HudCapabilities {
    pub(super) fn pinning(&self) -> Result<Option<bool>> {
        ensure!(
            self.version == 1,
            "Wisp's GNOME Shell extension does not match this daemon. {INSTALL}"
        );
        Ok(self.hud_pinning)
    }
}

// Only Snapshot permits an omitted capability on older extensions.
impl TryFrom<&str> for HudCapabilities {
    type Error = anyhow::Error;

    fn try_from(reply: &str) -> Result<Self> {
        let capabilities: Self = decode(reply)?;
        capabilities
            .pinning()?
            .context("Missing GNOME HUD capability")?;
        Ok(capabilities)
    }
}

#[derive(Deserialize)]
struct Raw {
    #[serde(flatten)]
    capabilities: HudCapabilities,
    overview: bool,
    workspace: u64,
    output: Output,
    outputs: usize,
    windows: Vec<Value>,
}

fn decode<T: serde::de::DeserializeOwned>(reply: &str) -> Result<T> {
    let Reply { data: (json,) } =
        serde_json::from_str(reply).context("Invalid GNOME Shell reply")?;
    serde_json::from_str(&json).context("Invalid GNOME Shell payload")
}

fn parse(reply: &str) -> Result<Snapshot> {
    let raw: Raw = decode(reply)?;
    // Window inventory remains usable even when Mutter cannot pin a HUD.
    raw.capabilities.pinning()?;
    Ok(Snapshot {
        overview: raw.overview,
        output: raw.output,
        outputs: raw.outputs,
        workspace: raw.workspace,
        windows: Snapshot::windows_on(raw.windows, raw.workspace)?,
    })
}

pub(super) async fn focus_window(id: u64) -> Result<()> {
    call("FocusWindow", &["t", &id.to_string()]).await?;
    Ok(())
}

pub(super) async fn focus_workspace(index: u8) -> Result<()> {
    call("FocusWorkspace", &["u", &index.to_string()]).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reply(snapshot: Value) -> String {
        json!({"type": "s", "data": [snapshot.to_string()]}).to_string()
    }

    #[test]
    fn hud_capabilities_are_versioned_and_typed() {
        for supported in [true, false] {
            let data = json!({"version": 1, "hud_pinning_supported": supported});
            let capabilities = HudCapabilities::try_from(reply(data).as_str()).unwrap();
            assert_eq!(capabilities.pinning().unwrap(), Some(supported));
        }
        for bad in [
            reply(json!({"version": 2, "hud_pinning_supported": true})),
            reply(json!({"version": 1, "hud_pinning_supported": "true"})),
            reply(json!({"version": 1})),
            "invalid".into(),
        ] {
            assert!(HudCapabilities::try_from(bad.as_str()).is_err());
        }
    }

    #[test]
    fn extension_requires_registration_and_checks_mutter_support() {
        let js = include_str!("../../../../gnome/wisp@fr-anz.github.io/extension.js");
        for required in [
            "GetConnectionUnixProcessID",
            "invocation.get_sender()",
            "NameOwnerChanged",
            "RegisterHudAsync",
            "UnregisterHudAsync",
            "HudCapabilities()",
            "dev.wisp.Hud",
            "processInfo(pid).parent !== parent",
            "window.get_client_type() !== Meta.WindowClientType.WAYLAND",
            "window.get_pid() !== hud.pid",
            "processInfo(hud.pid).start === hud.start",
            "appId(window) === hud.appId",
            "hud.appId === OVERLAY && window.get_title() === OVERLAY",
            "typeof Meta.Window?.prototype?.set_type === 'function'",
            "typeof window.set_type !== 'function'",
            "hud_pinning: this._hudPinningSupported()",
        ] {
            assert!(js.contains(required), "missing {required}");
        }
        let listed = js
            .split_once("    listed() {")
            .unwrap()
            .1
            .split_once('}')
            .unwrap()
            .0;
        assert!(listed.contains("!this._isRegisteredHud(window)"));
        assert!(!listed.contains("get_title"));
        assert!(js.contains("if (this._isRegisteredHud(window)) {"));
    }

    #[test]
    fn quickshell_requires_a_matching_registration_before_mapping() {
        let qml = include_str!("../../../../ui/overlay.qml");
        for required in [
            "dev.wisp.Shell.RegisterHudParent",
            "String(Quickshell.processId)",
            "reply.version === 1",
            "reply.pid === Quickshell.processId",
            r#"reply.app_id === "wisp-cursor""#,
            "reply.hud_pinning_supported === true",
            "root.pinned = code === 0 && supported && root.shown",
        ] {
            assert!(qml.contains(required), "missing {required}");
        }
        assert!(!qml.contains("dev.wisp.Shell.Snapshot"));
    }

    #[test]
    fn snapshot_follows_the_extension_contract() {
        let window = |id, workspace, focused| {
            json!({"id": id, "pid": 40, "app_id": "org.gnome.Calculator", "title": "Calculator",
                   "is_focused": focused, "workspace_id": workspace,
                   "layout": {"tile_pos_in_workspace_view": [233, 100], "window_offset_in_tile": [0, 0],
                              "window_size": [900, 600]}})
        };
        let mut data = json!({"version": 1, "overview": false, "workspace": 2,
            "output": {"x": 0, "y": 0, "width": 1366, "height": 768, "scale": 1.0, "transform": "Normal"},
            "outputs": 1, "windows": [window(9, 2, true), window(4, 1, false), window(3, 2, false)]});
        let snap = parse(&reply(data.clone())).unwrap();
        assert_eq!(snap.workspace, 2);
        assert_eq!(
            snap.windows.iter().map(|w| w.id).collect::<Vec<_>>(),
            [3, 9]
        );
        assert_eq!((snap.output.width, snap.output.nested), (1366, false));
        assert_eq!(snap.windows[1].layout["window_size"], json!([900, 600]));

        assert_eq!(
            decode::<Raw>(&reply(data.clone()))
                .unwrap()
                .capabilities
                .pinning()
                .unwrap(),
            None
        );
        for supported in [true, false] {
            data["hud_pinning"] = json!(supported);
            let wire = reply(data.clone());
            assert_eq!(
                decode::<Raw>(&wire)
                    .unwrap()
                    .capabilities
                    .pinning()
                    .unwrap(),
                Some(supported)
            );
            assert_eq!(parse(&wire).unwrap().windows.len(), 2);
        }

        data["version"] = json!(2);
        let error = parse(&reply(data.clone())).unwrap_err().to_string();
        assert!(error.contains("wisp gnome install"));
        data["version"] = json!(1);
        data["output"] = json!(null);
        assert!(parse(&reply(data)).is_err());
        assert!(parse("not json").is_err());
    }
}
