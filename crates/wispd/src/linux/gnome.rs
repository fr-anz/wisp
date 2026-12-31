//! GNOME Shell through Wisp's extension (`dev.wisp.Shell`). Shell's own
//! Introspect interface refuses callers, and the extension never injects input.
use super::desktop::{Output, Snapshot};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;
use tokio::time::timeout;

const INSTALL: &str = "Run `wisp gnome install`, then log out and back in.";

#[zbus::proxy(
    interface = "dev.wisp.Shell",
    default_service = "org.gnome.Shell",
    default_path = "/dev/wisp/Shell",
    gen_blocking = false
)]
trait WispShell {
    fn snapshot(&self) -> zbus::Result<String>;
    fn hud_capabilities(&self) -> zbus::Result<String>;
    fn focus_window(&self, id: u64) -> zbus::Result<()>;
    fn place_window(&self, id: u64, x: u32, y: u32) -> zbus::Result<bool>;
    fn focus_workspace(&self, index: u32) -> zbus::Result<()>;
}

async fn proxy() -> zbus::Result<WispShellProxy<'static>> {
    let connection = zbus::Connection::session().await?;
    WispShellProxy::new(&connection).await
}

// Include connection setup in the deadline for every operation.
async fn call<T>(operation: impl Future<Output = zbus::Result<T>>) -> Result<T> {
    Ok(timeout(Duration::from_secs(2), operation)
        .await
        .context("GNOME Shell did not answer")??)
}

pub(super) async fn snapshot() -> Result<Snapshot> {
    let reply = call(async { proxy().await?.snapshot().await })
        .await
        .map_err(|e| {
            anyhow::anyhow!("Wisp's GNOME Shell extension is unavailable ({e}). {INSTALL}")
        })?;
    parse(&reply)
}

pub struct GnomeShellProbe {
    pub snapshot_pinning: Option<bool>,
    pub hud_pinning: Result<bool>,
}

pub async fn probe_gnome_shell() -> Result<GnomeShellProbe> {
    let shell = call(proxy()).await?;
    probe(&shell).await
}

async fn probe(shell: &WispShellProxy<'_>) -> Result<GnomeShellProbe> {
    let (snapshot, hud) = tokio::join!(call(shell.snapshot()), call(shell.hud_capabilities()));
    // Never expose the snapshot (including window titles) in diagnostics.
    Ok(GnomeShellProbe {
        snapshot_pinning: decode::<HudCapabilities>(&snapshot?)?.pinning()?,
        hud_pinning: hud.and_then(|json| HudCapabilities::standalone(&json)),
    })
}

#[derive(Deserialize)]
struct HudCapabilities {
    version: u32,
    // Snapshot predates the standalone HudCapabilities method.
    #[serde(default, alias = "hud_pinning_supported")]
    hud_pinning: Option<bool>,
}

impl HudCapabilities {
    fn pinning(&self) -> Result<Option<bool>> {
        ensure!(
            self.version == 1,
            "Wisp's GNOME Shell extension does not match this daemon. {INSTALL}"
        );
        Ok(self.hud_pinning)
    }

    // Only Snapshot permits an omitted capability on older extensions.
    fn standalone(reply: &str) -> Result<bool> {
        let capabilities: Self = decode(reply)?;
        capabilities
            .pinning()?
            .context("Missing GNOME HUD capability")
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
    serde_json::from_str(reply).context("Invalid GNOME Shell payload")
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
    call(async { proxy().await?.focus_window(id).await }).await
}

pub(super) async fn place_window(id: u64, x: u32, y: u32) -> Result<bool> {
    call(async { proxy().await?.place_window(id, x, y).await }).await
}

pub(super) async fn focus_workspace(index: u8) -> Result<()> {
    call(async { proxy().await?.focus_workspace(index.into()).await }).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Shell;

    #[zbus::interface(name = "dev.wisp.Shell")]
    impl Shell {
        fn snapshot(&self) -> String {
            json!({"version": 1, "hud_pinning": false}).to_string()
        }

        fn hud_capabilities(&self) -> String {
            json!({"version": 1, "hud_pinning_supported": false}).to_string()
        }

        fn focus_window(&self, id: u64) {
            assert_eq!(id, u64::MAX);
        }

        fn place_window(&self, id: u64, x: u32, y: u32) -> bool {
            (id, x, y) == (u64::MAX, 0, 999)
        }

        fn focus_workspace(&self, index: u32) {
            assert_eq!(index, u32::MAX);
        }
    }

    #[tokio::test]
    async fn typed_shell_calls_round_trip_without_a_desktop() -> Result<()> {
        use zbus::connection::{Builder, socket::Channel};

        let (server, client) = Channel::pair();
        let guid = zbus::Guid::generate();
        let server = Builder::authenticated_socket(server, guid.clone())?
            .p2p()
            .serve_at("/dev/wisp/Shell", Shell)?
            .build();
        let client = Builder::authenticated_socket(client, guid)?.p2p().build();
        let (_server, client) = tokio::try_join!(server, client)?;
        let shell = WispShellProxy::new(&client).await?;
        assert_eq!(shell.inner().destination().as_str(), "org.gnome.Shell");
        let caps = probe(&shell).await?;
        assert_eq!(caps.snapshot_pinning, Some(false));
        assert!(!caps.hud_pinning?);
        call(shell.focus_window(u64::MAX)).await?;
        assert!(call(shell.place_window(u64::MAX, 0, 999)).await?);
        assert!(!call(shell.place_window(7, 0, 0)).await?);
        call(shell.focus_workspace(u32::MAX)).await?;
        Ok(())
    }

    #[test]
    fn hud_capabilities_are_versioned_and_typed() {
        for supported in [true, false] {
            let data = json!({"version": 1, "hud_pinning_supported": supported});
            let capabilities = HudCapabilities::standalone(&data.to_string()).unwrap();
            assert_eq!(capabilities, supported);
        }
        for bad in [
            json!({"version": 2, "hud_pinning_supported": true}).to_string(),
            json!({"version": 1, "hud_pinning_supported": "true"}).to_string(),
            json!({"version": 1}).to_string(),
            "invalid".into(),
        ] {
            assert!(HudCapabilities::standalone(bad.as_str()).is_err());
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
    fn hud_requires_a_matching_registration_before_mapping() {
        let hud = include_str!("../../../ui/src/hud_wayland.rs");
        for required in [
            r#""dev.wisp.Shell""#,
            r#""RegisterHud""#,
            r#""dev.wisp.Hud""#,
            "reply.version == 1",
            "reply.pid == std::process::id()",
            "reply.app_id == APP_ID",
            "reply.hud_pinning_supported",
            "set_app_id(APP_ID",
        ] {
            assert!(hud.contains(required), "missing {required}");
        }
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
        let snap = parse(&data.to_string()).unwrap();
        assert_eq!(snap.workspace, 2);
        assert_eq!(
            snap.windows.iter().map(|w| w.id).collect::<Vec<_>>(),
            [3, 9]
        );
        assert_eq!((snap.output.width, snap.output.nested), (1366, false));
        assert_eq!(snap.windows[1].layout["window_size"], json!([900, 600]));

        assert_eq!(
            decode::<Raw>(&data.to_string())
                .unwrap()
                .capabilities
                .pinning()
                .unwrap(),
            None
        );
        for supported in [true, false] {
            data["hud_pinning"] = json!(supported);
            let wire = data.to_string();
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
        let error = parse(&data.to_string()).unwrap_err().to_string();
        assert!(error.contains("wisp gnome install"));
        data["version"] = json!(1);
        data["output"] = json!(null);
        assert!(parse(&data.to_string()).is_err());
        assert!(parse("not json").is_err());
    }
}
