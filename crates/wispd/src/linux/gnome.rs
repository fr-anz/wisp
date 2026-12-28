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
struct Raw {
    version: u32,
    overview: bool,
    workspace: u64,
    output: Output,
    outputs: usize,
    windows: Vec<Value>,
}

fn parse(reply: &str) -> Result<Snapshot> {
    let Reply { data: (json,) } =
        serde_json::from_str(reply).context("Invalid GNOME Shell reply")?;
    let raw: Raw = serde_json::from_str(&json).context("Invalid GNOME Shell snapshot")?;
    ensure!(
        raw.version == 1,
        "Wisp's GNOME Shell extension does not match this daemon. {INSTALL}"
    );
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

        data["version"] = json!(2);
        let error = parse(&reply(data.clone())).unwrap_err().to_string();
        assert!(error.contains("wisp gnome install"));
        data["version"] = json!(1);
        data["output"] = json!(null);
        assert!(parse(&reply(data)).is_err());
        assert!(parse("not json").is_err());
    }
}
