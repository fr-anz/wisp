//! One newline-delimited JSON request and reply per same-user connection.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    env, fs,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::PathBuf,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::timeout,
};
use uuid::Uuid;

pub mod parakeet;

pub const VERSION: u8 = 1;
const MAX: usize = 16384;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: u8,
    pub id: Uuid,
    pub command: Command,
    #[serde(default)]
    pub delay_secs: u8,
}
#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum Command {
    Stt {
        backend: Option<SttBackend>,
    },
    Mode {
        mode: Option<ControlMode>,
    },
    WatchControlJson {
        after_seq: Option<u64>,
    },
    WatchControl {
        after: Option<bool>,
    },
    Drive {
        goal: String,
        mode: Option<ControlMode>,
    },
    Visual {
        goal: String,
        buttons: Vec<String>,
    },
    Vision {
        goal: String,
    },
    Screen {
        goal: Option<String>,
        targets: Vec<String>,
    },
    Login {
        consent: bool,
    },
    Logout,
    Model {
        slug: Option<String>,
    },
    Permissions,
    AudioSource {
        source: Option<String>,
    },
    Speech {
        mode: SpeechMode,
    },
    Assist {
        goal: String,
        demo: bool,
    },
    Correct {
        ticket: Uuid,
        goal: String,
    },
    Choose {
        ticket: Uuid,
        option: u8,
    },
    Ask {
        text: String,
        preview: bool,
    },
    Allow {
        ticket: Uuid,
        always: bool,
    },
    Deny {
        ticket: Uuid,
    },
    Revoke {
        grant: String,
    },
    Mic {
        after: Option<bool>,
    },
    Talk {
        mode: Option<ControlMode>,
    },
    LiveToken,
    LiveTurn {
        mode: Option<ControlMode>,
        token: Uuid,
    },
    Reset,
    Listen,
    Release,
    Stop,
    Status,
}
#[derive(Serialize, Deserialize)]
pub struct Reply {
    pub version: u8,
    pub id: Uuid,
    pub session: Uuid,
    pub ok: bool,
    pub message: String,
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
    ensure!(buf.last() == Some(&b'\n'), "Incomplete or oversized frame");
    Ok(serde_json::from_slice(&buf)?)
}
pub async fn write<T: Serialize>(stream: &mut UnixStream, value: &T) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    ensure!(bytes.len() <= MAX, "Frame too large");
    timeout(Duration::from_secs(2), stream.write_all(&bytes)).await??;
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

#[derive(Default, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ControlMode {
    Manual,
    #[default]
    Autonomous,
    Session,
}
impl std::str::FromStr for ControlMode {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "manual" => Ok(Self::Manual),
            "autonomous" => Ok(Self::Autonomous),
            "session" => Ok(Self::Session),
            _ => anyhow::bail!("Choose manual, autonomous or session"),
        }
    }
}
impl std::fmt::Display for ControlMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Manual => "manual",
            Self::Autonomous => "autonomous",
            Self::Session => "session",
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ControlState {
    pub active: bool,
    pub mode: Option<ControlMode>,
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
    pub seq: u64,
}
impl ControlState {
    pub fn idle(seq: u64) -> Self {
        Self {
            active: false,
            mode: None,
            phase: "idle".into(),
            step: 0,
            action: String::new(),
            points: vec![],
            level: 0.,
            heard: String::new(),
            reply: String::new(),
            seq,
        }
    }
}

impl Command {
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(match self {
            Self::Drive { .. } => 600,
            Self::Talk { .. } | Self::LiveTurn { .. } | Self::Release => 660,
            Self::Visual { .. } | Self::Login { .. } | Self::Vision { .. } => 300,
            Self::Screen { .. }
            | Self::Allow { .. }
            | Self::Model { .. }
            | Self::Assist { demo: false, .. }
            | Self::Logout => 75,
            _ => 10,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
