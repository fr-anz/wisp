//! One isolated AT-SPI subprocess per worker, with one outstanding request.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    time::timeout,
};

const INSPECTION: &str = "AT-SPI window inspection failed";
const CHANGED: &str = "AT-SPI process changed during inspection";
const OVER_BUDGET: &str = "AT-SPI traversal budget exceeded";
const TIMED_OUT: &str = "AT-SPI query timed out";
const DESKTOP: &str = "AT-SPI desktop unavailable";

#[derive(Debug, PartialEq)]
pub enum AtspiOutcome {
    Safe(Value),
    Sensitive,
    Incomplete(&'static str),
    Unavailable(&'static str),
}

#[path = "atspi_worker.rs"]
mod worker;
pub use worker::run_worker;

fn safe_payload(value: &Value) -> bool {
    value.get("error").is_none()
        && value.get("sensitive").is_none()
        && value["accessible"].is_boolean()
        && value["editable"].is_boolean()
        && value["controls"].is_array()
}

impl AtspiOutcome {
    pub fn classify(value: Value) -> Self {
        let reason = || {
            [INSPECTION, CHANGED, OVER_BUDGET, TIMED_OUT, DESKTOP]
                .into_iter()
                .find(|reason| value["reason"] == *reason)
                .unwrap_or("Unknown AT-SPI failure")
        };
        if value["sensitive"] == true || value["status"] == "sensitive" {
            return Self::Sensitive;
        }
        match value.get("status") {
            Some(s) if s == "incomplete" => Self::Incomplete(reason()),
            Some(s) if s == "unavailable" => Self::Unavailable(reason()),
            status if status.is_none_or(|s| s == "safe") && safe_payload(&value) => {
                Self::Safe(value)
            }
            _ => Self::Unavailable("Invalid AT-SPI observation"),
        }
    }
}

struct Session {
    child: Child,
    replies: Lines<BufReader<ChildStdout>>,
}

impl Session {
    fn start(mut command: Command) -> Result<Self> {
        let mut child = command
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
    #[cfg(test)]
    script: Option<&'static str>,
}

impl AtspiWorker {
    pub fn new() -> Self {
        Self {
            session: None,
            #[cfg(test)]
            script: None,
        }
    }

    #[cfg(test)]
    pub fn with_script(script: &'static str) -> Self {
        Self {
            session: None,
            script: Some(script),
        }
    }

    fn start(&self) -> Result<Session> {
        #[cfg(test)]
        if let Some(script) = self.script {
            let mut command = Command::new("/usr/bin/python3");
            command.args(["-I", "-c", script, "--loop"]);
            return Session::start(command);
        }
        let mut command = Command::new(std::env::current_exe()?);
        command.arg("--internal-atspi-worker");
        Session::start(command)
    }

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
                    self.start()?
                }
            }
            _ => self.start()?,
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
            reply.get("error").is_none()
                && match reply["status"].as_str() {
                    Some("safe") => safe_payload(&reply),
                    Some("sensitive") => reply["sensitive"] == true,
                    Some("incomplete" | "unavailable") => reply["reason"].is_string(),
                    _ => false,
                },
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

    #[test]
    fn profiling_reasons_are_static_even_for_untrusted_worker_replies() {
        for reason in ["private label", "AT-SPI query timed out\nprivate label", ""] {
            assert_eq!(
                AtspiOutcome::classify(json!({"status":"incomplete", "reason":reason})),
                AtspiOutcome::Incomplete("Unknown AT-SPI failure")
            );
        }
        assert_eq!(
            AtspiOutcome::classify(json!({"status":"incomplete", "reason":TIMED_OUT})),
            AtspiOutcome::Incomplete(TIMED_OUT)
        );
    }

    #[tokio::test]
    async fn invalid_replies_force_a_clean_session() {
        let mut worker = AtspiWorker::with_script(
            r#"
import json, sys
for n, line in enumerate(sys.stdin):
    reply = json.loads(line)
    print(json.dumps({"status":"safe","accessible":False,"editable":False,"controls":[],"n":n} if reply == "probe" else reply), flush=True)
"#,
        );
        for invalid in [
            Value::Null,
            json!([]),
            json!({"error":"private label"}),
            json!({"status":"unknown"}),
            json!({"status":null}),
            json!({"status":"safe"}),
            json!({"status":"safe","sensitive":true,"accessible":false,"editable":false,"controls":[]}),
            json!({"status":"sensitive","sensitive":false}),
        ] {
            let error = worker.query(&invalid).await.unwrap_err();
            assert_eq!(error.to_string(), "Invalid AT-SPI observation");
            assert_eq!(worker.query(&json!("probe")).await.unwrap()["n"], 0);
        }
    }

    #[tokio::test]
    async fn persistent_worker_recovers_after_crash_and_timeout() {
        let mut worker = AtspiWorker::with_script(
            r#"
import sys, json, time
assert sys.argv[1:] == ["--loop"]
for n, line in enumerate(sys.stdin):
    op = json.loads(line)
    if op == "crash": sys.exit(1)
    if op == "malformed": print("{", flush=True); continue
    if op == "hang": time.sleep(30)
    print(json.dumps({"status":"sensitive","sensitive":True} if op == "password" else {"status":"safe","accessible":False,"editable":False,"controls":[],"n":n}), flush=True)
"#,
        );
        assert_eq!(
            worker.query(&json!("password")).await.unwrap()["sensitive"],
            true
        );
        assert_eq!(worker.query(&json!(null)).await.unwrap()["n"], 1);
        for op in ["crash", "malformed", "hang"] {
            assert!(worker.query(&json!(op)).await.is_err());
            assert_eq!(worker.query(&json!(null)).await.unwrap()["n"], 0);
        }
    }
}
