//! Sway's binary i3 IPC protocol. Each request has a private connection.
use super::desktop::{Output, Snapshot, TRANSFORMS, Window};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, de::DeserializeOwned};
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

const MAGIC: &[u8; 6] = b"i3-ipc";
const RUN_COMMAND: u32 = 0;
const GET_WORKSPACES: u32 = 1;
const GET_OUTPUTS: u32 = 3;
const GET_TREE: u32 = 4;
const LIMIT: u32 = 4 * 1024 * 1024;

pub(super) fn socket() -> Result<PathBuf> {
    Ok(env::var_os("SWAYSOCK")
        .context("Missing Sway socket")?
        .into())
}

async fn request<T: DeserializeOwned>(path: &Path, kind: u32, payload: &str) -> Result<T> {
    timeout(Duration::from_secs(2), async {
        let mut stream = UnixStream::connect(path).await?;
        stream.write_all(MAGIC).await?;
        stream.write_u32_le(payload.len().try_into()?).await?;
        stream.write_u32_le(kind).await?;
        stream.write_all(payload.as_bytes()).await?;
        let mut magic = [0; 6];
        stream.read_exact(&mut magic).await?;
        ensure!(&magic == MAGIC, "Invalid Sway IPC magic");
        let len = stream.read_u32_le().await?;
        ensure!(len <= LIMIT, "Oversized Sway IPC response");
        ensure!(
            stream.read_u32_le().await? == kind,
            "Unexpected Sway IPC message"
        );
        let mut bytes = vec![0; len as usize];
        stream.read_exact(&mut bytes).await?;
        Ok(serde_json::from_slice(&bytes)?)
    })
    .await
    .context("Sway timed out")?
}

#[derive(Deserialize)]
struct Workspace {
    focused: bool,
    num: i64,
    name: String,
    output: String,
}
#[derive(Deserialize)]
struct Rect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}
#[derive(Deserialize)]
struct Monitor {
    name: String,
    active: bool,
    rect: Rect,
    scale: Option<f64>,
    transform: Option<String>,
}
#[derive(Deserialize)]
struct Properties {
    class: Option<String>,
}
#[derive(Deserialize)]
struct Node {
    id: u64,
    #[serde(rename = "type")]
    kind: String,
    name: Option<String>,
    pid: Option<u32>,
    app_id: Option<String>,
    window: Option<u64>,
    window_properties: Option<Properties>,
    rect: Option<Rect>,
    #[serde(default)]
    focused: bool,
    #[serde(default)]
    nodes: Vec<Node>,
    #[serde(default)]
    floating_nodes: Vec<Node>,
}
impl Node {
    fn children(&self) -> impl Iterator<Item = &Node> {
        self.nodes.iter().chain(&self.floating_nodes)
    }
    fn collect(&self, output: &Output, workspace: u64, windows: &mut Vec<Window>) -> Result<()> {
        if self.pid.is_some()
            || self.app_id.is_some()
            || self.window.is_some()
            || self.window_properties.is_some()
        {
            let rect = self.rect.as_ref().context("Missing Sway window geometry")?;
            windows.push(Window {
                id: self.id,
                pid: self.pid.unwrap_or_default(),
                app_id: self
                    .app_id
                    .as_ref()
                    .or_else(|| self.window_properties.as_ref()?.class.as_ref())
                    .cloned()
                    .unwrap_or_default(),
                title: self.name.clone().unwrap_or_default(),
                is_focused: self.focused,
                workspace_id: workspace,
                layout: output.layout([rect.x, rect.y], [rect.width, rect.height]),
            });
        }
        for child in self.children() {
            child.collect(output, workspace, windows)?;
        }
        Ok(())
    }
}

fn parse(workspaces: Vec<Workspace>, monitors: Vec<Monitor>, tree: Node) -> Result<Snapshot> {
    let active = workspaces
        .iter()
        .find(|w| w.focused)
        .context("No focused Sway workspace")?;
    let m = monitors
        .iter()
        .find(|m| m.active && m.name == active.output)
        .context("No active Sway output")?;
    let transform = [
        "normal",
        "90",
        "180",
        "270",
        "flipped",
        "flipped-90",
        "flipped-180",
        "flipped-270",
    ]
    .iter()
    .position(|&name| Some(name) == m.transform.as_deref())
    .context("Invalid Sway transform")?;
    let output = Output {
        x: m.rect.x,
        y: m.rect.y,
        width: m.rect.width,
        height: m.rect.height,
        scale: m.scale.context("Missing Sway scale")?,
        transform: TRANSFORMS[transform].into(),
        nested: false,
    };
    ensure!(
        output.scale > 0.0 && output.width > 0 && output.height > 0,
        "Invalid Sway output geometry"
    );
    let root = tree
        .children()
        .find(|n| n.kind == "output" && n.name.as_ref() == Some(&active.output))
        .and_then(|o| {
            o.children()
                .find(|n| n.kind == "workspace" && n.name.as_ref() == Some(&active.name))
        })
        .context("Sway workspace changed during snapshot")?;
    // All unnumbered workspaces report -1. Keep their container identities distinct.
    let workspace = u64::try_from(active.num).unwrap_or(root.id | (1 << 63));
    let mut windows = Vec::new();
    root.collect(&output, workspace, &mut windows)?;
    windows.sort_by_key(|w| w.id);
    Ok(Snapshot {
        overview: false,
        workspace,
        windows,
        output,
        outputs: monitors.iter().filter(|m| m.active).count(),
    })
}

async fn read(path: &Path) -> Result<Snapshot> {
    parse(
        request(path, GET_WORKSPACES, "").await?,
        request(path, GET_OUTPUTS, "").await?,
        request(path, GET_TREE, "").await?,
    )
}
pub(super) async fn snapshot() -> Result<Snapshot> {
    read(&socket()?).await
}

#[derive(Deserialize)]
struct Status {
    success: bool,
}
async fn run(path: &Path, command: String) -> Result<()> {
    let reply: Vec<Status> = request(path, RUN_COMMAND, &command).await?;
    ensure!(
        matches!(reply.as_slice(), [Status { success: true }]),
        "Sway rejected focus request"
    );
    Ok(())
}
fn window(id: u64) -> String {
    format!("[con_id={id}] focus")
}
fn workspace(index: u8) -> String {
    format!("workspace number {index}")
}
pub(super) async fn focus_window(id: u64) -> Result<()> {
    run(&socket()?, window(id)).await
}
pub(super) async fn focus_workspace(index: u8) -> Result<()> {
    run(&socket()?, workspace(index)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tokio::net::UnixListener;

    async fn accept(listener: &UnixListener, kind: u32, payload: &str) -> UnixStream {
        let mut stream = listener.accept().await.unwrap().0;
        let mut buf = vec![0; 14 + payload.len()];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf[..6], b"i3-ipc");
        assert_eq!(&buf[6..10], &(payload.len() as u32).to_le_bytes());
        assert_eq!(&buf[10..14], &kind.to_le_bytes());
        assert_eq!(&buf[14..], payload.as_bytes());
        stream
    }

    #[tokio::test]
    async fn tree_and_focus_over_binary_socket() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sway");
        let listener = UnixListener::bind(&path)?;
        let rect = json!({"x":100,"y":-20,"width":800,"height":600});
        let tree = json!({"id":1,"type":"root","nodes":[{"id":2,"type":"output","name":"DP","nodes":[
            {"id":3,"type":"workspace","name":"other","nodes":[{"id":99,"type":"con","pid":5}]},
            {"id":4,"type":"workspace","name":"2:work","nodes":[{"id":5,"type":"con","nodes":[
                {"id":9,"type":"con","pid":42,"app_id":"foot","name":"term","focused":true,"rect":{"x":120,"y":0,"width":50,"height":60}}
            ]}],"floating_nodes":[{"id":7,"type":"floating_con","window_properties":{"class":"XTerm"},"pid":33,"rect":rect}]}
        ]}]});
        let server = tokio::spawn(async move {
            for (kind, payload, reply) in [
                (
                    1u32,
                    "",
                    json!([{"focused":true,"num":2,"name":"2:work","output":"DP"}]),
                ),
                (
                    3,
                    "",
                    json!([{"active":false,"name":"HDMI","rect":rect},{"active":true,"name":"DP","rect":rect,"scale":1.25,"transform":"flipped-90"}]),
                ),
                (4, "", tree),
                (0, "[con_id=9] focus", json!([{"success":true}])),
                (0, "workspace number 5", json!([{"success":true}])),
                (0, "workspace number 6", json!([{"success":false}])),
            ] {
                let mut stream = accept(&listener, kind, payload).await;
                let bytes = serde_json::to_vec(&reply).unwrap();
                stream.write_all(b"i3-ipc").await.unwrap();
                stream.write_u32_le(bytes.len() as u32).await.unwrap();
                stream.write_u32_le(kind).await.unwrap();
                stream.write_all(&bytes).await.unwrap();
            }
        });
        let snap = read(&path).await?;
        assert_eq!(
            (snap.workspace, snap.outputs, snap.windows.len()),
            (2, 1, 2)
        );
        assert_eq!(snap.output.transform, "Flipped90");
        assert_eq!(snap.windows[0].app_id, "XTerm");
        let w = &snap.windows[1];
        assert!(w.id == 9 && w.is_focused && w.pid == 42);
        assert_eq!(w.layout["tile_pos_in_workspace_view"], json!([20, 20]));
        run(&path, window(9)).await?;
        run(&path, workspace(5)).await?;
        assert!(run(&path, workspace(6)).await.is_err());
        server.await?;
        Ok(())
    }

    #[tokio::test]
    async fn rejects_invalid_headers_before_reading_payload() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sway");
        let listener = UnixListener::bind(&path)?;
        for (magic, len, kind, error) in [
            (b"broken", 0, 4u32, "magic"),
            (MAGIC, LIMIT + 1, 4, "Oversized"),
            (MAGIC, 0, 3, "Unexpected"),
        ] {
            let server = async {
                let mut stream = accept(&listener, 4, "").await;
                stream
                    .write_all(
                        &[magic.as_slice(), &len.to_le_bytes(), &kind.to_le_bytes()].concat(),
                    )
                    .await
                    .unwrap();
            };
            let (_, result) = tokio::join!(server, request::<Value>(&path, 4, ""));
            assert!(result.unwrap_err().to_string().contains(error));
        }
        Ok(())
    }
}
