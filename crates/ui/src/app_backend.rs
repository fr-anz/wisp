use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::keyring;
use uuid::Uuid;
use wisp_protocol::{
    Command, ControlState, ProviderKind, ProviderStatus, SpeechMode, StatusSnapshot,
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

pub fn write(path: &Path, provider: Option<&Provider>) -> Result<()> {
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
            Self::Local => run_local_live(send),
            Self::Duplex(origin) => send(Command::LiveDuplexAt { origin }),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum LiveTurn {
    Stop(String),
    Silence,
    Continue,
}

pub fn classify_live_turn(result: Result<String>) -> Result<LiveTurn> {
    match result {
        Ok(message) if message == "Cancelled" || message.ends_with("\nCancelled") => {
            Ok(LiveTurn::Stop(message))
        }
        Ok(_) => Ok(LiveTurn::Continue),
        Err(error) => match error.to_string().as_str() {
            "Cancelled" => Ok(LiveTurn::Stop("Cancelled".into())),
            "No speech detected" => Ok(LiveTurn::Silence),
            // Only desktop task failures carry a transcript. Never retry capture or IPC failures.
            message if message.starts_with("Heard: ") => Ok(LiveTurn::Continue),
            _ => Err(error),
        },
    }
}

pub fn run_local_live(mut run: impl FnMut(Command) -> Result<String>) -> Result<String> {
    let token: Uuid = run(Command::LiveToken)?.parse()?;
    loop {
        // The control watcher displays replies and task errors as they arrive.
        match classify_live_turn(run(Command::LiveTurn { token }))? {
            LiveTurn::Stop(message) => return Ok(message),
            LiveTurn::Silence => continue,
            LiveTurn::Continue => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

pub fn send(command: Command) -> Result<String> {
    let ownership = command.default_ownership();
    wisp_protocol::request_sync(command, 0, ownership)
}

pub fn status() -> Result<StatusSnapshot> {
    wisp_protocol::status_sync()
}

pub fn watch_control(after_seq: Option<u64>) -> Result<ControlState> {
    wisp_protocol::watch_control_sync(after_seq)
}

pub(crate) fn config_home() -> Result<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .context("Set HOME or XDG_CONFIG_HOME")
}

pub fn config_dir() -> Result<PathBuf> {
    Ok(config_home()?.join("wisp"))
}

pub fn mascot_color(value: Option<&str>) -> Result<String> {
    wisp_protocol::mascot_color(&config_dir()?, value)
}

pub fn read_keep_mascot(dir: &Path) -> Result<bool> {
    let path = dir.join("keep-mascot");
    match wisp_protocol::read_settings(&path) {
        Ok(text) => match text.trim() {
            "on" => Ok(true),
            "off" => Ok(false),
            _ => anyhow::bail!("Invalid {}", path.display()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e).with_context(|| format!("Reading {}", path.display())),
    }
}

pub fn write_keep_mascot(dir: &Path, keep: bool) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    writeln!(file, "{}", if keep { "on" } else { "off" })?;
    file.as_file().sync_all()?;
    file.persist(dir.join("keep-mascot"))?;
    Ok(())
}

pub fn stored(url: &str) -> bool {
    keyring::has_secret(url)
}

pub fn clear(url: &str) -> Result<()> {
    keyring::clear_secret(url)?;
    send(Command::ReloadProvider)
        .context("Key cleared. Restart the daemon to discard any cached key.")?;
    Ok(())
}

fn store(url: &str, key: &str) -> Result<()> {
    if key.is_empty() {
        ensure!(stored(url), "Enter an API key or unlock the system keyring");
    } else {
        keyring::store_secret(url, key)?;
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
    let names = output
        .split_once("\nAvailable microphones:\n")
        .filter(|(_, names)| !names.starts_with("Unavailable ("))
        .map_or("", |(_, names)| names);
    microphone_names(names.lines(), current)
}

pub fn microphones_from_sources(
    sources: &[wisp_audio::AudioSourceInfo],
    current: &str,
) -> Vec<String> {
    microphone_names(sources.iter().map(|source| source.name.as_str()), current)
}

/// Run on a blocking settings worker. Retain the selection on discovery failure.
pub fn list_microphones(current: &str) -> Vec<String> {
    let sources = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .and_then(|runtime| runtime.block_on(wisp_audio::list_sources()).ok())
        .unwrap_or_default();
    microphones_from_sources(&sources, current)
}

fn microphone_names<'a>(names: impl Iterator<Item = &'a str>, current: &'a str) -> Vec<String> {
    let mut sources = vec!["default".to_owned()];
    for name in std::iter::once(current).chain(names) {
        if name != "none"
            && !name.ends_with(".monitor")
            && wisp_audio::validate_source_name(name).is_ok()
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
            keyring::lookup_secret(url)?
        } else {
            key
        };
        keyring::validate_api_key(&token)?;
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

pub fn valid_model(s: &str) -> bool {
    !s.trim().is_empty()
        && s.len() <= 128
        && !s
            .chars()
            .any(|c| c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
}

pub fn sign_in(path: &Path, mut run: impl FnMut(Command) -> Result<String>) -> Result<String> {
    run(Command::StatusJson).context("Start the daemon on Control first")?;
    write(path, None)?;
    run(Command::ReloadProvider)?;
    run(Command::Login { consent: true })
}

pub fn apply(
    path: &Path,
    provider: Option<&Provider>,
    key: &str,
    model: &str,
    settings: &Settings,
) -> Result<()> {
    status()?;
    if let Some(p) = provider {
        ensure!(
            valid_model(&p.model),
            "Enter a model name of up to 128 bytes"
        );
        let canonical = endpoint(&p.endpoint)?;
        if p.keyring {
            store(&canonical, key)?;
        }
    }
    write(path, provider)?;
    send(Command::ReloadProvider)?;
    if provider.is_none() {
        send(Command::Effort {
            effort: Some(settings.reasoning_effort.clone()),
        })?;
        if !model.is_empty() && chat_signed_in(&status()?.provider) {
            send(Command::Model {
                slug: Some(model.into()),
            })?;
        }
    }
    Ok(())
}

pub fn chat_signed_in(provider: &ProviderStatus) -> bool {
    !provider.busy
        && provider.kind == ProviderKind::ChatGpt
        && provider.signed_in
        && !provider.plan_use_disabled
}

fn voice_commands(settings: &Settings) -> Result<[Command; 3]> {
    let mode = match settings.speech.as_str() {
        "off" => SpeechMode::Off,
        "contextual" => SpeechMode::Contextual,
        "always" => SpeechMode::Always,
        _ => anyhow::bail!("Choose off, contextual or always"),
    };
    Ok([
        Command::Stt {
            backend: Some(settings.stt.parse()?),
        },
        Command::AudioSource {
            source: Some(settings.audio_source.clone()),
        },
        Command::Speech { mode },
    ])
}

pub fn apply_voice(settings: &Settings) -> Result<()> {
    for command in voice_commands(settings)? {
        send(command)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn keep_mascot_setting_is_private_atomic_and_validated() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("wisp");
        let path = dir.join("keep-mascot");
        assert!(read_keep_mascot(&dir)?);
        write_keep_mascot(&dir, false)?;
        assert!(!read_keep_mascot(&dir)?);
        assert_eq!(fs::read_to_string(&path)?.trim(), "off");
        let old = fs::metadata(&path)?;
        write_keep_mascot(&dir, true)?;
        let new = fs::metadata(&path)?;
        assert_ne!(old.ino(), new.ino());
        assert_eq!(new.mode() & 0o777, 0o600);
        assert!(read_keep_mascot(&dir)?);
        assert_eq!(fs::read_to_string(&path)?.trim(), "on");
        fs::write(&path, "invalid")?;
        assert!(read_keep_mascot(&dir).is_err());
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink("missing", &path)?;
        assert!(read_keep_mascot(&dir).is_err());
        Ok(())
    }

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
            assert_eq!(path.exists(), matches!(args, Command::StatusJson));
            calls.push(args);
            Ok(String::new())
        })
        .unwrap();
        assert!(matches!(
            calls.as_slice(),
            [
                Command::StatusJson,
                Command::ReloadProvider,
                Command::Login { consent: true }
            ]
        ));
    }

    #[test]
    fn live_classifies_turns_without_retrying_transport_or_capture_errors() {
        for message in ["Cancelled", "Heard: stop\nCancelled"] {
            assert_eq!(
                classify_live_turn(Ok(message.into())).unwrap(),
                LiveTurn::Stop(message.into())
            );
        }
        assert_eq!(
            classify_live_turn(Ok("Heard: hi\nHello".into())).unwrap(),
            LiveTurn::Continue
        );
        assert_eq!(
            classify_live_turn(Err(anyhow::anyhow!("Heard: open files: failed"))).unwrap(),
            LiveTurn::Continue
        );
        for message in [
            "No microphone available",
            "Disconnected",
            "Transcription failed",
        ] {
            assert_eq!(
                classify_live_turn(Err(anyhow::anyhow!(message)))
                    .unwrap_err()
                    .to_string(),
                message
            );
        }
    }

    #[test]
    fn local_live_reuses_token_after_silence_and_stops_on_cancel() {
        let mut calls = 0;
        let result = run_local_live(|command| {
            calls += 1;
            match (calls, command) {
                (1, Command::LiveToken) => Ok(Uuid::nil().to_string()),
                (2, Command::LiveTurn { token }) if token.is_nil() => {
                    anyhow::bail!("No speech detected")
                }
                (3, Command::LiveTurn { token }) if token.is_nil() => anyhow::bail!("Cancelled"),
                _ => panic!("unexpected Live request"),
            }
        });
        assert_eq!(result.unwrap(), "Cancelled");
        assert!(
            run_local_live(|cmd| {
                assert!(matches!(cmd, Command::LiveToken));
                Ok("invalid".into())
            })
            .is_err()
        );
    }

    #[test]
    fn voice_settings_are_validated_before_applying() {
        let mut settings = Settings {
            stt: "parakeet".into(),
            audio_source: "usb".into(),
            speech: "contextual".into(),
            ..Default::default()
        };
        assert!(
            matches!(voice_commands(&settings).unwrap(),[Command::Stt{backend:Some(wisp_protocol::SttBackend::Parakeet)}, Command::AudioSource{source:Some(source)},Command::Speech{mode:SpeechMode::Contextual}] if source == "usb")
        );
        settings.stt = "invalid".into();
        assert!(voice_commands(&settings).is_err());
        settings.stt = "auto".into();
        settings.speech = "invalid".into();
        assert!(voice_commands(&settings).is_err());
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
    fn preserves_selected_microphone_when_discovery_fails() {
        for reply in [
            "",
            "Microphone: usb\nAvailable microphones:\nnone",
            "Microphone: usb\nAvailable microphones:\nUnavailable (no device)\ndiagnostic",
        ] {
            assert_eq!(microphones(reply, "usb"), ["default", "usb"]);
        }
    }

    #[test]
    fn typed_microphones_keep_selection_and_filter_invalid_sources() {
        let sources = [
            "usb",
            "usb",
            "none",
            "bad name",
            "sink.monitor",
            "123",
            "mic",
        ]
        .map(|name| wisp_audio::AudioSourceInfo {
            name: name.into(),
            description: String::new(),
        });
        assert_eq!(
            microphones_from_sources(&sources, "mic"),
            ["default", "mic", "usb"]
        );
        assert_eq!(microphones_from_sources(&[], "usb"), ["default", "usb"]);
    }

    #[test]
    fn model_names_reject_control_and_direction_overrides() {
        assert!(valid_model(&"a".repeat(128)));
        assert!(valid_model("vendor/模型"));
        for name in [" ", "bad\n", "a\u{202e}b", "a\u{2066}b", &"a".repeat(129)] {
            assert!(!valid_model(name));
        }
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
                "Microphone: usb\nAvailable microphones:\nclear_voice_laptop\nusb\nnone\n123\nsink.monitor\nbad name",
                "usb"
            ),
            ["default", "usb", "clear_voice_laptop"]
        );
    }
}
