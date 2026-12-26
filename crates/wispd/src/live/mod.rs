pub mod gemini;

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env, fs,
    net::IpAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{process::Command, time::timeout};

use wisp_protocol::LIVE_ENDPOINT as ENDPOINT;

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LiveConfig {
    pub provider: String,
    pub model: String,
    pub voice: Option<String>,
    pub fps: f32,
    pub keyring: bool,
    pub endpoint: Option<String>,
}

impl Default for LiveConfig {
    fn default() -> Self {
        Self {
            provider: "gemini".into(),
            model: "gemini-live-duplex-1".into(),
            voice: None,
            fps: 1.,
            keyring: true,
            endpoint: None,
        }
    }
}

impl LiveConfig {
    pub fn load() -> Result<Self> {
        let base = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .context("Missing config directory")?;
        ensure!(base.is_absolute(), "Expected absolute config directory");
        Self::read(&base.join("wisp/live.toml"))
    }

    fn read(path: &Path) -> Result<Self> {
        let mut cfg: Self = match fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e.into()),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&mut self) -> Result<()> {
        ensure!(self.provider == "gemini", "Unsupported live provider");
        ensure!(
            self.model.starts_with("gemini-")
                && self.model.len() > 7
                && self.model.len() <= 128
                && self
                    .model
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
            "Invalid model"
        );
        if let Some(voice) = &self.voice {
            ensure!(safe(voice, 64), "Invalid voice");
        }
        ensure!(self.fps.is_finite(), "Invalid frame rate");
        self.fps = self.fps.clamp(0.2, 4.);
        self.url()?;
        Ok(())
    }

    pub fn check_origin(&self, expected: &str) -> Result<()> {
        ensure!(
            self.url()?.origin().ascii_serialization() == expected,
            "Live endpoint changed. Check live.toml and start Live again."
        );
        Ok(())
    }

    fn url(&self) -> Result<Url> {
        let raw = self.endpoint.as_deref().unwrap_or(ENDPOINT);
        ensure!(safe(raw, 2048), "Invalid endpoint");
        let mut url = Url::parse(raw)?;
        let host = url.host_str().context("Missing endpoint host")?;
        let local = host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
                && !url
                    .query_pairs()
                    .any(|(k, _)| k.eq_ignore_ascii_case("key")),
            "Invalid endpoint"
        );
        match url.scheme() {
            "https" => url
                .set_scheme("wss")
                .map_err(|_| anyhow::anyhow!("Invalid endpoint"))?,
            "wss" => (),
            "ws" if local => (),
            _ => anyhow::bail!("Live endpoint requires WSS outside loopback"),
        }
        Ok(url)
    }

    async fn api_key(&self) -> Result<String> {
        let key = if self.keyring {
            let output = timeout(
                Duration::from_secs(10),
                Command::new("secret-tool")
                    .args(["lookup", "application", "wisp", "live", "gemini"])
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .context("Keyring timeout")??;
            ensure!(output.status.success(), "Gemini key lookup failed");
            String::from_utf8(output.stdout).map_err(|_| anyhow::anyhow!("Invalid Gemini key"))?
        } else {
            env::var("GEMINI_API_KEY").map_err(|_| anyhow::anyhow!("Missing GEMINI_API_KEY"))?
        };
        ensure!(safe(key.trim(), 4096), "Invalid Gemini key");
        Ok(key.trim().into())
    }
}

#[derive(Debug, PartialEq)]
pub struct LiveToolCall {
    pub id: String,
    pub name: String,
    pub step_command: String,
}

#[derive(Debug, PartialEq)]
pub enum LiveEvent {
    Ready,
    ToolCall(LiveToolCall),
    TextDelta(String),
    AudioChunk { mime_type: String, pcm: Vec<u8> },
    Interrupted,
    TurnComplete,
    Error(String),
}

fn safe(s: &str, limit: usize) -> bool {
    !s.trim().is_empty()
        && s.len() <= limit
        && !s
            .chars()
            .any(|c| c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
}

// Keep these bounds and command spellings aligned with engine::drive::Step::parse.
const KEYS: &[&str] = &[
    "Return",
    "Escape",
    "Tab",
    "Shift+Tab",
    "BackSpace",
    "Delete",
    "Space",
    "Up",
    "Down",
    "Left",
    "Right",
    "Page_Up",
    "Page_Down",
    "Home",
    "End",
    "F1",
    "F2",
    "F3",
    "F4",
    "F5",
    "F6",
    "F7",
    "F8",
    "F9",
    "F10",
    "F11",
    "F12",
    "Ctrl+a",
    "Ctrl+c",
    "Ctrl+v",
    "Ctrl+x",
    "Ctrl+z",
    "Ctrl+Shift+z",
    "Ctrl+y",
    "Ctrl+f",
    "Ctrl+l",
    "Ctrl+t",
    "Ctrl+w",
    "Ctrl+r",
    "Ctrl+n",
    "Ctrl+s",
    "Ctrl+k",
    "Ctrl+Tab",
    "Ctrl+Shift+Tab",
    "Alt+Left",
    "Alt+Right",
];

// Declaration order also defines the positional arguments of the Wisp command.
const TOOLS: &[(&str, &str, &[&str])] = &[
    ("click", "click", &["x", "y"]),
    ("double_click", "double", &["x", "y"]),
    ("right_click", "right", &["x", "y"]),
    ("move_pointer", "move", &["x", "y"]),
    ("drag", "drag", &["x", "y", "to_x", "to_y"]),
    ("scroll", "scroll", &["x", "y", "count"]),
    ("type_text", "type", &["text"]),
    ("submit_text", "submit", &["text"]),
    ("press_key", "key", &["key"]),
    ("focus_window", "focus", &["id"]),
    ("switch_workspace", "workspace", &["workspace"]),
    ("launch_app", "launch", &["app"]),
    ("wait", "wait", &[]),
];

fn function_declarations() -> Vec<Value> {
    TOOLS.iter().map(|&(name,_,fields)| {
        let mut props = json!({});
        for &field in fields {
            props[field] = match field {
                "x"|"y"|"to_x"|"to_y" => json!({"type":"INTEGER","minimum":0,"maximum":999}),
                "count" => json!({"type":"INTEGER","minimum":-5,"maximum":5,"description":"Nonzero scroll count"}),
                "workspace" => json!({"type":"INTEGER","minimum":1,"maximum":99}),
                "id" => json!({"type":"INTEGER","minimum":0}),
                "key" => json!({"type":"STRING","enum":KEYS}),
                "text" => json!({"type":"STRING","description":"Single line, 1 to 512 UTF-8 bytes"}),
                "app" => json!({"type":"STRING","description":"Application ID, up to 64 ASCII letters, digits, dots, underscores or hyphens"}),
                _ => unreachable!(),
            };
        }
        json!({"name":name,"parameters":{"type":"OBJECT","properties":props,"required":fields}})
    }).collect()
}

impl LiveToolCall {
    fn parse(call: &Value) -> Result<Self> {
        let id = call["id"]
            .as_str()
            .filter(|s| safe(s, 256))
            .context("Invalid call ID")?;
        let name = call["name"].as_str().context("Missing tool name")?;
        let &(_, command, fields) = TOOLS
            .iter()
            .find(|t| t.0 == name)
            .context("Unknown desktop tool")?;
        let empty = json!({});
        let args = call
            .get("args")
            .unwrap_or(&empty)
            .as_object()
            .context("Expected object arguments")?;
        ensure!(args.len() == fields.len(), "Wrong argument count");
        let mut step = command.to_owned();
        for &field in fields {
            let value = args.get(field).context("Missing tool argument")?;
            let valid = match field {
                "x" | "y" | "to_x" | "to_y" => value.as_u64().is_some_and(|n| n < 1000),
                "count" => matches!(value.as_i64(), Some(-5..=-1 | 1..=5)),
                "workspace" => matches!(value.as_u64(), Some(1..=99)),
                "id" => value.is_u64(),
                "key" => value.as_str().is_some_and(|s| KEYS.contains(&s)),
                "text" => value.as_str().is_some_and(|s| safe(s, 512)),
                "app" => value.as_str().is_some_and(|s| {
                    s.len() <= 64
                        && s.bytes().any(|c| c.is_ascii_alphanumeric())
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                }),
                _ => unreachable!(),
            };
            ensure!(valid, "Invalid {field} argument");
            step.push(' ');
            if let Some(s) = value.as_str() {
                step.push_str(s);
            } else {
                step.push_str(&value.to_string());
            }
        }
        Ok(Self {
            id: id.into(),
            name: name.into(),
            step_command: step,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_and_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("live.toml");
        let cfg = LiveConfig::read(&path)?;
        assert_eq!(cfg.provider, "gemini");
        assert_eq!(cfg.model, "gemini-live-duplex-1");
        assert!(cfg.keyring && cfg.voice.is_none());
        assert_eq!(cfg.fps, 1.);
        assert_eq!(cfg.url()?.as_str(), ENDPOINT);
        fs::write(
            &path,
            "model='gemini-live-1'\nvoice='Kore'\nfps=10.0\nkeyring=false\nendpoint='https://example.org/ws'",
        )?;
        let mut cfg = LiveConfig::read(&path)?;
        assert_eq!(cfg.voice.as_deref(), Some("Kore"));
        assert_eq!(cfg.fps, 4.);
        assert!(!cfg.keyring);
        assert_eq!(cfg.url()?.scheme(), "wss");
        cfg.check_origin("wss://example.org")?;
        assert!(cfg.check_origin("wss://example.org:8443").is_err());
        cfg.fps = -1.;
        cfg.endpoint = Some("ws://[::1]:8080".into());
        cfg.validate()?;
        assert_eq!(cfg.fps, 0.2);
        Ok(())
    }

    #[test]
    fn rejects_invalid_config() {
        for input in [
            "provider='other'",
            "model='../evil'",
            "model='gemini-1?key=x'",
            "voice=''",
            "fps=nan",
            "fps=inf",
            "endpoint='ws://example.org'",
            "endpoint='ws://127.0.0.1.example.org'",
            "endpoint='http://localhost'",
            "endpoint='wss://user@example.org'",
            "endpoint='wss://example.org?key=x'",
        ] {
            assert!(
                toml::from_str::<LiveConfig>(input)
                    .unwrap()
                    .validate()
                    .is_err(),
                "{input}"
            );
        }
    }

    fn call(name: &str, args: Value) -> Result<LiveToolCall> {
        LiveToolCall::parse(&json!({"id":"test","name":name,"args":args}))
    }

    #[test]
    fn declared_actions_translate_to_wisp() -> Result<()> {
        let cases = [
            ("click", json!({"x":500,"y":300}), "click 500 300"),
            ("double_click", json!({"x":0,"y":999}), "double 0 999"),
            ("right_click", json!({"x":1,"y":2}), "right 1 2"),
            ("move_pointer", json!({"x":1,"y":2}), "move 1 2"),
            (
                "drag",
                json!({"x":1,"y":2,"to_x":3,"to_y":4}),
                "drag 1 2 3 4",
            ),
            ("scroll", json!({"x":1,"y":2,"count":-5}), "scroll 1 2 -5"),
            (
                "type_text",
                json!({"text":"hello world"}),
                "type hello world",
            ),
            ("submit_text", json!({"text":"cats"}), "submit cats"),
            (
                "press_key",
                json!({"key":"Ctrl+Shift+Tab"}),
                "key Ctrl+Shift+Tab",
            ),
            ("focus_window", json!({"id":42}), "focus 42"),
            ("switch_workspace", json!({"workspace":99}), "workspace 99"),
            (
                "launch_app",
                json!({"app":"org.gnome.Console"}),
                "launch org.gnome.Console",
            ),
            ("wait", json!({}), "wait"),
        ];
        let declarations = function_declarations();
        assert_eq!(declarations.len(), cases.len());
        for (name, args, expected) in cases {
            let params = &declarations.iter().find(|d| d["name"] == name).unwrap()["parameters"];
            assert_eq!(
                params["required"].as_array().unwrap().len(),
                args.as_object().unwrap().len()
            );
            for arg in args.as_object().unwrap().keys() {
                assert!(params["required"].as_array().unwrap().contains(&json!(arg)));
                assert!(params["properties"][arg]["type"].is_string());
            }
            assert_eq!(call(name, args)?.step_command, expected);
        }
        Ok(())
    }

    #[test]
    fn rejects_unsafe_or_malformed_actions() {
        for (name, args) in [
            ("click", json!({"x":1000,"y":0})),
            ("click", json!({"x":0,"y":-1})),
            ("click", json!({"x":1.5,"y":0})),
            ("click", json!({"x":"1","y":0})),
            ("click", json!({"x":0})),
            ("wait", json!({"extra":true})),
            ("drag", json!({"x":1,"y":2,"to_x":1000,"to_y":4})),
            ("scroll", json!({"x":1,"y":2,"count":0})),
            ("scroll", json!({"x":1,"y":2,"count":6})),
            ("type_text", json!({"text":"hello\nwait"})),
            ("submit_text", json!({"text":"\u{202e}abc"})),
            ("type_text", json!({"text":"a".repeat(513)})),
            ("press_key", json!({"key":"Alt+F4"})),
            ("launch_app", json!({"app":"x;shutdown"})),
            ("switch_workspace", json!({"workspace":100})),
            ("focus_window", json!({"id":-1})),
            ("shell", json!({})),
        ] {
            assert!(call(name, args).is_err(), "{name}");
        }
    }
}
