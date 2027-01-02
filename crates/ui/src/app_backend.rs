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
    safe_message::SafeMessage,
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
    let url = reqwest::Url::parse(input).context(SafeMessage::PROVIDER_URL)?;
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
        SafeMessage::PROVIDER_URL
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

pub fn error_notice(error: &anyhow::Error) -> String {
    if let Some(remote) = error.downcast_ref::<wisp_protocol::CommandError>() {
        return remote.display.clone();
    }
    // The daemon's own text has build IDs, which the filter would hide.
    if error
        .downcast_ref::<wisp_protocol::BuildMismatch>()
        .is_some()
    {
        return "Error: Wisp was updated. Restart it to continue.".into();
    }
    if let Some(message) = error.downcast_ref::<SafeMessage>() {
        return format!("Error: {message}");
    }
    if let Some(combined) = error.downcast_ref::<SignInNotice>() {
        return combined.0.clone();
    }
    wisp_protocol::privacy::filtered_error(&error.to_string())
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

#[derive(Clone, Copy)]
pub enum Toggle {
    KeepMascot,
    ShowHeard,
    AnimateMascot,
}

impl Toggle {
    fn filename(self) -> &'static str {
        match self {
            Self::KeepMascot => "keep-mascot",
            Self::ShowHeard => "show-heard",
            Self::AnimateMascot => "animate-mascot",
        }
    }
}

pub fn read_toggle(dir: &Path, setting: Toggle) -> Result<bool> {
    let path = dir.join(setting.filename());
    match wisp_protocol::read_settings(&path) {
        Ok(text) => match text.trim() {
            "on" => Ok(true),
            "off" => Ok(false),
            _ => anyhow::bail!("Invalid {} setting. Use on or off.", setting.filename()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(!matches!(setting, Toggle::ShowHeard))
        }
        Err(e) => Err(e).with_context(|| format!("Reading the {} setting", setting.filename())),
    }
}

pub fn write_toggle(dir: &Path, setting: Toggle, enabled: bool) -> Result<()> {
    write_setting(dir, setting.filename(), if enabled { "on" } else { "off" })
}

/// Mascot movement speed in percent.
pub fn read_mascot_speed(dir: &Path) -> Result<u32> {
    match wisp_protocol::read_settings(&dir.join("mascot-speed")) {
        Ok(text) => text
            .trim()
            .parse()
            .ok()
            .filter(|speed| wisp_protocol::MASCOT_SPEEDS.contains(speed))
            .context("Invalid mascot-speed setting. Use a number from 50 to 200."),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(100),
        Err(e) => Err(e).context("Reading the mascot-speed setting"),
    }
}

pub fn write_mascot_speed(dir: &Path, speed: u32) -> Result<()> {
    write_setting(dir, "mascot-speed", &speed.to_string())
}

fn write_setting(dir: &Path, name: &str, value: &str) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    writeln!(file, "{value}")?;
    file.as_file().sync_all()?;
    file.persist(dir.join(name))?;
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
        ensure!(stored(url), SafeMessage::KEYRING_PROMPT);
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

    // A named hard link survives process death during browser login. Recover it
    // unless a newer regular provider file has replaced the interrupted choice.
    let backup = path.with_extension("toml.sign-in-backup");
    match fs::symlink_metadata(&backup) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "Check provider.toml.sign-in-backup: expected a regular file"
            );
            match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_file() => {
                    fs::remove_file(&backup).context("Couldn't clear the old sign-in backup")?;
                }
                Ok(_) => anyhow::bail!("Move provider.toml aside before trying sign-in again"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::rename(&backup, path).context("Couldn't recover your previous provider")?;
                }
                Err(e) => return Err(e).context("Couldn't check your provider settings"),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e).context("Couldn't check the sign-in backup"),
    }
    let saved = match fs::hard_link(path, &backup) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.try_exists()? => false,
        Err(e) => return Err(e).context("Couldn't keep a copy of your provider settings"),
    };
    let result = (|| {
        write(path, None).context("Couldn't switch providers")?;
        run(Command::ReloadProvider)?;
        let message = run(Command::Login { consent: true })?;
        if saved {
            fs::remove_file(&backup).context("Couldn't finish sign-in")?;
        }
        Ok(message)
    })();
    match result {
        Ok(message) => Ok(message),
        Err(error) => {
            let restored = if saved {
                fs::rename(&backup, path).context(
                    "Restore provider.toml.sign-in-backup to provider.toml before retrying",
                )
            } else {
                write(path, None).context("Couldn't restore the previous settings")
            };
            Err(sign_in_error(error, restored, run(Command::ReloadProvider)))
        }
    }
}

// Keep already filtered messages distinct from raw diagnostics when sign-in
// and recovery both fail.
#[derive(Debug)]
struct SignInNotice(String);

impl std::fmt::Display for SignInNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for SignInNotice {}

fn sign_in_error(
    error: anyhow::Error,
    restored: Result<()>,
    reloaded: Result<String>,
) -> anyhow::Error {
    if restored.is_ok() && reloaded.is_ok() {
        return error;
    }
    let mut message = error_notice(&error);
    if let Err(error) = restored {
        message.push_str(&format!(
            "; {}",
            error_notice(&error).trim_start_matches("Error: ")
        ));
    }
    if let Err(error) = reloaded {
        message.push_str(&format!(
            "; couldn't reload the previous provider: {}",
            error_notice(&error).trim_start_matches("Error: ")
        ));
    }
    SignInNotice(message).into()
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

fn voice_command(settings: &Settings) -> Result<Command> {
    let mode = match settings.speech.as_str() {
        "off" => SpeechMode::Off,
        "contextual" => SpeechMode::Contextual,
        "always" => SpeechMode::Always,
        _ => anyhow::bail!("Choose off, contextual or always"),
    };
    Ok(Command::VoiceSettings {
        stt: settings.stt.parse()?,
        audio_source: settings.audio_source.clone(),
        speech: mode,
    })
}

pub fn apply_voice(settings: &Settings) -> Result<()> {
    send(voice_command(settings)?)?;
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
        assert!(read_toggle(&dir, Toggle::KeepMascot)?);
        write_toggle(&dir, Toggle::KeepMascot, false)?;
        assert!(!read_toggle(&dir, Toggle::KeepMascot)?);
        assert_eq!(fs::read_to_string(&path)?.trim(), "off");
        let old = fs::metadata(&path)?;
        write_toggle(&dir, Toggle::KeepMascot, true)?;
        let new = fs::metadata(&path)?;
        assert_ne!(old.ino(), new.ino());
        assert_eq!(new.mode() & 0o777, 0o600);
        assert!(read_toggle(&dir, Toggle::KeepMascot)?);
        assert_eq!(fs::read_to_string(&path)?.trim(), "on");
        fs::write(&path, "invalid")?;
        assert!(read_toggle(&dir, Toggle::KeepMascot).is_err());
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink("missing", &path)?;
        assert!(read_toggle(&dir, Toggle::KeepMascot).is_err());
        Ok(())
    }

    #[test]
    fn motion_settings_default_to_today_and_are_kept_separately() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("wisp");
        assert!(read_toggle(&dir, Toggle::AnimateMascot)?);
        assert_eq!(read_mascot_speed(&dir)?, 100);
        for speed in [50, 200] {
            write_mascot_speed(&dir, speed)?;
            write_toggle(&dir, Toggle::AnimateMascot, false)?;
            write_toggle(&dir, Toggle::AnimateMascot, true)?;
            assert_eq!(read_mascot_speed(&dir)?, speed);
        }
        for invalid in ["", "49", "201", "-100", "1.5", "fast"] {
            fs::write(dir.join("mascot-speed"), invalid)?;
            assert!(read_mascot_speed(&dir).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn heard_setting_defaults_off_and_uses_private_atomic_files() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("wisp");
        let path = dir.join("show-heard");
        assert!(!read_toggle(&dir, Toggle::ShowHeard)?);
        write_toggle(&dir, Toggle::ShowHeard, true)?;
        assert!(read_toggle(&dir, Toggle::ShowHeard)?);
        assert_eq!(fs::read_to_string(&path)?, "on\n");
        let old = fs::metadata(&path)?;
        write_toggle(&dir, Toggle::ShowHeard, false)?;
        assert!(!read_toggle(&dir, Toggle::ShowHeard)?);
        let new = fs::metadata(&path)?;
        assert_ne!(old.ino(), new.ino());
        assert_eq!(new.mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&path)?, "off\n");
        for invalid in ["", "true", "ON", "on\noff"] {
            fs::write(&path, invalid)?;
            assert!(read_toggle(&dir, Toggle::ShowHeard).is_err());
        }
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
    fn local_settings_errors_show_only_recovery_advice() {
        for (error, message) in [
            (
                endpoint("https://example.org/chat/completions?token=planted-token").unwrap_err(),
                SafeMessage::PROVIDER_URL,
            ),
            (
                keyring::validate_api_key("bad token=planted-token").unwrap_err(),
                SafeMessage::INVALID_API_KEY,
            ),
        ] {
            assert_eq!(error_notice(&error), format!("Error: {message}"));
        }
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
    fn sign_in_status_failure_leaves_both_files_alone_and_makes_one_request() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("provider.toml");
        let backup = path.with_extension("toml.sign-in-backup");
        for pending_backup in [false, true] {
            fs::write(&path, "current provider")?;
            if pending_backup {
                fs::write(&backup, "previous provider")?;
            }
            let mut calls = 0;
            let error = sign_in(&path, |command| {
                calls += 1;
                assert!(matches!(command, Command::StatusJson));
                anyhow::bail!("offline")
            })
            .unwrap_err();
            assert_eq!(error.to_string(), "Start the daemon on Control first");
            assert_eq!(calls, 1);
            assert_eq!(fs::read(&path)?, b"current provider");
            if pending_backup {
                assert_eq!(fs::read(&backup)?, b"previous provider");
            } else {
                assert!(!backup.exists());
            }
        }
        Ok(())
    }

    #[test]
    fn sign_in_restores_exact_provider_and_reloads_after_each_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("provider.toml");
        let backup = path.with_extension("toml.sign-in-backup");
        let original = b"# preserve comments and formatting\nmodel = 'old'\n";
        for (failure, message) in [(2, "reload failed"), (3, "login failed"), (3, "Cancelled")] {
            fs::write(&path, original)?;
            let mut calls = Vec::new();
            let error = sign_in(&path, |command| {
                calls.push(command.clone());
                if calls.len() == failure {
                    anyhow::bail!("{message}");
                }
                if matches!(command, Command::ReloadProvider) && calls.len() > failure {
                    assert_eq!(fs::read(&path)?, original);
                }
                Ok(String::new())
            })
            .unwrap_err();
            assert!(format!("{error:#}").contains(message));
            assert_eq!(fs::read(&path)?, original);
            assert!(!backup.exists());
            assert_eq!(calls.len(), failure + 1);
            assert!(matches!(calls.last(), Some(Command::ReloadProvider)));
        }
        Ok(())
    }

    #[test]
    fn sign_in_switches_provider_before_login_and_keeps_backup_until_success() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("provider.toml");
        let backup = path.with_extension("toml.sign-in-backup");
        let original = b"original provider bytes";
        fs::write(&path, original)?;
        let mut calls = Vec::new();
        let message = sign_in(&path, |command| {
            if matches!(command, Command::StatusJson) {
                assert_eq!(fs::read(&path)?, original);
            } else {
                assert!(!path.exists());
                assert_eq!(fs::read(&backup)?, original);
            }
            calls.push(command);
            Ok("signed in".into())
        })?;
        assert_eq!(message, "signed in");
        assert!(!path.exists());
        assert!(!backup.exists());
        assert!(matches!(
            calls.as_slice(),
            [
                Command::StatusJson,
                Command::ReloadProvider,
                Command::Login { consent: true }
            ]
        ));
        Ok(())
    }

    #[test]
    fn sign_in_reports_restore_and_reload_failures_and_retains_backup() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("provider.toml");
        let backup = path.with_extension("toml.sign-in-backup");
        fs::write(&path, "original")?;
        let mut calls = 0;
        let error = sign_in(&path, |_| {
            calls += 1;
            match calls {
                1 | 2 => Ok(String::new()),
                3 => {
                    fs::create_dir(&path)?;
                    anyhow::bail!("login failed")
                }
                4 => anyhow::bail!("reload failed"),
                _ => panic!("unexpected request"),
            }
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("login failed"));
        assert!(error.contains("Restore provider.toml.sign-in-backup to provider.toml"));
        assert!(error.contains("reload failed"));
        assert_eq!(fs::read(&backup)?, b"original");
        let error = sign_in(&path, |_| Ok(String::new())).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Move provider.toml aside before trying sign-in again"
        );
        assert_eq!(fs::read(&backup)?, b"original");
        Ok(())
    }

    #[test]
    fn sign_in_reports_reload_failure_after_successful_restore() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("provider.toml");
        fs::write(&path, "original")?;
        let mut calls = 0;
        let error = sign_in(&path, |_| {
            calls += 1;
            match calls {
                1 | 2 => Ok(String::new()),
                3 => anyhow::bail!("login failed"),
                4 => {
                    assert_eq!(fs::read(&path)?, b"original");
                    anyhow::bail!("reload failed")
                }
                _ => panic!("unexpected request"),
            }
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("login failed"));
        assert!(error.contains("couldn't reload the previous provider: reload failed"));
        assert_eq!(fs::read(&path)?, b"original");
        Ok(())
    }

    #[test]
    fn interrupted_sign_in_recovers_previous_or_newer_provider() -> Result<()> {
        for newer_provider in [false, true] {
            for succeeds in [false, true] {
                let dir = tempfile::tempdir()?;
                let path = dir.path().join("provider.toml");
                let backup = path.with_extension("toml.sign-in-backup");
                let previous = b"# previous provider\nmodel = 'old'\n";
                let newer = b"# newer provider\nmodel = 'new'\n";
                fs::write(&backup, previous)?;
                if newer_provider {
                    fs::write(&path, newer)?;
                }
                let expected = if newer_provider {
                    newer.as_slice()
                } else {
                    previous.as_slice()
                };
                let mut calls = Vec::new();
                let result = sign_in(&path, |command| {
                    calls.push(command.clone());
                    match calls.len() {
                        1 => {
                            assert!(matches!(command, Command::StatusJson));
                            assert_eq!(fs::read(&backup)?, previous);
                            if newer_provider {
                                assert_eq!(fs::read(&path)?, newer);
                            } else {
                                assert!(!path.exists());
                            }
                        }
                        2 => {
                            assert!(matches!(command, Command::ReloadProvider));
                            assert!(!path.exists());
                            assert_eq!(fs::read(&backup)?, expected);
                        }
                        3 => {
                            assert!(matches!(command, Command::Login { consent: true }));
                            assert!(!path.exists());
                            assert_eq!(fs::read(&backup)?, expected);
                            if !succeeds {
                                anyhow::bail!("login failed");
                            }
                        }
                        4 => {
                            assert!(matches!(command, Command::ReloadProvider));
                            assert_eq!(fs::read(&path)?, expected);
                        }
                        _ => panic!("unexpected request"),
                    }
                    Ok("signed in".into())
                });
                assert!(!backup.exists());
                if succeeds {
                    assert_eq!(result?, "signed in");
                    assert_eq!(calls.len(), 3);
                    assert!(!path.exists());
                } else {
                    assert_eq!(result.unwrap_err().to_string(), "login failed");
                    assert_eq!(calls.len(), 4);
                    assert_eq!(fs::read(&path)?, expected);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn interrupted_sign_in_keeps_backup_and_non_regular_provider_alone() -> Result<()> {
        use std::os::unix::fs::symlink;

        for linked_provider in [false, true] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("provider.toml");
            let backup = path.with_extension("toml.sign-in-backup");
            let target = dir.path().join("target");
            fs::write(&backup, "original")?;
            if linked_provider {
                fs::write(&target, "target contents")?;
                symlink(&target, &path)?;
            } else {
                fs::create_dir(&path)?;
                fs::write(path.join("keep"), "directory contents")?;
            }
            let mut calls = 0;
            let error = sign_in(&path, |command| {
                calls += 1;
                assert!(matches!(command, Command::StatusJson));
                Ok(String::new())
            })
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "Move provider.toml aside before trying sign-in again"
            );
            assert_eq!(calls, 1);
            assert_eq!(fs::read(&backup)?, b"original");
            if linked_provider {
                assert_eq!(fs::read_link(&path)?, target);
                assert_eq!(fs::read(&target)?, b"target contents");
            } else {
                assert!(path.is_dir());
                assert_eq!(fs::read(path.join("keep"))?, b"directory contents");
            }
        }
        Ok(())
    }

    #[test]
    fn failed_sign_in_without_previous_provider_restores_absence() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("provider.toml");
        let mut calls = 0;
        assert!(
            sign_in(&path, |_| {
                calls += 1;
                if calls == 3 {
                    anyhow::bail!("Cancelled");
                }
                Ok(String::new())
            })
            .is_err()
        );
        assert_eq!(calls, 4);
        assert!(!path.exists());
        Ok(())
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
            matches!(voice_command(&settings).unwrap(), Command::VoiceSettings {
                stt: wisp_protocol::SttBackend::Parakeet,
                audio_source,
                speech: SpeechMode::Contextual,
            } if audio_source == "usb")
        );
        settings.stt = "invalid".into();
        assert!(voice_command(&settings).is_err());
        settings.stt = "auto".into();
        settings.speech = "invalid".into();
        assert!(voice_command(&settings).is_err());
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
