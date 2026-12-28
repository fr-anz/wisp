//! The protocol client owns a mio reactor. Keep a duplicate socket so that
//! cancellation also wakes a reactor blocked in poll, even on server failure.
use super::{AudioSourceInfo, Chunks, START_TIMEOUT, Sender};
use anyhow::{Context, Result, ensure};
use pulseaudio::{
    Client, PlaybackSource,
    protocol::{self, SampleFormat, SampleSpec},
};
use std::{
    ffi::CString,
    net::Shutdown,
    os::unix::net::UnixStream,
    pin::Pin,
    task::{Context as TaskContext, Poll},
};

struct Socket(UnixStream);
impl Drop for Socket {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}
pub(super) struct Session {
    _socket: Socket,
    _record: Option<pulseaudio::RecordStream>,
    playback: Option<pulseaudio::PlaybackStream>,
}
impl Session {
    pub(super) async fn drain(&self) -> Result<()> {
        Ok(self
            .playback
            .as_ref()
            .context("no playback stream")?
            .play_all()
            .await?)
    }
}

// Sync opens may be called from inside a Tokio runtime. A short-lived setup
// thread avoids nesting block_on. The client supplies its own I/O thread.
fn connect<T: Send + 'static, F: Future<Output = Result<T>>>(
    operation: impl FnOnce(Client, Socket) -> F + Send + 'static,
) -> Result<T> {
    std::thread::Builder::new()
        .name("wisp-pulse-open".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async move {
                let path = pulseaudio::socket_path_from_env().context("no PulseAudio socket")?;
                let socket =
                    tokio::time::timeout(START_TIMEOUT, tokio::net::UnixStream::connect(path))
                        .await??
                        .into_std()?;
                socket.set_nonblocking(false)?;
                socket.set_read_timeout(Some(START_TIMEOUT))?;
                socket.set_write_timeout(Some(START_TIMEOUT))?;
                let guard = Socket(socket.try_clone()?);
                let cookie = pulseaudio::cookie_path_from_env().and_then(|p| std::fs::read(p).ok());
                let client = Client::new_unix(c"Wisp", socket, cookie)?;
                tokio::time::timeout(START_TIMEOUT, operation(client, guard)).await?
            })
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("PulseAudio setup failed"))?
}
pub(super) fn list_sources() -> Result<Vec<AudioSourceInfo>> {
    connect(|client, _socket| async move {
        let sources = client.list_sources().await?;
        drop(_socket);
        Ok(sources
            .into_iter()
            .filter_map(|s| {
                let name = s.name.into_string().ok()?;
                if name.ends_with(".monitor")
                    || s.monitor_of_sink_index.is_some()
                    || s.monitor_of_sink_name.is_some()
                {
                    return None;
                }
                let description = s
                    .description
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_else(|| name.clone());
                Some(AudioSourceInfo { name, description })
            })
            .collect())
    })
}
fn spec(sample_rate: u32) -> SampleSpec {
    SampleSpec {
        format: SampleFormat::S16Le,
        channels: 1,
        sample_rate,
    }
}
pub(super) fn capture(source: Option<&str>, rate: u32, frames: u32, tx: Sender) -> Result<Session> {
    let mut params = protocol::RecordStreamParams {
        source_name: source.map(CString::new).transpose()?,
        sample_spec: spec(rate),
        ..Default::default()
    };
    params.flags.adjust_latency = true;
    params.buffer_attr.fragment_size = frames * 2;
    connect(move |client, socket| async move {
        let record = client
            .create_record_stream(params, move |bytes: &[u8]| {
                if !bytes.is_empty() {
                    let _ = tx.try_send(bytes.to_vec());
                }
            })
            .await?;
        ensure!(
            record.sample_spec() == &spec(rate),
            "unexpected PulseAudio input format"
        );
        Ok(Session {
            _socket: socket,
            _record: Some(record),
            playback: None,
        })
    })
}
impl PlaybackSource for Chunks {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut [u8],
    ) -> Poll<usize> {
        self.read(Some(cx), buf)
    }
}
pub(super) fn playback(rate: u32, frames: u32, chunks: Chunks) -> Result<Session> {
    let mut params = protocol::PlaybackStreamParams {
        sample_spec: spec(rate),
        ..Default::default()
    };
    params.flags.adjust_latency = true;
    params.buffer_attr.target_length = frames * 2;
    params.buffer_attr.pre_buffering = 0;
    connect(move |client, socket| async move {
        let playback = client.create_playback_stream(params, chunks).await?;
        ensure!(
            playback.sample_spec() == &spec(rate),
            "unexpected PulseAudio output format"
        );
        Ok(Session {
            _socket: socket,
            _record: None,
            playback: Some(playback),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, task::Waker};
    #[test]
    fn dropping_guard_shuts_down_reactor_socket() {
        let (reactor, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let guard = Socket(reactor.try_clone().unwrap());
        drop(guard);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
    #[test]
    fn playback_source_pends_until_written_and_finishes_on_close() {
        let (tx, mut source) = Chunks::channel();
        let mut out = [0; 4];
        let mut cx = TaskContext::from_waker(Waker::noop());
        let mut read = || Pin::new(&mut source).poll_read(&mut cx, &mut out);
        assert_eq!(read(), Poll::Pending);
        tx.try_send(vec![1, 2]).unwrap();
        assert_eq!(read(), Poll::Ready(2));
        assert_eq!(read(), Poll::Pending);
        drop(tx);
        assert_eq!(read(), Poll::Ready(0));
        assert_eq!(out, [1, 2, 0, 0]);
    }
}
