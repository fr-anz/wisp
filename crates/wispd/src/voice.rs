//! Local push-to-talk and endpointed microphone recording.
mod parakeet;
use anyhow::{Context, Result, bail, ensure};
use std::{env, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{oneshot, watch},
    task::JoinHandle,
    time::timeout,
};
use wisp_protocol::SttBackend;

const BYTES_PER_SEC: usize = 16000 * 2;
const LIMIT: usize = 30 * BYTES_PER_SEC;

fn whisper() -> Result<(PathBuf, PathBuf)> {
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
        crate::linux::tool("whisper-cli"),
        "Need whisper-cli on PATH"
    );
    Ok((model, vad))
}

#[derive(Default)]
pub struct Stt(parakeet::Cache);

pub enum Recognizer {
    Parakeet(std::sync::Arc<parakeet::Runtime>),
    Whisper(PathBuf, PathBuf),
}

fn select(preference: SttBackend, available: bool) -> SttBackend {
    match preference {
        SttBackend::Auto if available => SttBackend::Parakeet,
        SttBackend::Auto => SttBackend::Whisper,
        other => other,
    }
}

impl Stt {
    /// Best-effort preflight. Transcription retries if startup fails.
    pub async fn warm(&self, preference: SttBackend) {
        if preference != SttBackend::Whisper
            && let Ok(runtime) = self.0.get().await
        {
            let _ = runtime.warm().await;
        }
    }

    pub async fn resolve(&self, preference: SttBackend) -> Result<Recognizer> {
        if preference != SttBackend::Whisper {
            let runtime = self.0.get().await;
            if select(preference, runtime.is_ok()) == SttBackend::Parakeet {
                return Ok(Recognizer::Parakeet(runtime.map_err(|e| {
                    anyhow::anyhow!("Parakeet unavailable ({e}). Run wisp models install-parakeet")
                })?));
            }
        }
        let (model, vad) = whisper()?;
        Ok(Recognizer::Whisper(model, vad))
    }

    pub async fn status(&self, preference: SttBackend) -> String {
        self.status_snapshot(preference).await.summary
    }

    pub async fn status_snapshot(&self, preference: SttBackend) -> wisp_protocol::SttStatus {
        let pk = self.0.get().await;
        let wh = whisper();
        let selected = select(preference, pk.is_ok());
        let active = match selected {
            SttBackend::Parakeet if pk.is_ok() => "parakeet",
            SttBackend::Whisper if wh.is_ok() => "whisper",
            _ => "none",
        };
        let parakeet_available = pk.is_ok();
        let whisper_available = wh.is_ok();
        let pk = pk.map_or_else(
            |e| format!("unavailable ({e}). Run wisp models install-parakeet"),
            |_| "available".into(),
        );
        let wh = wh.map_or_else(|e| format!("unavailable ({e})"), |_| "available".into());
        let capture = crate::linux::audio_status().1;
        wisp_protocol::SttStatus {
            preference,
            active: (active != "none").then(|| active.into()),
            parakeet_available,
            whisper_available,
            summary: format!(
                "STT {preference} · active {active}\nParakeet: {pk}\nWhisper: {wh}\nCapture: {capture}"
            ),
        }
    }
}

// A cancelled worker can briefly overlap a new capture during teardown.
pub(crate) struct Mic(watch::Sender<usize>);
impl Mic {
    pub(crate) fn new(active: watch::Sender<usize>) -> Self {
        active.send_modify(|n| *n += 1);
        Self(active)
    }
}
impl Drop for Mic {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

pub struct Focus {
    pub id: u64,
    pub app_id: String,
}

impl Focus {
    async fn capture() -> Option<Self> {
        Self::from_windows(crate::linux::desktop::snapshot().await.ok()?.windows)
    }

    fn from_windows(windows: Vec<crate::linux::desktop::Window>) -> Option<Self> {
        windows
            .into_iter()
            .find(|window| window.is_focused)
            .map(|window| Self {
                id: window.id,
                app_id: window.app_id,
            })
    }
}

pub struct Recording {
    onset: Option<oneshot::Receiver<()>>,
    release: Option<oneshot::Sender<()>>,
    worker: JoinHandle<Result<(Vec<u8>, Option<Focus>)>>,
    recognizer: Recognizer,
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Recording {
    pub fn start(
        recognizer: Recognizer,
        active: watch::Sender<usize>,
        stream: impl AsyncRead + Unpin + Send + 'static,
        automatic: bool,
        mut meter: impl FnMut(Option<f32>) + Send + 'static,
    ) -> Self {
        let (release, rx) = oneshot::channel();
        let (onset_tx, onset_rx) = oneshot::channel();
        let mic = Mic::new(active);
        let worker = tokio::spawn(async move {
            let capture = async {
                let result = if automatic {
                    collect_utterance(stream, rx, Some(onset_tx), |v| meter(Some(v))).await
                } else {
                    let result = timeout(
                        Duration::from_secs(30),
                        collect(stream, rx, |v| meter(Some(v))),
                    )
                    .await
                    .context("Recording exceeded 30 seconds. Discarded.");
                    meter(None);
                    result?
                };
                drop(mic);
                result
            };
            let (audio, focus) = tokio::join!(capture, Focus::capture());
            Ok((audio?, focus))
        });
        Self {
            onset: automatic.then_some(onset_rx),
            release: Some(release),
            worker,
            recognizer,
        }
    }
    /// Available once for automatic recordings, including after speech begins.
    pub fn on_speech(&mut self) -> Option<oneshot::Receiver<()>> {
        self.onset.take()
    }

    pub fn take_release(&mut self) -> oneshot::Sender<()> {
        self.release.take().unwrap()
    }
    pub fn finished(&self) -> bool {
        self.worker.is_finished()
    }

    pub async fn finish(mut self) -> Result<(String, Option<Focus>)> {
        let _ = self.release.take().unwrap().send(());
        self.transcribe(|| {}).await
    }
    pub async fn transcribe(mut self, ready: impl FnOnce()) -> Result<(String, Option<Focus>)> {
        let (samples, focus) = (&mut self.worker).await??;
        ready();
        let (model, vad) = match &self.recognizer {
            Recognizer::Parakeet(runtime) => {
                return Ok((runtime.transcribe(&samples).await?, focus));
            }
            Recognizer::Whisper(model, vad) => (model, vad),
        };
        let mut child = Command::new("whisper-cli")
            .arg("-m")
            .arg(model)
            .arg("--vad")
            .arg("-vm")
            .arg(vad)
            .args(["-sns", "-nf", "-vt", "0.50", "-vp", "120"])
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
        Ok((transcript(&text)?, focus))
    }
}

pub use wisp_audio::validate_source_name as validate_source;

#[cfg(not(test))]
pub(crate) async fn open_microphone(source: Option<String>) -> Result<wisp_audio::CaptureStream> {
    tokio::task::spawn_blocking(move || wisp_audio::open_capture(source.as_deref(), 16_000, 20))
        .await?
}

#[cfg(test)]
pub(crate) async fn open_microphone(
    source: Option<String>,
) -> Result<impl AsyncRead + Unpin + Send> {
    if let Some(name) = source {
        validate_source(&name)?;
    }
    // Feed one meter update and keep the peer alive until Release or Stop.
    let (reader, mut writer) = tokio::io::duplex(4 * FRAME);
    writer.write_all(&[1; 4 * FRAME]).await?;
    Ok(reader.chain(writer))
}

fn transcript(raw: &str) -> Result<String> {
    let mut clean = String::new();
    let mut rest = raw.trim();
    ensure!(
        !rest.chars().any(char::is_control),
        "Expected one spoken command"
    );
    while let Some(i) = rest.find(['[', '(']) {
        clean.push_str(&rest[..i]);
        let close = if rest.as_bytes()[i] == b'[' { ']' } else { ')' };
        let Some((label, tail)) = rest[i + 1..].split_once(close) else {
            rest = &rest[i..];
            break;
        };
        let label = label.trim().to_ascii_lowercase().replace('_', " ");
        if matches!(
            label.as_str(),
            "blank audio"
                | "inaudible"
                | "music"
                | "clicking"
                | "keyboard clicking"
                | "typing"
                | "silence"
                | "noise"
                | "background noise"
                | "applause"
                | "laughter"
                | "breathing"
                | "unintelligible"
                | "no speech"
        ) {
            clean.push(' ');
        } else {
            clean.push_str(&rest[i..rest.len() - tail.len()]);
        }
        rest = tail;
    }
    clean.push_str(rest);
    let text = clean
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    ensure!(
        text.chars().any(char::is_alphanumeric)
            && !matches!(
                text.to_ascii_lowercase().as_str(),
                "uh" | "um" | "hm" | "hmm" | "ah" | "mm" | "oh" | "a" | "i"
            ),
        "No speech detected"
    );
    Ok(text)
}

// 20 ms at 16 kHz, mono signed little-endian PCM.
const FRAME: usize = BYTES_PER_SEC / 50;
const PRE_ROLL: usize = 20;
const ONSET: usize = 9;

#[derive(Default)]
struct HighPass {
    z1: f64,
    z2: f64,
}

impl HighPass {
    // 90 Hz Butterworth biquad, transposed direct form II. Keep state across frames.
    fn apply(&mut self, frame: &mut [u8]) {
        for sample in frame.as_chunks_mut::<2>().0 {
            let x = i16::from_le_bytes(*sample) as f64 * 0.9753184320492829;
            let y = x + self.z1;
            self.z1 = -2.0 * x + 1.9500275914987848 * y + self.z2;
            self.z2 = x - 0.951246136698347 * y;
            *sample = (y.round() as i16).to_le_bytes();
        }
    }
}

fn pcm(bytes: &[u8]) -> impl Iterator<Item = f32> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&b| i16::from_le_bytes(b) as f32 / 32768.)
}

fn rms(frame: &[u8]) -> f32 {
    (pcm(frame).map(|x| x * x).sum::<f32>() / (frame.len() / 2) as f32).sqrt()
}

fn normalize(samples: &mut [u8], floor: Option<f32>) {
    let levels: Vec<_> = samples.chunks(FRAME).map(rms).collect();
    // Push-to-talk has no ambient lead-in guarantee. Estimate from the quietest
    // fifth only when there is sufficient contrast to the loudest frames.
    let floor = floor.unwrap_or_else(|| {
        let mut sorted = levels.clone();
        sorted.sort_unstable_by(f32::total_cmp);
        let low = sorted[sorted.len() / 5];
        if low * 2.0 < sorted[sorted.len() - 1] {
            low
        } else {
            0.0
        }
    });
    let threshold = (floor * 1.8 + 0.002).max(0.007);
    let mut energy = 0.;
    let mut count = 0;
    for &level in &levels {
        if level >= threshold {
            energy += level * level;
            count += 1;
        }
    }
    let peak = pcm(samples).map(f32::abs).fold(0., f32::max);
    let gain = if count == 0 {
        1.
    } else {
        (0.12 / (energy / count as f32).sqrt()).min(12.)
    };
    // One gain per utterance avoids pumping. Ramp the soft gate between frames.
    let mut previous = None;
    for (frame, level) in samples.chunks_mut(FRAME).zip(levels) {
        let gate = 0.2 + 0.8 * ((level - floor) / (threshold - floor)).clamp(0., 1.);
        let from = previous.replace(gate).unwrap_or(gate);
        let n = (frame.len() / 2) as f32;
        for (i, sample) in frame.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let scale = gain * (from + (gate - from) * (i + 1) as f32 / n);
            let mut x = i16::from_le_bytes(*sample) as f32 / 32768. * scale;
            if peak * gain > 0.8 && x.abs() > 0.8 {
                x = x.signum() * (0.8 + 0.0999 * ((x.abs() - 0.8) * 10.).tanh());
            }
            *sample = ((x * 32768.).round() as i16).to_le_bytes();
        }
    }
}

#[derive(Default)]
struct Endpoint {
    onset: Option<oneshot::Sender<()>>,
    floor: f32,
    voiced: usize,
    total: usize,
    quiet: usize,
    started: bool,
    peak_db: Option<f32>,
    steady: usize,
    steady_lo: f32,
    steady_hi: f32,
}

impl Endpoint {
    fn observe(&mut self, level: f32) {
        let threshold = if self.started {
            (self.floor * 1.8 + 0.002).max(0.007)
        } else {
            (self.floor * 3.0 + 0.006).max(0.014)
        };
        if level >= threshold {
            self.voiced += 1;
            self.total += 1;
            self.quiet = 0;
            if self.voiced == ONSET && !self.started {
                self.started = true;
                if let Some(tx) = self.onset.take() {
                    let _ = tx.send(());
                }
            }
            let db = 20.0 * level.log10();
            let peak = self.peak_db.get_or_insert(db);
            *peak = peak.max(db);
            if self.started && db <= *peak - 10.0 {
                let lo = self.steady_lo.min(db);
                let hi = self.steady_hi.max(db);
                // Softer speech can stay below the peak but still vary more than a fan.
                if self.steady > 0 && hi - lo <= 3.0 {
                    self.steady_lo = lo;
                    self.steady_hi = hi;
                    self.steady += 1;
                } else {
                    self.steady_lo = db;
                    self.steady_hi = db;
                    self.steady = 1;
                }
            } else {
                self.steady = 0;
            }
        } else {
            if !self.started {
                self.total = 0;
                self.peak_db = None;
            }
            self.steady = 0;
            self.voiced = 0;
            self.quiet += 1;
            let rate = if level < self.floor { 0.2 } else { 0.02 };
            self.floor += rate * (level - self.floor);
        }
    }
}

async fn collect_utterance(
    mut stream: impl AsyncRead + Unpin,
    mut release: oneshot::Receiver<()>,
    onset: Option<oneshot::Sender<()>>,
    mut level: impl FnMut(f32),
) -> Result<Vec<u8>> {
    let mut samples = Vec::new();
    let mut ring: std::collections::VecDeque<[u8; FRAME]> =
        std::collections::VecDeque::with_capacity(PRE_ROLL + ONSET);
    let mut filter = HighPass::default();
    let mut endpoint = Endpoint {
        onset,
        ..Default::default()
    };
    let mut calibration = [0.0; 10];
    let mut frame = [0; FRAME];
    let start = tokio::time::Instant::now();
    for i in 1..=1000 {
        let deadline = start + Duration::from_secs(if endpoint.started { 20 } else { 8 });
        tokio::select! {
            biased;
            signal=&mut release=>{
                signal.context("Cancelled")?;
                for frame in ring.drain(..) {
                    samples.extend_from_slice(&frame);
                }
                ensure!(samples.iter().any(|&b|b!=0),"No speech detected");
                break;
            }
            _=tokio::time::sleep_until(deadline)=>{
                ensure!(endpoint.started,"No speech detected");
                break;
            }
            read=stream.read_exact(&mut frame)=>{read.context("Microphone stream ended unexpectedly")?;}
        }
        filter.apply(&mut frame);
        let power = rms(&frame);
        if endpoint.started {
            samples.extend_from_slice(&frame);
        } else {
            if ring.len() == PRE_ROLL + ONSET {
                ring.pop_front();
            }
            ring.push_back(frame);
        }
        if i <= calibration.len() && !endpoint.started {
            calibration[i - 1] = power;
            if i < calibration.len() {
                continue;
            }
            let mut sorted = calibration;
            sorted.sort_unstable_by(f32::total_cmp);
            let low = sorted[sorted.len() / 4];
            endpoint.floor = if low >= 0.08 { 0. } else { low };
            for value in calibration {
                endpoint.observe(value);
            }
        } else {
            endpoint.observe(power);
        }
        if endpoint.started && !ring.is_empty() {
            for frame in ring.drain(..) {
                samples.extend_from_slice(&frame);
            }
        }
        if i % 4 == 0 {
            level(((power - endpoint.floor * 1.3).max(0.) * 10.).min(1.));
        }
        ensure!(endpoint.started || i < 400, "No speech detected");
        // A fan above the continuation threshold can otherwise hold the mic open.
        if endpoint.steady >= 38 {
            endpoint.quiet = endpoint.steady;
            break;
        }
        let quiet_limit = if endpoint.total >= 25 { 38 } else { 45 };
        if endpoint.started && endpoint.quiet >= quiet_limit {
            break;
        }
    }
    ensure!(
        endpoint.started && endpoint.total >= 11,
        "No speech detected"
    );
    samples.truncate(
        samples
            .len()
            .saturating_sub(endpoint.quiet.saturating_sub(12) * FRAME),
    );
    normalize(&mut samples, Some(endpoint.floor));
    Ok(samples)
}

async fn collect(
    mut stream: impl AsyncRead + Unpin,
    mut release: oneshot::Receiver<()>,
    mut level: impl FnMut(f32),
) -> Result<Vec<u8>> {
    let mut samples = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        tokio::select! {
            biased;
            signal = &mut release => {
                signal.context("Cancelled")?;
                ensure!(samples.len().is_multiple_of(2) && samples.iter().any(|&b| b != 0), "No audio captured");
                HighPass::default().apply(&mut samples);
                normalize(&mut samples, None);
                return Ok(samples);
            }
            read = timeout(Duration::from_secs(2),stream.read(&mut chunk)) => {
                let n = read.context("No audio data. Check microphone access.")??;
                if n == 0 { bail!("Microphone stream ended unexpectedly"); }
                ensure!(samples.len()+n <= LIMIT,"Recording too long. Discarded.");
                let before = samples.len() / (4 * FRAME);
                samples.extend_from_slice(&chunk[..n]);
                for i in before..samples.len() / (4 * FRAME) {
                    level((rms(&samples[i * 4 * FRAME..(i+1) * 4 * FRAME]) * 10.).min(1.));
                }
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

    #[test]
    fn recording_focus_captures_only_the_focused_window_identity() {
        let settings = crate::linux::desktop::Window {
            id: 7,
            pid: 6,
            app_id: "dev.wisp.App".into(),
            title: "Wisp".into(),
            is_focused: false,
            workspace_id: 1,
            layout: serde_json::Value::Null,
        };
        let mut target = settings.clone();
        target.id = 9;
        target.app_id = "kitty".into();
        target.is_focused = true;
        let focus = Focus::from_windows(vec![settings.clone(), target]).unwrap();
        assert_eq!(focus.id, 9);
        assert_eq!(focus.app_id, "kitty");
        assert!(Focus::from_windows(vec![settings.clone()]).is_none());
        let mut settings = settings;
        settings.is_focused = true;
        let focus = Focus::from_windows(vec![settings]).unwrap();
        assert_eq!(focus.id, 7);
        assert_eq!(focus.app_id, "dev.wisp.App");
    }

    #[test]
    fn backend_selection() {
        use SttBackend::*;
        assert_eq!(select(Auto, false), Whisper);
        assert_eq!(select(Auto, true), Parakeet);
        assert_eq!(select(Whisper, true), Whisper);
        assert_eq!(select(Parakeet, false), Parakeet);
    }

    #[tokio::test]
    async fn noise_escape_trims_fan_but_keeps_modulated_speech() {
        for modulated in [false, true] {
            let mut data = tone(500., 0.002, 20);
            data.extend(tone(500., 0.3, 20));
            if modulated {
                for _ in 0..4 {
                    for amp in [0.025, 0.075, 0.025, 0.2] {
                        data.extend(tone(500., amp, 15));
                    }
                }
            }
            let before = data.len() / FRAME;
            data.extend(tone(500., 0.04, 80));
            let mut input = data.as_slice();
            let (_tx, rx) = oneshot::channel();
            let audio = collect_utterance(&mut input, rx, None, |_| {})
                .await
                .unwrap();
            assert_eq!(input.len() / FRAME, 80 - 38);
            assert_eq!(audio.len() / FRAME, before + 12);
        }
    }

    fn tone(hz: f32, amplitude: f32, frames: usize) -> Vec<u8> {
        (0..frames * FRAME / 2)
            .flat_map(|i| {
                let phase = std::f32::consts::TAU * hz * (i % 16000) as f32 / 16000.;
                ((phase.sin() * amplitude * 32768.) as i16).to_le_bytes()
            })
            .collect()
    }

    #[test]
    fn rumble_filter() {
        let mut dc = 8000i16.to_le_bytes().repeat(FRAME * 3);
        HighPass::default().apply(&mut dc);
        assert_eq!(rms(&dc[2 * FRAME..]), 0.);
        for hz in [50., 60., 400., 1000.] {
            let mut bytes = tone(hz, 0.25, 10);
            let before = rms(&bytes[2 * FRAME..]);
            let mut hp = HighPass::default();
            for frame in bytes.chunks_mut(FRAME) {
                hp.apply(frame);
            }
            let ratio = rms(&bytes[2 * FRAME..]) / before;
            if hz < 90. {
                assert!(ratio < 0.43);
            } else {
                assert!((0.99..1.01).contains(&ratio));
            }
        }
    }

    #[test]
    fn quiet_gain_gate_and_peak_limit() {
        for amplitude in [0.011, 0.035, 0.4] {
            let mut audio = tone(500., amplitude, 20);
            let before = rms(&audio);
            normalize(&mut audio, None);
            assert!((rms(&audio) - (before * 12.).min(0.12)).abs() < 0.001);
        }
        let mut audio = tone(500., 0.025, 30);
        audio[4..6].copy_from_slice(&i16::MAX.to_le_bytes());
        audio.extend(tone(500., 0.004, 5));
        normalize(&mut audio, Some(0.003));
        assert!(pcm(&audio).all(|v| v.abs() <= 0.90));
        assert!(rms(&audio[31 * FRAME..]) < 0.01);
    }

    #[test]
    fn clean_artifacts_and_preserve_commands() {
        for raw in [
            "[BLANK_AUDIO]",
            "(keyboard clicking).",
            "[INAUDIBLE] (music)",
            "(clicking)",
            "...",
        ] {
            assert_eq!(
                transcript(raw).unwrap_err().to_string(),
                "No speech detected"
            );
        }
        assert_eq!(
            transcript("[music] open (clicking) Firefox!").unwrap(),
            "open Firefox"
        );
        assert_eq!(
            transcript("find (rust) [docs]").unwrap(),
            "find (rust) [docs]"
        );
        assert!(transcript("open\nclose").is_err());
    }

    #[test]
    fn microphone_names_and_listing() {
        for name in [
            "clear_voice_laptop",
            "Micstream",
            "alsa_input.hw:1-2.3",
            &"a".repeat(128),
        ] {
            validate_source(name).unwrap();
        }
        for name in ["", "name\n", "a b", "a/b", "$(cmd)", "é", &"a".repeat(129)] {
            assert!(validate_source(name).is_err());
        }
        let sources = [
            "sink.monitor",
            "Micstream",
            "alsa_input.hw:1",
            "123",
            "bad name",
        ]
        .map(|name| wisp_audio::AudioSourceInfo {
            name: name.into(),
            description: String::new(),
        });
        assert_eq!(
            wisp_audio::format_source_list(&sources),
            "Micstream\nalsa_input.hw:1"
        );
    }

    #[tokio::test]
    async fn fan_and_burst() {
        let mut seed = 1u32;
        let mut data: Vec<u8> = (0..400 * FRAME / 2)
            .flat_map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (((seed >> 16) as i16) / 20).to_le_bytes()
            })
            .collect();
        let (_tx, rx) = oneshot::channel();
        let mut levels = Vec::new();
        let error = collect_utterance(&data[..], rx, None, |v| levels.push(v))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "No speech detected");
        assert!(levels.iter().all(|&v| v < 0.02));
        data[100 * FRAME..120 * FRAME].copy_from_slice(&tone(500., 0.2, 20));
        // Above continuation but below onset.
        data[120 * FRAME..130 * FRAME].copy_from_slice(&tone(500., 0.093, 10));
        let (_tx, rx) = oneshot::channel();
        let audio = collect_utterance(&data[..], rx, None, |_| {})
            .await
            .unwrap();
        assert_eq!(audio.len() / FRAME, 20 + 30 + 12);
        assert!(rms(&audio[..19 * FRAME]) < 0.012);
    }

    #[tokio::test]
    async fn speech_during_fan_calibration() {
        let mut data = tone(500., 0.04, 5);
        data.extend(tone(500., 0.2, 15));
        data.extend(tone(500., 0.04, 60));
        let (_tx, rx) = oneshot::channel();
        let audio = collect_utterance(&data[..], rx, None, |_| {})
            .await
            .unwrap();
        assert_eq!(audio.len() / FRAME, 5 + 15 + 12);
    }

    #[tokio::test]
    async fn reject_ambient_modulation_and_short_pops() {
        for burst in [0, 8, 9, 10] {
            let mut data = tone(500., 0.019, 5);
            data.extend(tone(500., 0.04, 10));
            data.extend(tone(500., 0.2, burst));
            data.extend(vec![0; 400 * FRAME]);
            let (_tx, rx) = oneshot::channel();
            assert_eq!(
                collect_utterance(&data[..], rx, None, |_| {})
                    .await
                    .unwrap_err()
                    .to_string(),
                "No speech detected"
            );
        }
    }

    #[test]
    fn filter_isolated_fillers_only() {
        for word in ["Uh.", "um", "hm", "hmm", "ah", "mm", "oh", "A", "I"] {
            assert_eq!(
                transcript(word).unwrap_err().to_string(),
                "No speech detected"
            );
        }
        for word in ["ok", "no", "up", "go", "stop", "um open tabs"] {
            assert_eq!(transcript(word).unwrap(), word);
        }
    }

    #[tokio::test]
    async fn quiet_burst_after_long_lead_in() {
        let mut data = vec![0; 200 * FRAME];
        data.extend(tone(500., 0.023, 20));
        data.extend(vec![0; 60 * FRAME]);
        let (_tx, rx) = oneshot::channel();
        let audio = collect_utterance(&data[..], rx, None, |_| {})
            .await
            .unwrap();
        assert_eq!(audio.len() / FRAME, 20 + 20 + 12);
        assert_eq!(rms(&audio[..20 * FRAME]), 0.);
        assert!((rms(&audio[21 * FRAME..40 * FRAME]) - 0.12).abs() < 0.005);
    }

    #[tokio::test]
    async fn keeps_softer_speech_and_mid_sentence_pauses() {
        for pause in [0, 25, 30] {
            let mut data = tone(500., 0.2, 30);
            data.extend(vec![0; pause * FRAME]);
            for _ in 0..5 {
                data.extend(tone(500., 0.04, 5));
                data.extend(tone(500., 0.06, 5));
            }
            data.extend(tone(500., 0.2, 15));
            let spoken = data.len() / FRAME;
            data.extend(vec![0; 50 * FRAME]);
            let (_tx, rx) = oneshot::channel();
            let audio = collect_utterance(data.as_slice(), rx, None, |_| {})
                .await
                .unwrap();
            assert!(audio.len() / FRAME >= spoken, "pause = {pause}");
        }
    }

    #[tokio::test]
    async fn adaptive_endpoint() {
        for (speech, quiet) in [(11, 45), (24, 45), (25, 38), (50, 38)] {
            let mut data = tone(1000., 0.18, speech);
            data.extend(vec![0; 50 * FRAME]);
            let mut input = data.as_slice();
            let (_tx, rx) = oneshot::channel();
            let audio = collect_utterance(&mut input, rx, None, |_| {})
                .await
                .unwrap();
            assert_eq!(input.len() / FRAME, 50 - quiet);
            assert_eq!(audio.len() / FRAME, speech + 12);
        }
    }

    #[test]
    fn onset_fires_at_first_confirmed_frame() {
        let (tx, mut rx) = oneshot::channel();
        let mut endpoint = Endpoint {
            onset: Some(tx),
            ..Default::default()
        };
        for _ in 1..ONSET {
            endpoint.observe(0.2);
            assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        }
        endpoint.observe(0.2);
        assert!(endpoint.started);
        assert_eq!(rx.try_recv(), Ok(()));
    }

    #[tokio::test]
    async fn endpoint_and_levels() {
        for (sound, expected) in [(7, None), (12, Some(24)), (1001, Some(1000))] {
            let mut data = tone(1000., 0.18, sound);
            data.resize(data.len() + 500 * FRAME, 0);
            let (_tx, rx) = oneshot::channel();
            let mut levels = vec![];
            let audio = collect_utterance(data.as_slice(), rx, None, |v| levels.push(v)).await;
            assert_eq!(audio.ok().map(|a| a.len() / FRAME), expected);
            assert_eq!(
                levels.len(),
                match sound {
                    7 => 400,
                    12 => 57,
                    _ => 1000,
                } / 4
                    - 2
            );
            assert_eq!(levels[0], if sound == 7 { 0. } else { 1. });
            if sound == 12 {
                assert_eq!(levels.last(), Some(&0.));
            }
        }
        let (_tx, rx) = oneshot::channel();
        assert!(
            collect_utterance(vec![0; 400 * FRAME].as_slice(), rx, None, |_| {})
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn manual_endpoint() {
        let (tx, rx) = oneshot::channel();
        let mut tx = Some(tx);
        let mut ticks = 0;
        let audio = collect_utterance(tone(500., 0.2, 15).as_slice(), rx, None, |_| {
            ticks += 1;
            if ticks == 1 {
                tx.take().unwrap().send(()).unwrap()
            }
        })
        .await
        .unwrap();
        assert_eq!(audio.len(), 12 * FRAME);
    }
    #[tokio::test]
    async fn reject_eof_and_overflow() {
        for (size, reason) in [(128, "ended unexpectedly"), (LIMIT + 2, "too long")] {
            let (_tx, rx) = oneshot::channel();
            let samples = vec![1; size];
            assert!(
                collect(&samples[..], rx, |_| {})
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
            let task = tokio::spawn(collect(reader, rx, |_| {}));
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
