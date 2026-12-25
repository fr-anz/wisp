//! Local push-to-talk and endpointed PipeWire recording.
use anyhow::{Context, Result, bail, ensure};
use std::{env, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{oneshot, watch},
    task::JoinHandle,
    time::timeout,
};

const BYTES_PER_SEC: usize = 16000 * 2;
const LIMIT: usize = 15 * BYTES_PER_SEC;

fn models() -> Result<(PathBuf, PathBuf)> {
    use wisp_protocol::{SPEECH_MODEL, VAD_MODEL, model_dir};
    let path = |key, name: &str| -> Result<PathBuf> {
        match env::var_os(key) {
            Some(value) => Ok(PathBuf::from(value)),
            None => Ok(model_dir()?.join(name)),
        }
    };
    let base = path("WISP_MODEL", "ggml-base.en.bin")?;
    let model = if base.is_file() {
        base
    } else {
        path("WISP_MODEL", SPEECH_MODEL)?
    };
    let vad = path("WISP_VAD_MODEL", VAD_MODEL)?;
    ensure!(
        model.is_file() && vad.is_file(),
        "Missing speech or VAD model. Run wisp models install or check overrides"
    );
    ensure!(
        crate::linux::tool("pw-record") && crate::linux::tool("whisper-cli"),
        "Need pw-record and whisper-cli on PATH"
    );
    Ok((model, vad))
}

pub fn availability() -> String {
    match models() {
        Ok(_) => "configured (device access untested)".into(),
        Err(e) => format!("unavailable ({e})"),
    }
}

// A cancelled worker can briefly overlap a new capture during teardown.
struct Mic(watch::Sender<usize>);
impl Drop for Mic {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

pub struct Recording {
    release: Option<oneshot::Sender<()>>,
    worker: JoinHandle<Result<(Vec<u8>, Option<u64>)>>,
    models: (PathBuf, PathBuf),
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Recording {
    pub fn start(active: watch::Sender<usize>) -> Result<Self> {
        Self::spawn(active, None)
    }
    pub fn start_utterance(
        active: watch::Sender<usize>,
        level: impl FnMut(f32) + Send + 'static,
    ) -> Result<(Self, oneshot::Sender<()>)> {
        let mut recording = Self::spawn(active, Some(Box::new(level)))?;
        let release = recording.release.take().unwrap();
        Ok((recording, release))
    }
    fn spawn(
        active: watch::Sender<usize>,
        level: Option<Box<dyn FnMut(f32) + Send>>,
    ) -> Result<Self> {
        let models = models()?;
        let mut child = Command::new("pw-record")
            .args([
                "--raw",
                "--rate",
                "16000",
                "--channels",
                "1",
                "--format",
                "s16",
                "--latency",
                "20ms",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("Cannot start PipeWire capture")?;
        let stream = child.stdout.take().unwrap();
        let (release, rx) = oneshot::channel();
        active.send_modify(|n| *n += 1);
        let mic = Mic(active);
        let worker = tokio::spawn(async move {
            let capture = async {
                let result = if let Some(level) = level {
                    collect_utterance(stream, rx, level).await
                } else {
                    timeout(Duration::from_secs(15), collect(stream, rx))
                        .await
                        .context("Recording exceeded 15 seconds. Discarded.")?
                };
                ensure!(
                    child.try_wait()?.is_none(),
                    "PipeWire capture ended unexpectedly"
                );
                let _ = child.kill().await;
                drop(mic);
                result
            };
            let (audio, focus) = tokio::join!(capture, crate::linux::focus_id());
            Ok((audio?, focus))
        });
        Ok(Self {
            release: Some(release),
            worker,
            models,
        })
    }
    pub fn finished(&self) -> bool {
        self.worker.is_finished()
    }

    pub async fn finish(mut self) -> Result<(String, Option<u64>)> {
        let _ = self.release.take().unwrap().send(());
        self.transcribe(|| {}).await
    }
    pub async fn transcribe(mut self, ready: impl FnOnce()) -> Result<(String, Option<u64>)> {
        let (samples, focus) = (&mut self.worker).await??;
        ready();
        let (model, vad) = &self.models;
        let mut child = Command::new("whisper-cli")
            .arg("-m")
            .arg(model)
            .arg("--vad")
            .arg("-vm")
            .arg(vad)
            .args(["-ng", "-t", "4", "-nt", "-f", "-", "-otxt", "-of", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("Cannot start local transcription")?;
        let mut input = child.stdin.take().unwrap();
        input.write_all(&wav_header(samples.len() as u32)).await?;
        input.write_all(&samples).await?;
        drop(input);
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .take(1025)
            .read_to_end(&mut output)
            .await?;
        ensure!(output.len() <= 1024, "Transcript too long");
        ensure!(child.wait().await?.success(), "Local transcription failed");
        let text = String::from_utf8(output)?;
        let text = text.trim().trim_end_matches(['.', '!', '?']).trim();
        ensure!(!text.is_empty(), "No speech detected");
        ensure!(
            !text.chars().any(char::is_control),
            "Expected one spoken command"
        );
        Ok((text.into(), focus))
    }
}

// 20 ms frames, including pre-roll. Sample counts bound fast sources too.
const FRAME: usize = BYTES_PER_SEC / 50;
async fn collect_utterance(
    mut stream: impl AsyncRead + Unpin,
    mut release: oneshot::Receiver<()>,
    mut level: impl FnMut(f32),
) -> Result<Vec<u8>> {
    let mut samples = Vec::new();
    let mut frame = [0; FRAME];
    let (mut voiced, mut quiet, mut started) = (0, 0, false);
    let start = tokio::time::Instant::now();
    for i in 1..=1000 {
        let deadline = start + Duration::from_secs(if started { 20 } else { 8 });
        tokio::select! {
            biased;
            signal=&mut release=>{
                signal.context("Cancelled")?;
                ensure!(samples.iter().any(|&b|b!=0),"No speech detected");
                break;
            }
            _=tokio::time::sleep_until(deadline)=>{
                ensure!(started,"No speech detected");
                break;
            }
            read=stream.read_exact(&mut frame)=>{read.context("PipeWire capture ended unexpectedly")?;}
        }
        samples.extend_from_slice(&frame);
        let energy = frame
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| (i16::from_le_bytes(b) as f32 / 32768.).powi(2))
            .sum::<f32>();
        let rms = (energy / (FRAME / 2) as f32).sqrt();
        if i % 4 == 0 {
            level((rms * 8.).min(1.));
        }
        if rms >= 0.012 {
            voiced += 1;
            quiet = 0;
            started |= voiced >= 8;
        } else {
            voiced = 0;
            quiet += 1;
        }
        ensure!(started || i < 400, "No speech detected");
        if started && quiet >= 55 {
            break;
        }
    }
    Ok(samples)
}

async fn collect(
    mut stream: impl AsyncRead + Unpin,
    mut release: oneshot::Receiver<()>,
) -> Result<Vec<u8>> {
    let mut samples = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        tokio::select! {
            biased;
            signal = &mut release => {
                signal.context("Cancelled")?;
                ensure!(samples.len().is_multiple_of(2) && samples.iter().any(|&b| b != 0), "No audio captured");
                return Ok(samples);
            }
            read = timeout(Duration::from_secs(2),stream.read(&mut chunk)) => {
                let n = read.context("No PipeWire data. Check microphone access.")??;
                if n == 0 { bail!("PipeWire capture ended unexpectedly"); }
                ensure!(samples.len()+n <= LIMIT,"Recording too long. Discarded.");
                samples.extend_from_slice(&chunk[..n]);
            }
        }
    }
}

fn wav_header(n: u32) -> Vec<u8> {
    let mut header = b"RIFF".to_vec();
    header.extend((36 + n).to_le_bytes());
    header.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    header.extend(16000u32.to_le_bytes());
    header.extend(32000u32.to_le_bytes());
    header.extend(b"\x02\0\x10\0data");
    header.extend(n.to_le_bytes());
    header
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn endpoint_and_levels() {
        for (sound, expected) in [(7, None), (8, Some(63)), (1001, Some(1000))] {
            let mut data = vec![127; sound * FRAME];
            data.resize(data.len() + 500 * FRAME, 0);
            let (_tx, rx) = oneshot::channel();
            let mut levels = vec![];
            let audio = collect_utterance(data.as_slice(), rx, |v| levels.push(v)).await;
            assert_eq!(audio.ok().map(|a| a.len() / FRAME), expected);
            assert_eq!(levels.len(), expected.unwrap_or(400) / 4);
            assert_eq!(levels[0], 1.);
            if sound == 8 {
                assert_eq!(levels.last(), Some(&0.));
            }
        }
        let (_tx, rx) = oneshot::channel();
        assert!(
            collect_utterance(vec![0; 400 * FRAME].as_slice(), rx, |_| {})
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn manual_endpoint() {
        let (tx, rx) = oneshot::channel();
        let mut tx = Some(tx);
        let audio = collect_utterance(vec![1; 10 * FRAME].as_slice(), rx, |_| {
            tx.take().unwrap().send(()).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(audio.len(), 4 * FRAME);
    }
    #[tokio::test]
    async fn reject_eof_and_overflow() {
        for (size, reason) in [(128, "ended unexpectedly"), (LIMIT + 2, "too long")] {
            let (_tx, rx) = oneshot::channel();
            let samples = vec![1; size];
            assert!(
                collect(&samples[..], rx)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains(reason)
            );
        }
    }

    #[tokio::test]
    async fn silence_release_and_cancel() {
        for (value, cancel) in [(0, false), (1, false), (1, true)] {
            let (mut writer, reader) = tokio::io::duplex(2);
            let (tx, rx) = oneshot::channel();
            let task = tokio::spawn(collect(reader, rx));
            // A second write only completes once the worker has read the first.
            writer.write_all(&[value; 4]).await.unwrap();
            if cancel {
                drop(tx);
            } else {
                tx.send(()).unwrap();
            }
            let result = task.await.unwrap();
            assert_eq!(result.is_ok(), !cancel && value != 0);
        }
    }
}
