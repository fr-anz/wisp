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
    Ask { text: String, preview: bool },
    Allow { ticket: Uuid, always: bool },
    Deny { ticket: Uuid },
    Revoke { grant: String },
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
    let mut buf = Vec::new();
    let mut reader = BufReader::new(stream.take(MAX as u64));
    timeout(Duration::from_secs(12), reader.read_until(b'\n', &mut buf)).await??;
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

#[cfg(test)]
mod tests {
    use super::*;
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
