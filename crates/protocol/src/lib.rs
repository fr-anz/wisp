//! One newline-delimited JSON request and reply per same-user connection.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    env, fs,
    io::{self, BufRead, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt},
        net::UnixStream as StdUnixStream,
    },
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::timeout,
};
use uuid::Uuid;

pub mod parakeet;
pub mod privacy;
pub mod safe_message;
pub mod task_event;

pub use task_event::{TaskEvent, TaskEventKind};

pub const VERSION: u8 = 2;
pub const LIVE_ENDPOINT: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
pub const LIVE_CONFIRMATION_ENV: &str = "WISP_CONFIRMED_LIVE_ORIGIN";
const MAX: usize = 65536;
pub const BUILD_ID: &str = env!("WISP_BUILD_ID");

pub fn build_id_matches(client: Option<&str>, server: &str) -> bool {
    client.is_none_or(|id| id == server)
}

/// A daemon from a different build refused the request.
#[derive(Debug)]
pub struct BuildMismatch {
    pub message: String,
}

impl std::fmt::Display for BuildMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BuildMismatch {}

#[derive(Default, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RequestOwnership {
    /// Cancel if the caller disconnects.
    #[default]
    Connection,
    /// Accepted work survives a trigger process exiting.
    Detached,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: u8,
    pub id: Uuid,
    pub command: Command,
    #[serde(default)]
    pub delay_secs: u8,
    #[serde(default)]
    pub build_id: Option<String>,
    #[serde(default)]
    pub ownership: RequestOwnership,
}

impl Request {
    pub fn new(command: Command, delay_secs: u8) -> Self {
        let ownership = command.default_ownership();
        Self::with_ownership(command, delay_secs, ownership)
    }

    pub fn with_ownership(command: Command, delay_secs: u8, ownership: RequestOwnership) -> Self {
        Self {
            version: VERSION,
            id: Uuid::new_v4(),
            command,
            delay_secs,
            build_id: Some(BUILD_ID.into()),
            ownership,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum Command {
    Stt {
        backend: Option<SttBackend>,
    },
    WatchControlJson {
        after_seq: Option<u64>,
    },
    HudFrozen {
        epoch: u64,
        seq: u64,
    },
    WatchControl {
        after: Option<bool>,
    },
    Drive {
        goal: String,
    },
    Login {
        consent: bool,
    },
    Logout,
    ReloadProvider,
    Effort {
        effort: Option<String>,
    },
    Model {
        slug: Option<String>,
    },
    AudioSource {
        source: Option<String>,
    },
    Speech {
        mode: SpeechMode,
    },
    VoiceSettings {
        stt: SttBackend,
        audio_source: String,
        speech: SpeechMode,
    },
    Mic {
        after: Option<bool>,
    },
    Talk,
    Ptt,
    LiveToken,
    LiveTurn {
        token: Uuid,
    },
    LiveDuplex,
    LiveDuplexAt {
        origin: String,
    },
    Reset,
    Listen,
    Release,
    Stop,
    Status,
    StatusJson,
}
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Reply {
    pub version: u8,
    pub id: Uuid,
    pub session: Uuid,
    pub ok: bool,
    pub message: String,
    /// Filtered by the daemon while it still has the typed error. Older v2
    /// daemons only send diagnostics, which must never become app notices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_error: Option<String>,
    #[serde(default)]
    pub build_id: Option<String>,
}

#[derive(Debug)]
pub struct CommandError {
    diagnostic: String,
    pub display: String,
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.diagnostic)
    }
}
impl std::error::Error for CommandError {}

impl Reply {
    pub fn into_result(self) -> Result<Self> {
        if self.ok {
            return Ok(self);
        }
        Err(CommandError {
            diagnostic: self.message,
            display: self
                .display_error
                .unwrap_or_else(|| privacy::HIDDEN_ERROR.into()),
        }
        .into())
    }

    pub fn new(id: Uuid, session: Uuid, ok: bool, message: impl Into<String>) -> Self {
        Self {
            version: VERSION,
            id,
            session,
            ok,
            message: message.into(),
            display_error: None,
            build_id: Some(BUILD_ID.into()),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DaemonMode {
    Idle,
    Busy,
    Listening,
    CaptureFailed,
}

impl DaemonMode {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Busy | Self::Listening)
    }
}

impl std::fmt::Display for DaemonMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Idle => "idle",
            Self::Busy => "busy",
            Self::Listening => "listening",
            Self::CaptureFailed => "capture failed · release for details",
        })
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    ChatGpt,
    ChatCompletions,
    Disabled,
    Busy,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ProviderStatus {
    pub kind: ProviderKind,
    pub label: String,
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub effort: String,
    pub signed_in: bool,
    pub plan_use_disabled: bool,
    pub busy: bool,
    pub summary: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SttStatus {
    pub preference: SttBackend,
    pub active: Option<String>,
    pub parakeet_available: bool,
    pub whisper_available: bool,
    pub summary: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct MicrophoneStatus {
    pub current: String,
    pub env_override: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SpeechStatus {
    pub mode: SpeechMode,
    pub summary: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    Available,
    Unavailable,
    Degraded,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CapabilityItem {
    pub name: String,
    pub state: CapabilityState,
    pub detail: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CapabilityMap {
    pub desktop: String,
    pub summary: String,
    pub items: Vec<CapabilityItem>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct StatusSnapshot {
    pub version: u8,
    pub build_id: String,
    pub mode: DaemonMode,
    pub provider: ProviderStatus,
    pub stt: SttStatus,
    pub microphone: MicrophoneStatus,
    pub speech: SpeechStatus,
    pub capabilities: CapabilityMap,
}

pub fn socket_path() -> Result<PathBuf> {
    let base = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").context("Missing XDG_RUNTIME_DIR")?);
    ensure!(base.is_absolute(), "Expected absolute runtime directory");
    let dir = base.join("wisp");
    for path in [&base, &dir] {
        if path == &dir {
            match fs::DirBuilder::new().mode(0o700).create(path) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e.into()),
                _ => (),
            }
        }
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_dir()
                && meta.uid() == rustix::process::getuid().as_raw()
                && meta.mode() & 0o077 == 0,
            "Unsafe runtime directory {}",
            path.display()
        );
    }
    Ok(dir.join("control.sock"))
}
pub fn check_peer(stream: &UnixStream) -> Result<()> {
    ensure!(
        stream.peer_cred()?.uid() == rustix::process::getuid().as_raw(),
        "Peer UID mismatch"
    );
    Ok(())
}
pub async fn read<T: DeserializeOwned>(stream: &mut UnixStream) -> Result<T> {
    read_with_timeout(stream, Duration::from_secs(12)).await
}
pub async fn read_with_timeout<T: DeserializeOwned>(
    stream: &mut UnixStream,
    duration: Duration,
) -> Result<T> {
    let mut buf = Vec::new();
    let mut reader = BufReader::new(stream.take(MAX as u64));
    timeout(duration, reader.read_until(b'\n', &mut buf)).await??;
    decode_frame(&buf)
}

fn decode_frame<T: DeserializeOwned>(buf: &[u8]) -> Result<T> {
    ensure!(buf.last() == Some(&b'\n'), "Incomplete or oversized frame");
    Ok(serde_json::from_slice(buf)?)
}
pub async fn write<T: Serialize>(stream: &mut UnixStream, value: &T) -> Result<()> {
    let bytes = encode_frame(value)?;
    timeout(Duration::from_secs(2), stream.write_all(&bytes)).await??;
    Ok(())
}

fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    ensure!(bytes.len() <= MAX, "Frame too large");
    Ok(bytes)
}

pub fn check_peer_std(stream: &StdUnixStream) -> Result<()> {
    let cred = rustix::net::sockopt::socket_peercred(stream)?;
    ensure!(cred.uid == rustix::process::getuid(), "Peer UID mismatch");
    Ok(())
}

/// Perform one blocking exchange. Stop always uses the original v2 request
/// fields because older daemons reject unknown fields before dispatch.
pub fn request_sync_at(
    path: &Path,
    command: Command,
    delay_secs: u8,
    ownership: RequestOwnership,
) -> Result<Reply> {
    let mut stream = StdUnixStream::connect(path)
        .context("Cannot reach wispd. Start it in the same user session.")?;
    check_peer_std(&stream)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.set_read_timeout(Some(command.timeout() + Duration::from_secs(2)))?;
    let request = Request::with_ownership(command, delay_secs, ownership);
    let bytes = if matches!(request.command, Command::Stop) {
        encode_frame(&serde_json::json!({
            "version": request.version,
            "id": request.id,
            "command": request.command,
            "delay_secs": request.delay_secs,
        }))?
    } else {
        encode_frame(&request)?
    };
    stream.write_all(&bytes)?;
    let mut buf = Vec::new();
    io::BufReader::new(stream.take(MAX as u64)).read_until(b'\n', &mut buf)?;
    let reply: Reply = decode_frame(&buf)?;
    ensure!(
        reply.version == VERSION && reply.id == request.id,
        "Unexpected daemon response"
    );
    if !reply.ok && reply.build_id.as_deref().is_some_and(|id| id != BUILD_ID) {
        return Err(BuildMismatch {
            message: reply.message,
        }
        .into());
    }
    reply.into_result()
}

pub fn request_sync(
    command: Command,
    delay_secs: u8,
    ownership: RequestOwnership,
) -> Result<String> {
    Ok(request_sync_at(&socket_path()?, command, delay_secs, ownership)?.message)
}

pub fn status_sync() -> Result<StatusSnapshot> {
    let message = request_sync(Command::StatusJson, 0, RequestOwnership::Connection)?;
    Ok(serde_json::from_str(&message)?)
}

pub fn watch_control_sync(after_seq: Option<u64>) -> Result<ControlState> {
    let message = request_sync(
        Command::WatchControlJson { after_seq },
        0,
        RequestOwnership::Connection,
    )?;
    Ok(serde_json::from_str(&message)?)
}

/// Acknowledge a frozen HUD frame after committing it to the compositor.
pub fn hud_frozen_sync(epoch: u64, seq: u64) -> Result<()> {
    request_sync(
        Command::HudFrozen { epoch, seq },
        0,
        RequestOwnership::Connection,
    )?;
    Ok(())
}

pub const SPEECH_MODEL: &str = "ggml-tiny.en.bin";
pub const VAD_MODEL: &str = "ggml-silero-v6.2.0.bin";

fn data_dir() -> Result<PathBuf> {
    let base = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("Missing data directory")?;
    ensure!(base.is_absolute(), "Expected absolute data directory");
    Ok(base.join("wisp"))
}

pub fn model_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("models"))
}

#[derive(Default, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SttBackend {
    #[default]
    Auto,
    Parakeet,
    Whisper,
}
impl std::str::FromStr for SttBackend {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "auto" => Ok(Self::Auto),
            "parakeet" => Ok(Self::Parakeet),
            "whisper" => Ok(Self::Whisper),
            _ => anyhow::bail!("Choose auto, parakeet or whisper"),
        }
    }
}
impl std::fmt::Display for SttBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::Parakeet => "parakeet",
            Self::Whisper => "whisper",
        })
    }
}

#[derive(Default, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SpeechMode {
    #[default]
    Off,
    Contextual,
    Always,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ControlState {
    pub active: bool,
    pub phase: String,
    pub step: u32,
    pub action: String,
    pub points: Vec<[u32; 2]>,
    #[serde(default)]
    pub level: f32,
    #[serde(default)]
    pub heard: String,
    #[serde(default)]
    pub reply: String,
    /// Nonzero while the HUD should display its fixed comparison frame.
    #[serde(default)]
    pub freeze_epoch: u64,
    pub seq: u64,
}
impl ControlState {
    pub fn idle(seq: u64) -> Self {
        Self {
            active: false,
            phase: "idle".into(),
            step: 0,
            action: String::new(),
            points: vec![],
            level: 0.,
            heard: String::new(),
            reply: String::new(),
            freeze_epoch: 0,
            seq,
        }
    }
}

/// Read a Wisp settings file without following a final symlink or blocking on a FIFO.
pub fn read_settings(path: &std::path::Path) -> std::io::Result<String> {
    use rustix::fs::{Mode, OFlags, open};
    use std::io::{Error, Read};
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut file = fs::File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(Error::other("Expected a regular settings file"));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

/// The mascot's longest flight at 100% speed, in milliseconds.
pub const MASCOT_FLIGHT_MS: u32 = 700;
/// Mascot movement speeds, in percent. Pointer actions wait for the slowest one to land.
pub const MASCOT_SPEEDS: std::ops::RangeInclusive<u32> = 50..=200;

pub const DEFAULT_MASCOT_COLOR: &str = "#6ce5b5";

/// Read or atomically replace the HUD color, returning normalized #rrggbb.
pub fn mascot_color(config_dir: &Path, value: Option<&str>) -> Result<String> {
    use rustix::fs::{Mode, OFlags, open};

    fn hex(text: &str) -> Option<String> {
        let digits = text.strip_prefix('#').unwrap_or(text);
        (digits.len() == 6 && digits.bytes().all(|c| c.is_ascii_hexdigit()))
            .then(|| format!("#{}", digits.to_ascii_lowercase()))
    }

    let path = config_dir.join("color");
    let Some(value) = value else {
        return match read_settings(&path) {
            Ok(text) => Ok(hex(text.trim()).unwrap_or_else(|| DEFAULT_MASCOT_COLOR.into())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(DEFAULT_MASCOT_COLOR.into()),
            Err(e) => Err(e.into()),
        };
    };
    let color = if value == "default" {
        DEFAULT_MASCOT_COLOR.into()
    } else {
        hex(value).context(safe_message::SafeMessage::MASCOT_COLOR)?
    };
    fs::create_dir_all(config_dir)?;
    let temp = config_dir.join(format!(".color.{}.tmp", Uuid::new_v4()));
    let mut file = fs::File::from(open(
        &temp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = writeln!(file, "{color}")
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result?;
    Ok(color)
}

pub fn validate_effort(value: &str) -> Result<()> {
    ensure!(
        matches!(
            value,
            "low" | "medium" | "high" | "max" | "xhigh" | "default" | "none"
        ),
        "Choose default, low, medium, high, max or xhigh"
    );
    Ok(())
}

impl Command {
    pub fn default_ownership(&self) -> RequestOwnership {
        match self {
            Self::Ptt | Self::Listen | Self::Release => RequestOwnership::Detached,
            _ => RequestOwnership::Connection,
        }
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_secs(match self {
            Self::Drive { .. } => 600,
            Self::Talk | Self::Ptt | Self::LiveTurn { .. } | Self::Release => 660,
            Self::LiveDuplex | Self::LiveDuplexAt { .. } => 3600,
            Self::Login { .. } => 300,
            Self::Model { .. } | Self::Logout => 75,
            _ => 10,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hud_freeze_wire_format() {
        let mut json = serde_json::to_value(ControlState::idle(42)).unwrap();
        assert_eq!(
            json.as_object_mut().unwrap().remove("freeze_epoch"),
            Some(0.into())
        );
        let legacy: ControlState = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(legacy.freeze_epoch, 0);
        json["freeze_epoch"] = 7.into();
        let frozen: ControlState = serde_json::from_value(json.clone()).unwrap();
        assert_eq!((frozen.freeze_epoch, frozen.seq), (7, 42));
        assert_eq!(serde_json::to_value(frozen).unwrap(), json);

        let wire = r#"{"hud_frozen":{"epoch":7,"seq":42}}"#;
        let ack: Command = serde_json::from_str(wire).unwrap();
        assert!(matches!(ack, Command::HudFrozen { epoch: 7, seq: 42 }));
        assert_eq!(serde_json::to_string(&ack).unwrap(), wire);
        assert_eq!(ack.default_ownership(), RequestOwnership::Connection);
        assert_eq!(ack.timeout(), Duration::from_secs(10));
    }

    #[test]
    fn voice_settings_wire_format_and_request_policy() {
        let wire = r#"{"voice_settings":{"stt":"whisper","audio_source":"usb","speech":"always"}}"#;
        let command: Command = serde_json::from_str(wire).unwrap();
        assert!(matches!(
            &command,
            Command::VoiceSettings {
                stt: SttBackend::Whisper,
                audio_source,
                speech: SpeechMode::Always,
            } if audio_source == "usb"
        ));
        assert_eq!(serde_json::to_string(&command).unwrap(), wire);
        assert_eq!(command.default_ownership(), RequestOwnership::Connection);
        assert_eq!(command.timeout(), Duration::from_secs(10));
        assert!(
            serde_json::from_str::<Command>(
                r#"{"voice_settings":{"stt":"whisper","audio_source":"usb","speech":"invalid"}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn desktop_commands_have_no_mode() {
        let drive = Command::Drive {
            goal: "open files".into(),
        };
        assert_eq!(
            serde_json::to_string(&drive).unwrap(),
            r#"{"drive":{"goal":"open files"}}"#
        );
        assert_eq!(serde_json::to_string(&Command::Talk).unwrap(), r#""talk""#);
        assert!(
            serde_json::from_str::<Command>(r#"{"drive":{"goal":"go","mode":"manual"}}"#).is_err()
        );
        assert!(
            serde_json::to_value(ControlState::idle(0))
                .unwrap()
                .get("mode")
                .is_none()
        );
    }
    #[test]
    fn voice_snapshots() {
        for phase in ["listening", "transcribing", "done", "error"] {
            let state = ControlState {
                phase: phase.into(),
                level: 0.4,
                heard: "hello".into(),
                reply: "hi".into(),
                ..ControlState::idle(3)
            };
            let mut json = serde_json::to_value(state).unwrap();
            assert_eq!(json["phase"], phase);
            let event: ControlState = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(
                (event.level, event.heard.as_str(), event.reply.as_str()),
                (0.4, "hello", "hi")
            );
            for key in ["level", "heard", "reply"] {
                json.as_object_mut().unwrap().remove(key);
            }
            assert_eq!(
                serde_json::from_value::<ControlState>(json).unwrap().level,
                0.
            );
        }
    }
    #[test]
    fn control_watch_wire_formats() {
        let legacy: Command = serde_json::from_str(r#"{"watch_control":{"after":false}}"#).unwrap();
        assert!(matches!(
            legacy,
            Command::WatchControl { after: Some(false) }
        ));
        let watch = Command::WatchControlJson {
            after_seq: Some(42),
        };
        assert_eq!(
            serde_json::to_string(&watch).unwrap(),
            r#"{"watch_control_json":{"after_seq":42}}"#
        );
    }
    #[tokio::test]
    async fn reject_oversized_and_truncated() {
        for frame in [vec![b' '; MAX], b"true".to_vec()] {
            let (mut a, mut b) = UnixStream::pair().unwrap();
            a.write_all(&frame).await.unwrap();
            a.shutdown().await.unwrap();
            assert!(read::<bool>(&mut b).await.is_err());
        }
    }

    #[test]
    fn legacy_request_defaults_are_connection_bound_and_strict() {
        let mut json = serde_json::json!({"version": VERSION, "id": Uuid::nil(), "command": "ptt"});
        let request: Request = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(request.delay_secs, 0);
        assert_eq!(request.ownership, RequestOwnership::Connection);
        assert_eq!(request.build_id, None);
        assert!(build_id_matches(request.build_id.as_deref(), BUILD_ID));
        json["extra"] = true.into();
        assert!(serde_json::from_value::<Request>(json).is_err());
    }

    #[test]
    fn ownership_and_build_identity() {
        for command in [Command::Ptt, Command::Listen, Command::Release] {
            let request = Request::new(command, 3);
            assert_eq!(request.ownership, RequestOwnership::Detached);
            assert_eq!(request.build_id.as_deref(), Some(BUILD_ID));
            assert!(build_id_matches(request.build_id.as_deref(), BUILD_ID));
            assert!(!build_id_matches(Some(""), BUILD_ID));
            assert_eq!(
                serde_json::to_value(request).unwrap()["ownership"],
                "detached"
            );
        }
        for command in [
            Command::Drive {
                goal: "test".into(),
            },
            Command::Talk,
            Command::LiveTurn { token: Uuid::nil() },
            Command::LiveDuplex,
            Command::LiveDuplexAt {
                origin: "test".into(),
            },
            Command::WatchControlJson { after_seq: None },
            Command::Stop,
            Command::StatusJson,
        ] {
            assert_eq!(command.default_ownership(), RequestOwnership::Connection);
        }
    }

    #[test]
    fn typed_status_round_trip() {
        assert_eq!(
            serde_json::to_string(&Command::StatusJson).unwrap(),
            r#""status_json""#
        );
        assert!(!DaemonMode::Idle.is_active());
        assert!(DaemonMode::Busy.is_active());
        assert!(DaemonMode::Listening.is_active());
        assert!(!DaemonMode::CaptureFailed.is_active());
        assert_eq!(
            DaemonMode::CaptureFailed.to_string(),
            "capture failed · release for details"
        );
        let json = serde_json::json!({
            "version": VERSION, "build_id": BUILD_ID, "mode": "capture_failed",
            "provider": {
                "kind": "chat_completions", "label": "Custom", "endpoint": "https://example.org",
                "model": "test", "effort": "low", "signed_in": false, "plan_use_disabled": false,
                "busy": false, "summary": "Custom model"
            },
            "stt": {"preference": "auto", "active": "whisper", "parakeet_available": false,
                "whisper_available": true, "summary": "Whisper"},
            "microphone": {"current": "default", "env_override": true},
            "speech": {"mode": "contextual", "summary": "Contextual"},
            "capabilities": {"desktop": "niri", "summary": "Partial", "items": [
                {"name": "capture", "state": "degraded", "detail": "x".repeat(20000)}
            ]}
        });
        let status: StatusSnapshot = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            status.capabilities.items[0].state,
            CapabilityState::Degraded
        );
        let reply = Reply::new(
            Uuid::nil(),
            Uuid::nil(),
            true,
            serde_json::to_string(&status).unwrap(),
        );
        let frame = encode_frame(&reply).unwrap();
        let decoded: Reply = decode_frame(&frame).unwrap();
        assert_eq!(
            serde_json::from_str::<StatusSnapshot>(&decoded.message).unwrap(),
            status
        );
        assert_eq!(serde_json::to_value(status).unwrap(), json);
    }

    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let path = env::temp_dir().join(format!("wisp-{}", Uuid::new_v4()));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn exchange(
        command: Command,
        respond: impl FnOnce(serde_json::Value) -> Vec<u8> + Send,
    ) -> Result<Reply> {
        let dir = TestDir::new();
        let path = dir.0.join("control.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                check_peer_std(&socket).unwrap();
                let mut line = String::new();
                io::BufReader::new(&socket).read_line(&mut line).unwrap();
                assert!(line.ends_with('\n'));
                let frame = respond(serde_json::from_str(&line).unwrap());
                socket.write_all(&frame).unwrap();
            });
            request_sync_at(&path, command, 0, RequestOwnership::Connection)
        })
    }

    #[test]
    fn stop_works_with_strict_legacy_daemon() {
        let reply = exchange(Command::Stop, |json| {
            assert_eq!(json, serde_json::json!({
                "version": 2, "id": json["id"], "command": "stop", "delay_secs": 0
            }));
            encode_frame(&serde_json::json!({
                "version": 2, "id": json["id"], "session": Uuid::nil(), "ok": true, "message": "Stopped",
                "build_id": "different-build"
            })).unwrap()
        }).unwrap();
        assert_eq!(reply.message, "Stopped");
        assert_eq!(reply.build_id.as_deref(), Some("different-build"));
    }

    #[test]
    fn failed_replies_identify_different_builds_without_changing_messages() {
        for (build, mismatch) in [
            (Some("another-build"), true),
            (Some(BUILD_ID), false),
            (None, false),
        ] {
            let error = exchange(Command::Status, |json| {
                let mut reply = Reply::new(
                    serde_json::from_value(json["id"].clone()).unwrap(),
                    Uuid::nil(),
                    false,
                    "Unavailable",
                );
                reply.build_id = build.map(str::to_owned);
                encode_frame(&reply).unwrap()
            })
            .unwrap_err();
            assert_eq!(error.to_string(), "Unavailable");
            assert_eq!(error.downcast_ref::<BuildMismatch>().is_some(), mismatch);
        }
        let error = exchange(Command::Status, |json| {
            let mut reply = Reply::new(
                serde_json::from_value(json["id"].clone()).unwrap(),
                Uuid::nil(),
                false,
                "Unsupported protocol version",
            );
            reply.version = VERSION - 1;
            reply.build_id = Some("another-build".into());
            encode_frame(&reply).unwrap()
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "Unexpected daemon response");
        assert!(error.downcast_ref::<BuildMismatch>().is_none());
    }

    #[test]
    fn synchronous_exchange_honors_explicit_ownership_and_frame_limit() {
        let reply = exchange(Command::Ptt, |json| {
            assert_eq!(json["ownership"], "connection");
            assert_eq!(json["build_id"], BUILD_ID);
            let request: Request = serde_json::from_value(json).unwrap();
            assert_eq!(request.version, VERSION);
            assert!(!request.id.is_nil());
            let mut reply = Reply::new(request.id, Uuid::nil(), true, "");
            reply.message = "x".repeat(MAX - encode_frame(&reply).unwrap().len());
            let frame = encode_frame(&reply).unwrap();
            assert_eq!(frame.len(), MAX);
            reply.message.push('x');
            assert!(encode_frame(&reply).is_err());
            frame
        })
        .unwrap();
        assert_eq!(reply.build_id.as_deref(), Some(BUILD_ID));
    }

    #[test]
    fn rejects_wrong_response_and_propagates_daemon_errors() {
        for (version, wrong_id, expected) in [
            (VERSION + 1, false, "Unexpected daemon response"),
            (VERSION, true, "Unexpected daemon response"),
            (VERSION, false, "Unavailable"),
        ] {
            let error = exchange(Command::Status, |json| {
                let request: Request = serde_json::from_value(json).unwrap();
                let id = if wrong_id { Uuid::nil() } else { request.id };
                let mut reply = Reply::new(id, Uuid::nil(), false, "Unavailable");
                reply.version = version;
                encode_frame(&reply).unwrap()
            })
            .unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
        for size in [0, MAX] {
            let error = exchange(Command::Status, |json| {
                let request: Request = serde_json::from_value(json).unwrap();
                let mut frame =
                    serde_json::to_vec(&Reply::new(request.id, Uuid::nil(), true, "ok")).unwrap();
                if size > 0 {
                    frame.resize(size, b' ');
                    frame.push(b'\n');
                }
                frame
            })
            .unwrap_err();
            assert_eq!(error.to_string(), "Incomplete or oversized frame");
        }
    }

    #[test]
    fn mascot_color_is_private_atomic_and_validated() -> Result<()> {
        let root = TestDir::new();
        let dir = root.0.join("config");
        let path = dir.join("color");
        assert_eq!(mascot_color(&dir, None)?, DEFAULT_MASCOT_COLOR);
        assert!(!dir.exists());
        assert_eq!(mascot_color(&dir, Some("#Ab12F0"))?, "#ab12f0");
        let original = fs::metadata(&path)?;
        assert_eq!(original.mode() & 0o777, 0o600);
        for invalid in ["", "abc", "##123456", "1234567", "12345g", "123456\n"] {
            assert!(mascot_color(&dir, Some(invalid)).is_err());
        }
        assert_eq!(mascot_color(&dir, None)?, "#ab12f0");
        assert_eq!(mascot_color(&dir, Some("default"))?, DEFAULT_MASCOT_COLOR);
        assert_ne!(original.ino(), fs::metadata(&path)?.ino());
        fs::write(&path, "invalid")?;
        assert_eq!(mascot_color(&dir, None)?, DEFAULT_MASCOT_COLOR);
        fs::remove_file(&path)?;
        let target = dir.join("target");
        fs::write(&target, "#abcdef")?;
        std::os::unix::fs::symlink(&target, &path)?;
        assert!(mascot_color(&dir, None).is_err());
        assert_eq!(mascot_color(&dir, Some("ABC123"))?, "#abc123");
        assert_eq!(fs::read_to_string(target)?, "#abcdef");
        assert_eq!(fs::read_to_string(&path)?, "#abc123\n");
        fs::remove_file(&path)?;
        fs::create_dir(&path)?;
        assert!(mascot_color(&dir, Some("default")).is_err());
        assert_eq!(fs::read_dir(dir)?.count(), 2);
        Ok(())
    }
}
