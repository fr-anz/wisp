//! Deferred native audio. Streams carry mono signed 16-bit little-endian PCM.
mod pa_fallback;
pub mod pipewire_dl;
mod pw_audio;
pub mod spa;

use anyhow::{Context, Result, ensure};
use std::{
    io,
    pin::Pin,
    task::{Context as TaskContext, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::mpsc,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSourceInfo {
    pub name: String,
    pub description: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioBackendStatus {
    pub pipewire_library: bool,
    pub pulseaudio_fallback: bool,
}

/// Check library availability and local Pulse socket presence without opening a device.
pub fn probe_backend() -> AudioBackendStatus {
    AudioBackendStatus {
        pipewire_library: pipewire_dl::api().is_ok(),
        pulseaudio_fallback: pulseaudio::socket_path_from_env().is_some(),
    }
}

pub fn validate_source_name(name: &str) -> Result<()> {
    ensure!(
        (1..=128).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
            && !name.bytes().all(|b| b.is_ascii_digit()),
        "Expected a stable microphone name (1–128 letters, digits or ._:-)"
    );
    Ok(())
}
pub fn format_source_list(sources: &[AudioSourceInfo]) -> String {
    let names = sources
        .iter()
        .map(|s| s.name.as_str())
        .filter(|n| validate_source_name(n).is_ok() && !n.ends_with(".monitor"))
        .collect::<Vec<_>>();
    if names.is_empty() {
        "none".into()
    } else {
        names.join("\n")
    }
}
pub async fn list_sources() -> Result<Vec<AudioSourceInfo>> {
    tokio::task::spawn_blocking(|| {
        let mut sources = pw_audio::list_sources().or_else(|e| {
            pa_fallback::list_sources().with_context(|| {
                format!("PipeWire discovery failed ({e:#}) and PulseAudio discovery failed")
            })
        })?;
        sources.retain(|s| validate_source_name(&s.name).is_ok());
        sources.sort_by(|a, b| a.name.cmp(&b.name));
        sources.dedup_by(|a, b| a.name == b.name);
        Ok(sources)
    })
    .await?
}

const START_TIMEOUT: Duration = Duration::from_secs(3);
type Sender = mpsc::Sender<Vec<u8>>;
struct Chunks {
    rx: mpsc::Receiver<Vec<u8>>,
    current: Vec<u8>,
    offset: usize,
}
impl Chunks {
    fn channel() -> (Sender, Self) {
        let (tx, rx) = mpsc::channel(32);
        (
            tx,
            Self {
                rx,
                current: vec![],
                offset: 0,
            },
        )
    }
    // The PipeWire loop polls periodically. PulseAudio and AsyncRead register
    // a waker instead, so an empty queue is distinct from end-of-stream.
    fn read(&mut self, cx: Option<&mut TaskContext<'_>>, out: &mut [u8]) -> Poll<usize> {
        if out.is_empty() {
            return Poll::Ready(0);
        }
        if self.offset == self.current.len() {
            let next = if let Some(cx) = cx {
                std::task::ready!(self.rx.poll_recv(cx))
            } else {
                match self.rx.try_recv() {
                    Ok(v) => Some(v),
                    Err(mpsc::error::TryRecvError::Empty) => return Poll::Pending,
                    Err(mpsc::error::TryRecvError::Disconnected) => None,
                }
            };
            let Some(v) = next else { return Poll::Ready(0) };
            self.current = v;
            self.offset = 0;
        }
        let n = out.len().min(self.current.len() - self.offset);
        out[..n].copy_from_slice(&self.current[self.offset..self.offset + n]);
        self.offset += n;
        Poll::Ready(n)
    }
}

enum Backend {
    Native(pw_audio::Session),
    Pulse(pa_fallback::Session),
}
/// Bounded input queue. If the reader falls behind by 32 packets the
/// callback drops new packets to avoid blocking the audio server.
pub struct CaptureStream {
    _backend: Backend,
    chunks: Chunks,
}
impl AsyncRead for CaptureStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let n = std::task::ready!(self.chunks.read(Some(cx), buf.initialize_unfilled()));
        buf.advance(n);
        Poll::Ready(Ok(()))
    }
}

fn latency_frames(rate: u32, ms: u32) -> Result<u32> {
    ensure!(
        rate > 0 && rate <= i32::MAX as u32 && ms > 0,
        "invalid sample rate or latency"
    );
    let frames = (u64::from(rate) * u64::from(ms)).div_ceil(1000);
    ensure!(frames <= i32::MAX as u64 / 2, "audio buffer too large");
    Ok(frames as u32)
}

/// Synchronously establish capture. Call from a blocking worker when opening
/// on a latency-sensitive executor.
pub fn open_capture(
    source: Option<&str>,
    sample_rate: u32,
    latency_ms: u32,
) -> Result<CaptureStream> {
    if let Some(name) = source {
        validate_source_name(name)?;
    }
    let frames = latency_frames(sample_rate, latency_ms)?;
    let (tx, chunks) = Chunks::channel();
    let backend = match pw_audio::capture(source, sample_rate, frames, tx.clone()) {
        Ok(s) => Backend::Native(s),
        Err(e) => Backend::Pulse(
            pa_fallback::capture(source, sample_rate, frames, tx).with_context(|| {
                format!("PipeWire capture failed ({e:#}) and PulseAudio capture failed")
            })?,
        ),
    };
    Ok(CaptureStream {
        _backend: backend,
        chunks,
    })
}

/// Streaming output. Dropping this handle cancels outstanding audio.
pub struct PlaybackStream {
    backend: Option<Backend>,
    tx: Option<Sender>,
}
pub fn open_playback(sample_rate: u32, latency_ms: u32) -> Result<PlaybackStream> {
    let frames = latency_frames(sample_rate, latency_ms)?;
    let (tx, chunks) = Chunks::channel();
    let (backend, tx) = match pw_audio::playback(sample_rate, frames, chunks) {
        Ok(s) => (Backend::Native(s), tx),
        Err(e) => {
            let (tx, chunks) = Chunks::channel();
            (
                Backend::Pulse(
                    pa_fallback::playback(sample_rate, frames, chunks).with_context(|| {
                        format!("PipeWire playback failed ({e:#}) and PulseAudio playback failed")
                    })?,
                ),
                tx,
            )
        }
    };
    Ok(PlaybackStream {
        backend: Some(backend),
        tx: Some(tx),
    })
}
impl PlaybackStream {
    /// Queue complete mono PCM16 samples with backpressure.
    pub async fn write(&mut self, pcm: &[u8]) -> Result<()> {
        ensure!(pcm.len().is_multiple_of(2), "incomplete PCM16 sample");
        let tx = self.tx.as_ref().context("playback stopped")?;
        for part in pcm.chunks(4096) {
            tx.send(part.to_vec())
                .await
                .map_err(|_| anyhow::anyhow!("audio device disconnected"))?;
        }
        Ok(())
    }
    pub fn stop(&mut self) {
        self.backend.take();
        self.tx.take();
    }
    async fn drain(&mut self) -> Result<()> {
        self.tx.take();
        match self.backend.as_mut().context("playback stopped")? {
            Backend::Native(s) => s.drain().await,
            Backend::Pulse(s) => s.drain().await,
        }
    }
}

/// Play through the final sample, waiting for a backend drain event.
/// Dropping the future cancels playback.
pub async fn play_pcm_s16le(sample_rate: u32, pcm: &[u8]) -> Result<()> {
    ensure!(
        sample_rate > 0 && pcm.len().is_multiple_of(2),
        "invalid PCM16"
    );
    if pcm.is_empty() {
        return Ok(());
    }
    let mut stream = tokio::task::spawn_blocking(move || open_playback(sample_rate, 20)).await??;
    let duration = Duration::from_secs((pcm.len() as u64 / 2).div_ceil(sample_rate.into()) + 5);
    tokio::time::timeout(duration, async {
        stream.write(pcm).await?;
        stream.drain().await
    })
    .await
    .context("audio playback timed out")?
}

fn parse_wav(wav: &[u8]) -> Result<(u32, Vec<u8>)> {
    fn u32le(b: &[u8]) -> u32 {
        u32::from_le_bytes(b[..4].try_into().unwrap())
    }
    fn u16le(b: &[u8]) -> u16 {
        u16::from_le_bytes(b[..2].try_into().unwrap())
    }
    ensure!(
        wav.len() >= 12 && &wav[..4] == b"RIFF" && &wav[8..12] == b"WAVE",
        "expected RIFF/WAVE"
    );
    let size = u32le(&wav[4..]) as usize;
    ensure!((4..=wav.len() - 8).contains(&size), "invalid RIFF size");
    let mut chunks = &wav[12..8 + size];
    let (mut format, mut data) = (None, None);
    while !chunks.is_empty() {
        ensure!(chunks.len() >= 8, "truncated chunk header");
        let n = u32le(&chunks[4..]) as usize;
        ensure!(
            n <= chunks.len() - 8 && n.next_multiple_of(2) <= chunks.len() - 8,
            "truncated WAV chunk"
        );
        let body = &chunks[8..8 + n];
        match &chunks[..4] {
            b"fmt " => {
                ensure!(
                    format.is_none() && n >= 16 && u16le(body) == 1 && u16le(&body[14..]) == 16,
                    "expected PCM16 WAV"
                );
                let channels = u16le(&body[2..]);
                let rate = u32le(&body[4..]);
                ensure!(
                    matches!(channels, 1 | 2)
                        && rate > 0
                        && u16le(&body[12..]) == 2 * channels
                        && rate.checked_mul(2 * u32::from(channels)) == Some(u32le(&body[8..])),
                    "invalid PCM16 format"
                );
                format = Some((rate, channels));
            }
            b"data" => {
                ensure!(data.replace(body).is_none(), "multiple WAV data chunks");
            }
            _ => {}
        }
        chunks = &chunks[8 + n.next_multiple_of(2)..];
    }
    let (rate, channels) = format.context("missing WAV format")?;
    let data = data.context("missing WAV data")?;
    ensure!(
        data.len().is_multiple_of(2 * channels as usize),
        "incomplete WAV frame"
    );
    let mono = if channels == 1 {
        data.to_vec()
    } else {
        data.as_chunks::<4>()
            .0
            .iter()
            .flat_map(|frame| {
                let a = u16le(frame) as i16;
                let b = u16le(&frame[2..]) as i16;
                (((i32::from(a) + i32::from(b)) / 2) as i16).to_le_bytes()
            })
            .collect()
    };
    Ok((rate, mono))
}
/// Play RIFF PCM16 at the file's sample rate. Stereo is averaged to mono.
pub async fn play_wav(wav: &[u8]) -> Result<()> {
    let (rate, mono) = parse_wav(wav)?;
    play_pcm_s16le(rate, &mono).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stream_contracts_and_invalid_arguments() {
        fn capture<T: AsyncRead + Send + Unpin>() {}
        fn send<T: Send>(_: T) {}
        capture::<CaptureStream>();
        send(play_pcm_s16le(24000, &[]));
        assert_eq!(latency_frames(16000, 20).unwrap(), 320);
        assert_eq!(latency_frames(24000, 20).unwrap(), 480);
        assert_eq!(latency_frames(44100, 1).unwrap(), 45);
        assert!(open_capture(Some("123"), 16000, 20).is_err());
        assert!(open_capture(None, 0, 20).is_err());
        assert!(open_playback(24000, 0).is_err());
        assert!(latency_frames(i32::MAX as u32, u32::MAX).is_err());
    }
    #[test]
    fn stable_names_and_cli_format() {
        for bad in [
            "",
            "123",
            "0",
            "bad name",
            "a/b",
            "é",
            "bad\n",
            "\0",
            &"a".repeat(129),
        ] {
            assert!(validate_source_name(bad).is_err());
        }
        let sources = ["Micstream", "speaker.monitor", "alsa_input.hw:1-2.3", "45"].map(|n| {
            AudioSourceInfo {
                name: n.into(),
                description: "Device".into(),
            }
        });
        assert_eq!(
            format_source_list(&sources),
            "Micstream\nalsa_input.hw:1-2.3"
        );
        assert_eq!(format_source_list(&[]), "none");
    }
    #[tokio::test]
    async fn write_is_framed_and_stop_is_idempotent() {
        let (tx, mut chunks) = Chunks::channel();
        let mut stream = PlaybackStream {
            backend: None,
            tx: Some(tx),
        };
        assert!(stream.write(&[1]).await.is_err());
        stream.write(&[1, 2, 3, 4]).await.unwrap();
        let mut buf = [0; 3];
        assert_eq!(chunks.read(None, &mut buf), Poll::Ready(3));
        assert_eq!(buf, [1, 2, 3]);
        assert_eq!(chunks.read(None, &mut buf), Poll::Ready(1));
        assert_eq!(buf[0], 4);
        assert_eq!(chunks.read(None, &mut buf), Poll::Pending);
        stream.stop();
        stream.stop();
        assert!(stream.write(&[0; 2]).await.is_err());
        assert_eq!(chunks.read(None, &mut buf), Poll::Ready(0));
        assert!(play_pcm_s16le(24000, &[1]).await.is_err());
    }

    fn wav(channels: u16, samples: &[i16]) -> Vec<u8> {
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0".to_vec();
        bytes.extend(channels.to_le_bytes());
        bytes.extend(44100u32.to_le_bytes());
        bytes.extend((88200 * u32::from(channels)).to_le_bytes());
        bytes.extend((channels * 2).to_le_bytes());
        bytes.extend(b"\x10\0JUNK\x01\0\0\0a\0data");
        bytes.extend((samples.len() as u32 * 2).to_le_bytes());
        bytes.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
        let len = bytes.len() as u32 - 8;
        bytes[4..8].copy_from_slice(&len.to_le_bytes());
        bytes
    }
    #[test]
    fn pcm16_wav_with_padded_chunk_and_stereo_extremes() {
        let mono = wav(1, &[1, -1]);
        assert_eq!(parse_wav(&mono).unwrap(), (44100, vec![1, 0, 255, 255]));
        let stereo = wav(2, &[32767, 32767, -32768, -32768, 200, -100]);
        assert_eq!(
            parse_wav(&stereo).unwrap(),
            (44100, vec![255, 127, 0, 128, 50, 0])
        );
    }
    #[test]
    fn rejects_bad_headers_and_truncation() {
        let bytes = wav(1, &[1, 2]);
        for end in 0..bytes.len() {
            assert!(parse_wav(&bytes[..end]).is_err());
        }
        for offset in [0, 4, 8, 12, 16, 20, 22, 24, 28, 32, 34, 40, 46, 50] {
            let mut bad = bytes.clone();
            bad[offset] = 255;
            assert!(parse_wav(&bad).is_err(), "offset {offset}");
        }
        assert!(parse_wav(&wav(2, &[1])).is_err());
        assert!(parse_wav(&wav(3, &[1, 2, 3])).is_err());
    }
}
