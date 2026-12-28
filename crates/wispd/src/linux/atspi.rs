//! One isolated Python interpreter per worker, with one outstanding request.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    time::timeout,
};

#[derive(Debug, PartialEq)]
pub enum AtspiOutcome {
    Safe(Value),
    Sensitive,
    Incomplete(String),
    Unavailable(String),
}

impl AtspiOutcome {
    pub fn classify(value: Value) -> Self {
        let reason = || value["reason"].as_str().unwrap_or_default().to_owned();
        if value["sensitive"] == true || value["status"] == "sensitive" {
            return Self::Sensitive;
        }
        match value.get("status") {
            Some(s) if s == "incomplete" => Self::Incomplete(reason()),
            Some(s) if s == "unavailable" => Self::Unavailable(reason()),
            status
                if status.is_none_or(|s| s == "safe")
                    && value.is_object()
                    && value.get("error").is_none()
                    && value.get("sensitive").is_none()
                    && value["accessible"].is_boolean()
                    && value["editable"].is_boolean()
                    && value["controls"].is_array() =>
            {
                Self::Safe(value)
            }
            _ => Self::Unavailable("Invalid AT-SPI observation".into()),
        }
    }
}

struct Session {
    child: Child,
    replies: Lines<BufReader<ChildStdout>>,
}

impl Session {
    fn start(script: &str) -> Result<Self> {
        let mut child = Command::new("/usr/bin/python3")
            .args(["-I", "-c", script, "--loop"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("Cannot start AT-SPI worker")?;
        let replies = BufReader::new(child.stdout.take().unwrap()).lines();
        Ok(Self { child, replies })
    }
}

pub struct AtspiWorker {
    session: Option<Session>,
    script: &'static str,
}

impl AtspiWorker {
    pub fn new() -> Self {
        Self {
            session: None,
            script: include_str!("../engine/drive/context.py"),
        }
    }

    #[cfg(test)]
    pub fn with_script(script: &'static str) -> Self {
        Self {
            session: None,
            script,
        }
    }

    /// A sensitive response must block desktop control, just like one-shot exit 10.
    pub async fn query(&mut self, scene: &Value) -> Result<Value> {
        timeout(Duration::from_millis(1500), self.exchange(scene))
            .await
            .context("AT-SPI query timed out")?
    }

    async fn exchange(&mut self, scene: &Value) -> Result<Value> {
        // Only restore the session after a complete reply. Cancellation, timeout
        // or broken pipes drop the child so the next request always starts clean.
        let mut session = match self.session.take() {
            Some(mut s) => {
                if s.child.try_wait()?.is_none() {
                    s
                } else {
                    Session::start(self.script)?
                }
            }
            _ => Session::start(self.script)?,
        };
        let mut line = serde_json::to_vec(scene)?;
        line.push(b'\n');
        session
            .child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(&line)
            .await?;
        let reply = session
            .replies
            .next_line()
            .await?
            .context("AT-SPI worker exited")?;
        let reply: Value = serde_json::from_str(&reply)?;
        ensure!(
            reply.is_object()
                && reply.get("error").is_none()
                && reply.get("status").is_none_or(|status| {
                    matches!(
                        status.as_str(),
                        Some("safe" | "sensitive" | "incomplete" | "unavailable")
                    )
                }),
            "Invalid AT-SPI observation"
        );
        self.session = Some(session);
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Run the real helper with a minimal fake accessibility tree, without
    // requiring PyGObject or a desktop session on the test machine.
    const TREE: &str = concat!(
        r#"
import sys, types
gi = types.ModuleType("gi")
gi.require_version = lambda *_: None
sys.modules["gi"] = gi
class Roles:
    def __getattr__(self, name): return name
class Node(list):
    def __bool__(self): return True
    def clear_cache(self): pass
    def get_process_id(self):
        if mode == "pid": raise RuntimeError()
        return 1
    def get_role(self):
        if mode == "frame": raise RuntimeError()
        return "FRAME" if len(self) else mode
    def get_name(self): return "test"
    def get_state_set(self): return self
    def contains(self, state): return state == "SHOWING"
    def get_child_count(self): return 2401 if mode == "budget" else len(self)
class Atspi:
    Role = StateType = Roles()
    def set_timeout(*args): pass
    def get_desktop(index):
        global mode
        mode = next(modes, "PASSWORD_TEXT")
        if mode == "missing": return None
        if mode == "error": raise RuntimeError()
        return Node([Node([Node([Node()])])])
modes = iter(["PASSWORD_TEXT", "budget", "pid", "frame", "missing", "error", "TEXT"])
sys.modules["gi.repository"] = types.SimpleNamespace(
    Atspi=Atspi, GLib=types.SimpleNamespace(Error=RuntimeError))
"#,
        include_str!("../engine/drive/context.py")
    );
    #[tokio::test]
    async fn password_field_stops_one_shot_but_loop_can_continue() {
        let script = TREE;
        assert!(
            Command::new("/usr/bin/python3")
                .args(["-I", "-c", script, "--doctor"])
                .stdin(Stdio::null())
                .status()
                .await
                .unwrap()
                .success()
        );
        let scene = json!({"output":{}, "windows":[{"pid":1,"title":"test","is_focused":true}]});
        let mut child = Command::new("/usr/bin/python3")
            .args(["-I", "-c", script])
            .stdout(Stdio::null())
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(scene.to_string().as_bytes())
            .await
            .unwrap();
        assert_eq!(child.wait().await.unwrap().code(), Some(10));

        let mut worker = AtspiWorker {
            session: None,
            script,
        };
        use AtspiOutcome::*;
        for expected in [
            Sensitive,
            Incomplete("AT-SPI traversal budget exceeded".into()),
            Incomplete("AT-SPI window inspection failed".into()),
            Incomplete("AT-SPI window inspection failed".into()),
            Unavailable("AT-SPI desktop unavailable".into()),
            Unavailable("AT-SPI desktop unavailable".into()),
            Safe(json!({"status":"safe","accessible":true,"editable":false,"controls":[]})),
        ] {
            assert_eq!(
                AtspiOutcome::classify(worker.query(&scene).await.unwrap()),
                expected
            );
        }
    }

    #[tokio::test]
    async fn invalid_replies_force_a_clean_session() {
        let mut worker = AtspiWorker::with_script(
            r#"
import json, sys
for n, line in enumerate(sys.stdin):
    reply = json.loads(line)
    print(json.dumps({"n": n} if reply == "probe" else reply), flush=True)
"#,
        );
        for invalid in [
            Value::Null,
            json!([]),
            json!({"error":"private label"}),
            json!({"status":"unknown"}),
            json!({"status":null}),
        ] {
            let error = worker.query(&invalid).await.unwrap_err();
            assert_eq!(error.to_string(), "Invalid AT-SPI observation");
            assert_eq!(worker.query(&json!("probe")).await.unwrap()["n"], 0);
        }
    }

    #[tokio::test]
    async fn persistent_worker_recovers_after_crash_and_timeout() {
        let mut worker = AtspiWorker::new();
        worker.script = r#"
import sys, json, time
assert sys.argv[1:] == ["--loop"]
for n, line in enumerate(sys.stdin):
    op = json.loads(line)
    if op == "crash": sys.exit(1)
    if op == "hang": time.sleep(30)
    print(json.dumps({"sensitive":True} if op == "password" else {"n":n}), flush=True)
"#;
        assert_eq!(
            worker.query(&json!("password")).await.unwrap()["sensitive"],
            true
        );
        assert_eq!(worker.query(&json!(null)).await.unwrap()["n"], 1);
        for op in ["crash", "hang"] {
            assert!(worker.query(&json!(op)).await.is_err());
            assert_eq!(worker.query(&json!(null)).await.unwrap()["n"], 0);
        }
    }
}
