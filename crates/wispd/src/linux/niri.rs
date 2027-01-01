//! Niri's newline-delimited IPC. Keep authoritative checks on the request path,
//! since the event stream may lag behind a just-dispatched action.
use super::desktop::{Output, Snapshot};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::UnixStream,
    sync::watch,
    task::JoinHandle,
    time::timeout,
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

/// Prefer the socket, then fall back to `niri msg` as before.
async fn query(command: &str) -> Result<String> {
    match read(command).await {
        Ok(data) => Ok(data),
        Err(_) => super::query("niri", &["msg", "-j", command]).await,
    }
}

pub(super) async fn snapshot() -> Result<Snapshot> {
    let (overview, outputs, windows, workspaces) = tokio::try_join!(
        query("overview-state"),
        query("outputs"),
        query("windows"),
        query("workspaces"),
    )?;
    parse(&overview, &outputs, &windows, &workspaces)
}

fn parse(overview: &str, outputs: &str, windows: &str, workspaces: &str) -> Result<Snapshot> {
    let overview: Value = serde_json::from_str(overview)?;
    let outputs: Value = serde_json::from_str(outputs)?;
    let active = outputs
        .as_object()
        .context("Missing Niri outputs")?
        .iter()
        .filter(|(_, v)| v["logical"].is_object())
        .collect::<Vec<_>>();
    let (name, first) = active.first().context("Use one unrotated output")?;
    let output = Output {
        nested: *name == "winit",
        ..serde_json::from_value(first["logical"].clone()).context("Invalid Niri output")?
    };
    let workspace = serde_json::from_str::<Vec<Value>>(workspaces)?
        .iter()
        .find(|w| w["is_focused"] == true)
        .and_then(|w| w["id"].as_u64())
        .context("No active workspace")?;
    Ok(Snapshot {
        overview: overview["is_open"] != false,
        outputs: active.len(),
        output,
        workspace,
        windows: Snapshot::windows_on(serde_json::from_str(windows)?, workspace)?,
    })
}

pub(super) async fn focus_id() -> Option<u64> {
    let data = query("focused-window").await.ok()?;
    serde_json::from_str::<Option<Value>>(&data).ok()??["id"].as_u64()
}

async fn read(command: &str) -> Result<String> {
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
        super::query(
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
        super::query(
            "niri",
            &["msg", "action", "focus-workspace", &index.to_string()],
        )
        .await?;
    }
    Ok(())
}

#[derive(Default, Debug, PartialEq)]
struct Focus {
    window: Option<u64>,
    workspace: Option<u64>,
    overview: bool,
    windows: Vec<(u64, String)>,
}

#[derive(Default)]
struct EventState {
    window: Option<u64>,
    workspace: Option<u64>,
    overview: bool,
    // Keep inactive windows too, so activating their workspace needs no new window event.
    windows: BTreeMap<u64, (Option<u64>, String)>,
}

impl EventState {
    fn update_window(&mut self, w: &Value) {
        let Some(id) = w["id"].as_u64() else { return };
        self.windows.insert(
            id,
            (
                w["workspace_id"].as_u64(),
                w["app_id"].as_str().unwrap_or_default().to_owned(),
            ),
        );
        if w["is_focused"] == true {
            self.window = Some(id);
        } else if self.window == Some(id) {
            self.window = None;
        }
    }

    fn update(&mut self, event: &Value, tx: &watch::Sender<Focus>) {
        if let Some(v) = event.get("WorkspacesChanged") {
            self.workspace = v["workspaces"]
                .as_array()
                .and_then(|ws| ws.iter().find(|w| w["is_focused"] == true)?["id"].as_u64());
        } else if let Some(windows) = event["WindowsChanged"]["windows"].as_array() {
            self.windows.clear();
            self.window = None;
            for w in windows {
                self.update_window(w);
            }
        } else if event["WorkspaceActivated"]["focused"] == true {
            self.workspace = event["WorkspaceActivated"]["id"].as_u64();
        } else if let Some(v) = event.get("WindowFocusChanged") {
            self.window = v["id"].as_u64();
        } else if let Some(v) = event.get("WindowOpenedOrChanged") {
            self.update_window(&v["window"]);
        } else if let Some(id) = event["WindowClosed"]["id"].as_u64() {
            self.windows.remove(&id);
            if self.window == Some(id) {
                self.window = None;
            }
        } else if let Some(open) = event["OverviewOpenedOrClosed"]["is_open"].as_bool() {
            self.overview = open;
        } else {
            return;
        }
        let next = Focus {
            workspace: self.workspace,
            window: self.window,
            overview: self.overview,
            windows: self
                .windows
                .iter()
                .filter(|(_, (ws, _))| ws.is_some() && *ws == self.workspace)
                .map(|(&id, (_, app))| (id, app.clone()))
                .collect(),
        };
        tx.send_if_modified(|current| {
            if *current == next {
                return false;
            }
            *current = next;
            true
        });
    }
}

pub(super) struct NiriCache {
    state: watch::Receiver<Focus>,
    task: JoinHandle<()>,
}

impl NiriCache {
    pub(super) fn start() -> Result<Self> {
        let path = socket()?;
        let (tx, state) = watch::channel(Focus::default());
        let task = tokio::spawn(async move {
            // Dropping the sender on disconnect switches this task to polling.
            let _ = subscribe(&path, &tx).await;
        });
        Ok(Self { state, task })
    }

    pub(super) async fn changed(&mut self) -> bool {
        self.state.changed().await.is_ok()
    }
}

impl Drop for NiriCache {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn subscribe(path: &Path, tx: &watch::Sender<Focus>) -> Result<()> {
    let (reply, mut lines) = request(path, json!("EventStream")).await?;
    ensure!(reply == "Handled", "Niri event stream unavailable");
    let mut state = EventState::default();
    while let Some(line) = lines.next_line().await? {
        let event = serde_json::from_str(&line)?;
        state.update(&event, tx);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    #[test]
    fn snapshot_keeps_the_active_workspace_and_flags_nested_output() {
        let logical =
            r#"{"x":0,"y":0,"width":1280,"height":800,"scale":1.0,"transform":"Flipped180"}"#;
        let outputs = format!(
            r#"{{"winit":{{"name":"winit","logical":{logical}}},"HDMI-1":{{"logical":null}}}}"#
        );
        let windows = r#"[{"id":7,"pid":1,"app_id":"foot","title":"t","is_focused":true,"workspace_id":2,"layout":{"window_size":[10,10]}},
                          {"id":8,"pid":null,"app_id":null,"title":null,"is_focused":false,"workspace_id":3}]"#;
        let workspaces = r#"[{"id":2,"is_focused":true},{"id":3,"is_focused":false}]"#;
        let snap = parse(r#"{"is_open":false}"#, &outputs, windows, workspaces).unwrap();
        assert!(!snap.overview);
        assert_eq!((snap.outputs, snap.workspace), (1, 2));
        assert!(snap.output.nested && snap.output.transform == "Flipped180");
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].layout["window_size"], json!([10, 10]));
        assert!(
            parse(r#"{"is_open":true}"#, &outputs, windows, workspaces)
                .unwrap()
                .overview
        );
        assert!(parse("{}", r#"{"DP-1":{"logical":null}}"#, "[]", workspaces).is_err());
        assert!(parse("{}", &outputs, "[]", "[]").is_err());
    }

    #[test]
    fn only_active_target_changes_wake_subscribers() {
        let (tx, mut rx) = watch::channel(Focus::default());
        let mut state = EventState::default();
        let mut send = |event: Value, changed| {
            state.update(&event, &tx);
            assert_eq!(rx.has_changed().unwrap(), changed, "{event}");
            rx.borrow_and_update();
        };
        send(json!({"WorkspaceActivated":{"id":1,"focused":true}}), true);
        let mut window = json!({"id":7,"app_id":"clock","workspace_id":1,"is_focused":true});
        send(json!({"WindowsChanged":{"windows":[window]}}), true);
        window["title"] = json!("12:34");
        window["layout"] = json!({"x":1});
        send(json!({"WindowOpenedOrChanged":{"window":window}}), false);
        send(
            json!({"WindowOpenedOrChanged":{"window":{"id":5,"app_id":"other","workspace_id":2}}}),
            false,
        );
        send(
            json!({"WindowOpenedOrChanged":{"window":{"id":3,"app_id":"dialog","workspace_id":1}}}),
            true,
        );
        window["app_id"] = json!("editor");
        send(json!({"WindowOpenedOrChanged":{"window":window}}), true);
        send(json!({"WindowFocusChanged":{"id":3}}), true);
        send(json!({"WindowClosed":{"id":7}}), true);
        send(json!({"OverviewOpenedOrClosed":{"is_open":true}}), true);
        send(json!({"OverviewOpenedOrClosed":{"is_open":true}}), false);
        send(json!({"OverviewOpenedOrClosed":{"is_open":false}}), true);
        send(json!({"WorkspaceActivated":{"id":2,"focused":true}}), true);
        assert_eq!(rx.borrow().windows, [(5, "other".into())]);
    }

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
                window: Some(9),
                ..Focus::default()
            }
        );
    }
}
