//! Hyprland's command socket serves one request per connection.
use super::desktop::{Output, Snapshot, TRANSFORMS, Window};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::timeout,
};

const LIMIT: u64 = 2 * 1024 * 1024;

pub(super) fn socket() -> Result<PathBuf> {
    let runtime =
        PathBuf::from(env::var_os("XDG_RUNTIME_DIR").context("Missing runtime directory")?);
    let signature =
        env::var_os("HYPRLAND_INSTANCE_SIGNATURE").context("Missing Hyprland instance")?;
    ensure!(
        runtime.is_absolute() && Path::new(&signature).file_name() == Some(signature.as_os_str()),
        "Invalid Hyprland socket path"
    );
    Ok(runtime.join("hypr").join(signature).join(".socket.sock"))
}

async fn request(path: &Path, command: &str) -> Result<Vec<u8>> {
    timeout(Duration::from_secs(2), async {
        let mut stream = UnixStream::connect(path).await?;
        stream.write_all(command.as_bytes()).await?;
        let mut reply = Vec::new();
        stream.take(LIMIT + 1).read_to_end(&mut reply).await?;
        ensure!(reply.len() as u64 <= LIMIT, "Oversized Hyprland reply");
        Ok(reply)
    })
    .await
    .context("Hyprland timed out")?
}

#[derive(Deserialize)]
struct Workspace {
    id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Monitor {
    focused: bool,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f64,
    transform: usize,
    active_workspace: Workspace,
    special_workspace: Option<Workspace>,
}

#[derive(Deserialize)]
struct Client {
    address: String,
    pid: Option<u32>,
    class: Option<String>,
    title: Option<String>,
    #[serde(rename = "focusHistoryID")]
    focus_history_id: i32,
    workspace: Workspace,
    at: [i32; 2],
    size: [u32; 2],
    #[serde(default)]
    pinned: bool,
}

fn parse(monitors: &[u8], clients: &[u8]) -> Result<Snapshot> {
    let monitors: Vec<Monitor> = serde_json::from_slice(monitors)?;
    let m = monitors
        .iter()
        .find(|m| m.focused)
        .context("No focused Hyprland monitor")?;
    ensure!(
        m.special_workspace.as_ref().is_none_or(|w| w.id == 0),
        "Close the special workspace before using Wisp"
    );
    let transform = TRANSFORMS
        .get(m.transform)
        .context("Invalid Hyprland transform")?;
    ensure!(
        m.scale > 0.0 && m.width > 0 && m.height > 0,
        "Invalid Hyprland geometry"
    );
    let (w, h) = if m.transform % 2 == 1 {
        (m.height, m.width)
    } else {
        (m.width, m.height)
    };
    let output = Output {
        x: m.x,
        y: m.y,
        width: (f64::from(w) / m.scale).round() as u32,
        height: (f64::from(h) / m.scale).round() as u32,
        scale: m.scale,
        transform: (*transform).into(),
        nested: false,
    };
    // Named Hyprland workspaces can have negative IDs. Preserve their bit pattern.
    let workspace = m.active_workspace.id as u64;
    let mut windows = Vec::new();
    for c in serde_json::from_slice::<Vec<Client>>(clients)? {
        if !c.pinned && c.workspace.id != m.active_workspace.id {
            continue;
        }
        let id = u64::from_str_radix(
            c.address
                .strip_prefix("0x")
                .context("Missing Hyprland address")?,
            16,
        )?;
        ensure!(id != 0, "Invalid Hyprland address");
        windows.push(Window {
            id,
            pid: c.pid.unwrap_or_default(),
            app_id: c.class.unwrap_or_default(),
            title: c.title.unwrap_or_default(),
            is_focused: c.focus_history_id == 0,
            workspace_id: workspace,
            layout: output.layout(c.at, c.size),
        });
    }
    windows.sort_by_key(|w| w.id);
    Ok(Snapshot {
        overview: false,
        output,
        outputs: monitors.len(),
        workspace,
        windows,
    })
}

async fn read(path: &Path) -> Result<Snapshot> {
    let monitors = request(path, "j/monitors").await?;
    parse(&monitors, &request(path, "j/clients").await?)
}

pub(super) async fn snapshot() -> Result<Snapshot> {
    read(&socket()?).await
}

async fn dispatch(path: &Path, action: String) -> Result<()> {
    let reply = request(path, &format!("dispatch {action}")).await?;
    ensure!(
        reply.trim_ascii() == b"ok",
        "Hyprland rejected focus request"
    );
    Ok(())
}

fn window(id: u64) -> String {
    format!("focuswindow address:0x{id:x}")
}
fn workspace(index: u8) -> String {
    format!("workspace {index}")
}
pub(super) async fn focus_window(id: u64) -> Result<()> {
    dispatch(&socket()?, window(id)).await
}
pub(super) async fn focus_workspace(index: u8) -> Result<()> {
    dispatch(&socket()?, workspace(index)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::net::UnixListener;

    const MONITORS: &str = r#"[{"focused":true,"x":-100,"y":10,"width":1500,"height":900,"scale":1.5,"transform":0,"activeWorkspace":{"id":3}}]"#;
    const CLIENTS: &str = r#"[{"address":"0xFe","pid":42,"class":"foot","title":"term","focusHistoryID":0,"workspace":{"id":3},"at":[-70,12],"size":[800,500]},
    {"address":"0x11","focusHistoryID":1,"workspace":{"id":2},"at":[0,0],"size":[10,20]}]"#;

    #[tokio::test]
    async fn command_socket_inventory_and_dispatch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(".socket.sock");
        let listener = UnixListener::bind(&path)?;
        let server = tokio::spawn(async move {
            for (command, reply) in [
                ("j/monitors", MONITORS),
                ("j/clients", CLIENTS),
                ("dispatch focuswindow address:0xfe", "ok"),
                ("dispatch workspace 4", "ok\n"),
                ("dispatch workspace 5", "error"),
            ] {
                let mut stream = listener.accept().await.unwrap().0;
                let mut bytes = vec![0; command.len()];
                stream.read_exact(&mut bytes).await.unwrap();
                assert_eq!(bytes, command.as_bytes());
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let snap = read(&path).await?;
        assert_eq!(
            (snap.workspace, snap.outputs, snap.output.width),
            (3, 1, 1000)
        );
        assert_eq!(snap.windows.len(), 1);
        let w = &snap.windows[0];
        assert!(w.is_focused && w.id == 254 && w.pid == 42 && w.app_id == "foot");
        assert_eq!(w.layout["tile_pos_in_workspace_view"], json!([30, 2]));
        dispatch(&path, window(w.id)).await?;
        dispatch(&path, workspace(4)).await?;
        assert!(dispatch(&path, workspace(5)).await.is_err());
        server.await?;
        Ok(())
    }

    #[test]
    fn transforms_and_invalid_payloads() {
        for (i, name) in [
            "Normal",
            "90",
            "180",
            "270",
            "Flipped",
            "Flipped90",
            "Flipped180",
            "Flipped270",
        ]
        .iter()
        .enumerate()
        {
            let data = MONITORS.replace("\"transform\":0", &format!("\"transform\":{i}"));
            let output = parse(data.as_bytes(), b"[]").unwrap().output;
            assert_eq!(output.transform, *name);
            assert_eq!(output.width, if i % 2 == 0 { 1000 } else { 600 });
        }
        assert!(parse(b"?", b"[]").is_err());
        assert!(parse(MONITORS.as_bytes(), b"{").is_err());
        assert!(
            parse(
                MONITORS.as_bytes(),
                CLIENTS.replace("0xFe", "bad").as_bytes()
            )
            .is_err()
        );
    }
}
