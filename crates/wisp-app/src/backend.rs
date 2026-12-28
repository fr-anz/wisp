use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::DirBuilderExt,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

pub const PRESETS: [(&str, &str, &str); 6] = [
    ("ChatGPT Subscription", "", ""),
    (
        "SubQ AI",
        "https://api.subq.ai/v1/chat/completions",
        "subq-savant-latest",
    ),
    (
        "OpenAI API",
        "https://api.openai.com/v1/chat/completions",
        "",
    ),
    (
        "OpenRouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "",
    ),
    (
        "Local Ollama / LM Studio",
        "http://127.0.0.1:11434/v1/chat/completions",
        "",
    ),
    ("Custom", "", ""),
];
pub const EFFORT: &[&str] = &["default", "low", "medium", "high", "max", "xhigh"];
pub const STT: &[&str] = &["auto", "parakeet", "whisper"];
pub const SPEECH: &[&str] = &["off", "contextual", "always"];

pub fn index(options: &[&str], value: &str) -> u32 {
    options.iter().position(|&v| v == value).unwrap_or(0) as u32
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub reasoning_effort: String,
    pub stt: String,
    pub audio_source: String,
    pub speech: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub endpoint: String,
    pub model: String,
    #[serde(default)]
    pub vision: bool,
    #[serde(default)]
    pub keyring: bool,
    pub reasoning_effort: Option<String>,
    pub max_tokens: Option<u32>,
}

impl Provider {
    pub fn preset(&self) -> usize {
        PRESETS
            .iter()
            .position(|p| !p.1.is_empty() && p.1 == self.endpoint)
            .unwrap_or(PRESETS.len() - 1)
    }
}

pub fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match wisp_protocol::read_settings(path) {
        Ok(data) => {
            Ok(Some(toml::from_str(&data).map_err(|_| {
                anyhow::anyhow!("Invalid {}", path.display())
            })?))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn write(path: &Path, provider: Option<&Provider>) -> Result<()> {
    let Some(provider) = provider else {
        return match fs::remove_file(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => Ok(result?),
        };
    };
    let dir = path.parent().context("Missing configuration directory")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(toml::to_string(provider)?.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

pub fn endpoint(input: &str) -> Result<String> {
    let url = reqwest::Url::parse(input)?;
    ensure!(
        (url.scheme() == "https"
            || (url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path().ends_with("/chat/completions")
            && url.as_str().len() <= 512
            && url.port() != Some(0),
        "Use HTTPS or loopback HTTP ending in /chat/completions, without credentials or query parameters."
    );
    Ok(url.into())
}

#[derive(Debug, PartialEq)]
pub enum LiveMode {
    Local,
    Duplex(String),
}

impl LiveMode {
    pub fn read(path: &Path) -> Result<Self> {
        #[derive(Deserialize)]
        struct LiveSettings {
            endpoint: Option<String>,
        }
        let Some(settings) = read::<LiveSettings>(path)? else {
            return Ok(Self::Local);
        };
        let raw = settings
            .endpoint
            .as_deref()
            .unwrap_or(wisp_protocol::LIVE_ENDPOINT);
        let mut url = reqwest::Url::parse(raw).context("Invalid Live endpoint")?;
        if url.scheme() == "https" {
            url.set_scheme("wss")
                .map_err(|_| anyhow::anyhow!("Invalid Live endpoint"))?;
        }
        ensure!(
            matches!(url.scheme(), "ws" | "wss")
                && url.username().is_empty()
                && url.password().is_none(),
            "Invalid Live endpoint"
        );
        // Never display credentials, paths or query strings in the confirmation.
        Ok(Self::Duplex(url.origin().ascii_serialization()))
    }

    pub fn start(self) -> Result<String> {
        match self {
            Self::Local => cli(&["live", "--local"]),
            Self::Duplex(origin) => run_cli(&["live", "--duplex"], Some(&origin)),
        }
    }
}

pub fn cli(args: &[&str]) -> Result<String> {
    run_cli(args, None)
}

fn run_cli(args: &[&str], confirmed_origin: Option<&str>) -> Result<String> {
    let sibling = std::env::current_exe()?.with_file_name("wisp");
    let mut command = Command::new(if sibling.is_file() {
        sibling
    } else {
        "wisp".into()
    });
    if let Some(origin) = confirmed_origin {
        command.env(wisp_protocol::LIVE_CONFIRMATION_ENV, origin);
    }
    let output = command
        .args(args)
        .output()
        .context("Could not launch wisp")?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn secret(action: &str, url: &str) -> Command {
    let mut cmd = crate::system::helper("secret-tool");
    cmd.arg(action);
    if action == "store" {
        cmd.arg("--label=Wisp model provider");
    }
    cmd.args(["application", "wisp", "endpoint", url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

pub fn stored(url: &str) -> bool {
    secret("lookup", url).status().is_ok_and(|s| s.success())
}

pub fn clear(url: &str) -> Result<()> {
    ensure!(
        secret("clear", url).status()?.success(),
        "Could not clear the saved key"
    );
    cli(&["reload-provider"])
        .context("Key cleared. Restart the daemon to discard any cached key.")?;
    Ok(())
}

fn store(url: &str, key: &str) -> Result<()> {
    if key.is_empty() {
        ensure!(stored(url), "Enter an API key or unlock the system keyring");
    } else {
        ensure!(
            key.len() <= 4096 && key.bytes().all(|c| c.is_ascii_graphic()),
            "Invalid API key format"
        );
        let mut child = secret("store", url)
            .stdin(Stdio::piped())
            .spawn()
            .context("Install secret-tool to store API keys")?;
        let written = child.stdin.take().unwrap().write_all(key.as_bytes());
        let status = child.wait()?;
        ensure!(
            written.is_ok() && status.success(),
            "Could not save key. Unlock the system keyring."
        );
    }
    Ok(())
}

pub fn models(output: &str, chat: bool) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            let text = line.strip_prefix("* ").unwrap_or(line).trim();
            if chat {
                Some(text.strip_suffix(')')?.rsplit_once(" (")?.1)
            } else {
                Some(text)
            }
        })
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn microphones(output: &str, current: &str) -> Vec<String> {
    let mut sources = vec!["default".to_owned()];
    for name in std::iter::once(current).chain(
        output
            .lines()
            .filter_map(|line| line.split_whitespace().nth(1)),
    ) {
        if !matches!(name, "" | "none")
            && !name.starts_with("Unavailable")
            && !sources.iter().any(|s| s == name)
        {
            sources.push(name.into());
        }
    }
    sources
}

// The daemon intentionally returns the configured model even on discovery failure.
// Probe drafts and explicit connection tests directly so errors are visible.
pub fn catalog(url: &str, keyring: bool, key: String) -> Result<Vec<String>> {
    let canonical = endpoint(url)?;
    let url = canonical.as_str();
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .build()?;
    let mut request = client.get(reqwest::Url::parse(url)?.join("../models")?);
    if keyring {
        let token = if key.is_empty() {
            let output = secret("lookup", url).stdout(Stdio::piped()).output()?;
            ensure!(
                output.status.success(),
                "Enter an API key or unlock the system keyring"
            );
            String::from_utf8(output.stdout)?.trim().to_owned()
        } else {
            key
        };
        ensure!(!token.is_empty(), "Missing API key");
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .context("Could not reach the model catalog")?;
    ensure!(
        response.status().is_success(),
        "Model catalog returned {}",
        response.status()
    );
    let mut bytes = Vec::new();
    response.take(1_048_577).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 1_048_576, "Catalog exceeds 1 MiB");
    let data: serde_json::Value = serde_json::from_slice(&bytes)?;
    Ok(data["data"]
        .as_array()
        .context("Missing model list")?
        .iter()
        .filter_map(|m| m["id"].as_str())
        .filter(|s| valid_model(s))
        .map(str::to_owned)
        .collect())
}

fn valid_model(s: &str) -> bool {
    !s.trim().is_empty()
        && s.len() <= 128
        && !s
            .chars()
            .any(|c| c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
}

pub fn sign_in(path: &Path, mut run: impl FnMut(&[&str]) -> Result<String>) -> Result<String> {
    run(&["status"]).context("Start the daemon on Control first")?;
    write(path, None)?;
    run(&["reload-provider"])?;
    run(&["login", "--consent"])
}

pub fn apply(
    path: &Path,
    provider: Option<&Provider>,
    key: &str,
    model: &str,
    settings: &Settings,
) -> Result<()> {
    cli(&["status"])?;
    if let Some(p) = provider {
        ensure!(
            valid_model(&p.model),
            "Enter a model name of up to 128 bytes"
        );
        if p.keyring {
            store(&p.endpoint, key)?;
        }
    }
    write(path, provider)?;
    let status = cli(&["reload-provider"])?;
    if provider.is_none() {
        cli(&["effort", &settings.reasoning_effort])?;
        if !model.is_empty()
            && status.starts_with("ChatGPT signed in")
            && !status.contains("plan use disabled")
        {
            cli(&["model", model])?;
        }
    }
    Ok(())
}

pub fn apply_voice(settings: &Settings) -> Result<()> {
    cli(&["stt", &settings.stt])?;
    cli(&["mic", &settings.audio_source])?;
    cli(&["speech", &settings.speech])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn live_preview_uses_config_presence_and_only_discloses_origin() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("live.toml");
        assert_eq!(LiveMode::read(&path)?, LiveMode::Local);
        fs::write(&path, "")?;
        assert_eq!(
            LiveMode::read(&path)?,
            LiveMode::Duplex("wss://generativelanguage.googleapis.com".into())
        );
        for (endpoint, origin) in [
            (
                "ws://127.0.0.1:8181/stream?token=private",
                "ws://127.0.0.1:8181",
            ),
            ("https://example.org/private", "wss://example.org"),
        ] {
            fs::write(&path, format!("endpoint='{endpoint}'"))?;
            assert_eq!(LiveMode::read(&path)?, LiveMode::Duplex(origin.into()));
        }
        for invalid in ["endpoint=", "endpoint='wss://user:private@example.org'"] {
            fs::write(&path, invalid)?;
            let error = LiveMode::read(&path).unwrap_err();
            assert!(!error.to_string().contains("private"));
        }
        Ok(())
    }

    #[test]
    fn detects_saved_presets_and_custom_endpoints() {
        for (i, (_, url, _)) in PRESETS.iter().enumerate().skip(1) {
            let url = if url.is_empty() {
                "https://example.org/v1/chat/completions"
            } else {
                url
            };
            let p: Provider = toml::from_str(&format!("endpoint='{url}'\nmodel='test'")).unwrap();
            assert_eq!(p.preset(), i);
            assert_eq!(endpoint(url).unwrap(), url);
        }
        for invalid in [
            "http://example.org/v1/chat/completions",
            "file:///chat/completions",
            "https://example.org:0/chat/completions",
            "https://example.org/chat/completions?query",
            "https://example.org/chat/completions#fragment",
        ] {
            assert!(endpoint(invalid).is_err());
        }
        assert!(endpoint("https://user:pass@example.org/v1/chat/completions").is_err());
    }

    #[test]
    fn private_atomic_roundtrip_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wisp/provider.toml");
        let mut p:Provider=toml::from_str("endpoint='https://api.subq.ai/v1/chat/completions'\nmodel='old'\nmax_tokens=128\nkeyring=true").unwrap();
        write(&path, Some(&p)).unwrap();
        let original = fs::metadata(&path).unwrap();
        p.model = "subq-savant-latest".into();
        write(&path, Some(&p)).unwrap();
        let replacement = fs::metadata(&path).unwrap();
        assert_ne!(original.ino(), replacement.ino());
        assert_eq!(replacement.mode() & 0o777, 0o600);
        assert_eq!(read::<Provider>(&path).unwrap(), Some(p));
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("api_key"));
        assert!(toml::from_str::<Provider>(&format!("{raw}\napi_key='dummy-secret'")).is_err());
        write(&path, None).unwrap();
        write(&path, None).unwrap();
        assert!(read::<Provider>(&path).unwrap().is_none());
    }

    #[test]
    fn sign_in_switches_provider_before_login() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("provider.toml");
        fs::write(&path, "draft").unwrap();
        assert!(sign_in(&path, |_| anyhow::bail!("offline")).is_err());
        assert!(path.exists());
        let mut calls = vec![];
        sign_in(&path, |args| {
            assert_eq!(path.exists(), args == ["status"]);
            calls.push(args.join(" "));
            Ok(String::new())
        })
        .unwrap();
        assert_eq!(calls, ["status", "reload-provider", "login --consent"]);
    }

    #[test]
    fn parses_catalogs() {
        assert_eq!(
            models("* subq-savant-latest\n  subq-savant-1.5", false),
            ["subq-savant-latest", "subq-savant-1.5"]
        );
        assert_eq!(
            models("* Display (slug)\n  Other (preview) (other)", true),
            ["slug", "other"]
        );
    }

    #[test]
    fn maps_voice_and_effort() {
        for options in [EFFORT, STT, SPEECH] {
            for (i, name) in options.iter().enumerate() {
                assert_eq!(index(options, name), i as u32);
            }
        }
        assert_eq!(index(EFFORT, "low"), 1);
        assert_eq!(index(STT, "whisper"), 2);
        assert_eq!(index(SPEECH, "contextual"), 1);
        assert_eq!(
            microphones(
                "1\tclear_voice_laptop\tPipeWire\n2\tusb\tPipeWire\n3\tnone",
                "usb"
            ),
            ["default", "usb", "clear_voice_laptop"]
        );
    }
}
