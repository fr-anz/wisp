//! Niri's newline-delimited IPC. Keep authoritative checks on the request path,
//! since the event stream may lag behind a just-dispatched action.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::UnixStream,
    sync::watch,
    task::JoinHandle,
    time::{sleep, timeout},
};

fn socket() -> Result<PathBuf> {
    Ok(env::var_os("NIRI_SOCKET").context("No Niri socket")?.into())
}

async fn request(path: &Path, message: Value) -> Result<(Value, Lines<BufReader<UnixStream>>)> {
    timeout(Duration::from_millis(500), async {
        let mut stream = UnixStream::connect(path).await?;
        let mut line = serde_json::to_vec(&message)?;
        line.push(b'\n');
        stream.write_all(&line).await?;
        let mut lines = BufReader::new(stream).lines();
        let reply = lines.next_line().await?.context("Niri disconnected")?;
        let mut reply: Value = serde_json::from_str(&reply)?;
        if let Some(error) = reply.get("Err") {
            bail!("Niri rejected request: {error}");
        }
        Ok((
            reply.get_mut("Ok").context("Invalid Niri reply")?.take(),
            lines,
        ))
    })
    .await?
}

pub(super) async fn read(command: &str) -> Result<String> {
    let name = match command {
        "overview-state" => "OverviewState",
        "outputs" => "Outputs",
        "windows" => "Windows",
        "workspaces" => "Workspaces",
        "focused-window" => "FocusedWindow",
        _ => bail!("Unsupported Niri query"),
    };
    let (reply, _) = request(&socket()?, json!(name)).await?;
    Ok(serde_json::to_string(
        reply.get(name).context("Unexpected Niri reply")?,
    )?)
}

async fn handled(action: Value) -> Result<()> {
    let (reply, _) = request(&socket()?, json!({"Action": action})).await?;
    ensure!(reply == "Handled", "Unexpected Niri action response");
    Ok(())
}

pub async fn focus_window(id: u64) -> Result<()> {
    if handled(json!({"FocusWindow":{"id":id}})).await.is_err() {
        super::query_process(
            "niri",
            &["msg", "action", "focus-window", "--id", &id.to_string()],
        )
        .await?;
    }
    Ok(())
}

pub async fn focus_workspace(index: u8) -> Result<()> {
    if handled(json!({"FocusWorkspace":{"reference":{"Index":index}}}))
        .await
        .is_err()
    {
        super::query_process(
            "niri",
            &["msg", "action", "focus-workspace", &index.to_string()],
        )
        .await?;
    }
    Ok(())
}

#[allow(dead_code)]
#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct Focus {
    pub window: Option<u64>,
    pub workspace: Option<u64>,
}

#[allow(dead_code)]
impl Focus {
    fn update(&mut self, event: &Value) {
        let focused = |items: &Value| {
            items.as_array()?.iter().find(|v| v["is_focused"] == true)?["id"].as_u64()
        };
        if let Some(v) = event.get("WorkspacesChanged") {
            self.workspace = focused(&v["workspaces"]);
        } else if let Some(v) = event.get("WindowsChanged") {
            self.window = focused(&v["windows"]);
        } else if event["WorkspaceActivated"]["focused"] == true {
            self.workspace = event["WorkspaceActivated"]["id"].as_u64();
        } else if let Some(v) = event.get("WindowFocusChanged") {
            self.window = v["id"].as_u64();
        } else if let Some(v) = event.get("WindowOpenedOrChanged") {
            let w = &v["window"];
            if w["is_focused"] == true {
                self.window = w["id"].as_u64();
            } else if self.window == w["id"].as_u64() {
                self.window = None;
            }
        } else if let Some(v) = event.get("WindowClosed")
            && self.window == v["id"].as_u64()
        {
            self.window = None;
        }
    }
}

#[allow(dead_code)]
pub struct NiriCache {
    state: watch::Receiver<Focus>,
    task: JoinHandle<()>,
}

#[allow(dead_code)]
impl NiriCache {
    pub fn start() -> Result<Self> {
        let path = socket()?;
        let (tx, state) = watch::channel(Focus::default());
        let task = tokio::spawn(async move {
            loop {
                let _ = subscribe(&path, &tx).await;
                tx.send_replace(Focus::default());
                sleep(Duration::from_secs(1)).await;
            }
        });
        Ok(Self { state, task })
    }

    pub fn latest(&self) -> Focus {
        *self.state.borrow()
    }
}

impl Drop for NiriCache {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[allow(dead_code)]
async fn subscribe(path: &Path, tx: &watch::Sender<Focus>) -> Result<()> {
    let (reply, mut lines) = request(path, json!("EventStream")).await?;
    ensure!(reply == "Handled", "Niri event stream unavailable");
    while let Some(line) = lines.next_line().await? {
        let event = serde_json::from_str(&line)?;
        tx.send_modify(|focus| focus.update(&event));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn socket_reply_and_buffered_focus_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("niri");
        let listener = UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            for (name, response) in [
                ("FocusedWindow", "{\"Ok\":{\"FocusedWindow\":null}}\n"),
                (
                    "EventStream",
                    concat!(
                        "{\"Ok\":\"Handled\"}\n",
                        "{\"WorkspacesChanged\":{\"workspaces\":[{\"id\":4,\"is_focused\":true}]}}\n",
                        "{\"WindowFocusChanged\":{\"id\":9}}\n"
                    ),
                ),
            ] {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(line, format!("\"{name}\"\n"));
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        });
        let (reply, _) = request(&path, json!("FocusedWindow")).await.unwrap();
        assert_eq!(reply, json!({"FocusedWindow": null}));
        let (tx, rx) = watch::channel(Focus::default());
        subscribe(&path, &tx).await.unwrap();
        server.await.unwrap();
        assert_eq!(
            *rx.borrow(),
            Focus {
                workspace: Some(4),
                window: Some(9)
            }
        );
    }
}
