//! Dedicated, synchronous CPU worker. Stdout is reserved for the IPC protocol.
use anyhow::{Context, Result, ensure};
use ort::{session::Session, value::TensorRef};
use parakeet_rs::{ExecutionConfig, ExecutionProvider, ParakeetTDT, Transcriber};
use serde_json::json;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{PermissionsExt, symlink},
    },
    path::Path,
};
use wisp_protocol::parakeet as pk;

const WINDOW: usize = 512;
const CONTEXT: usize = 64;
const RATE: usize = 16_000;

pub(super) fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn fd_path(file: &File) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

fn load(model_dir: &Path, ort_lib: &Path) -> Result<(ParakeetTDT, Option<Session>)> {
    let expected = super::file_identity(ort_lib)?;
    pk::verify_ort(ort_lib)?;
    let library = File::open(ort_lib)?;
    ensure!(
        super::identity(&library.metadata()?) == expected,
        "Runtime changed during open"
    );

    // parakeet-rs prefers FP32 filenames when present. Expose only the
    // manifest entries, keeping the verified inodes open through session load.
    let view = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let mut files = Vec::new();
    for (name, _, _) in pk::FILES.into_iter().chain([pk::SILERO]) {
        let path = model_dir.join(name);
        if name == pk::SILERO.0 && !path.try_exists()? {
            continue;
        }
        let file = File::open(path)?;
        symlink(fd_path(&file), view.path().join(name))?;
        files.push(file);
    }
    pk::verify(view.path())?;
    let env = ort::init_from(fd_path(&library))?.build()?;
    let config = ExecutionConfig::new()
        .with_environment(env)
        .with_execution_provider(ExecutionProvider::Cpu)
        .with_intra_threads(setting("WISP_STT_INTRA_THREADS", 4).clamp(1, 16) as usize)
        .with_inter_threads(setting("WISP_STT_INTER_THREADS", 1).clamp(1, 4) as usize);
    let silero = view.path().join(pk::SILERO.0);
    let vad = silero
        .is_file()
        .then(|| config.build_session(&silero))
        .transpose()?;
    Ok((
        ParakeetTDT::from_pretrained(view.path(), Some(config))?,
        vad,
    ))
}

pub fn run_worker(model_dir: &Path, ort_lib: &Path) -> Result<()> {
    let (mut model, mut vad) = load(model_dir, ort_lib)?;
    let max_rss = setting("WISP_STT_MAX_RSS_MIB", 0);
    serve(
        io::stdin().lock(),
        io::stdout().lock(),
        |audio| {
            let segments = match &mut vad {
                Some(session) => {
                    collect_speech_segments(&probabilities(session, &audio)?, audio.len())
                }
                None if audio.is_empty() => Vec::new(),
                None => vec![(0, audio.len())],
            };
            join_segments(&audio, segments, |segment| {
                Ok(model
                    .transcribe_samples(segment, RATE as u32, 1, None)?
                    .text)
            })
        },
        || max_rss != 0 && resident_kib().is_some_and(|rss| rss > max_rss.saturating_mul(1024)),
    )
}

// VmRSS is already in KiB, including on machines with non-4KiB pages.
fn resident_kib() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

pub(super) fn validate_length(len: usize) -> Result<()> {
    ensure!(
        len <= super::super::LIMIT && len.is_multiple_of(2),
        "Invalid PCM byte length {len}"
    );
    Ok(())
}

fn serve(
    mut input: impl Read,
    mut output: impl Write,
    mut transcribe: impl FnMut(Vec<f32>) -> Result<String>,
    mut retire: impl FnMut() -> bool,
) -> Result<()> {
    writeln!(output, "{}", json!({"ready":true}))?;
    output.flush()?;
    let mut bytes = Vec::new();
    loop {
        let mut header = [0; 4];
        if input.read(&mut header[..1])? == 0 {
            return Ok(());
        }
        input.read_exact(&mut header[1..])?;
        let len = u32::from_le_bytes(header) as usize;
        validate_length(len)?;
        bytes.resize(len, 0);
        input.read_exact(&mut bytes)?;
        let samples = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b) as f32 / 32768.0)
            .collect();
        let reply = match transcribe(samples) {
            Ok(text) => json!({"ok":true,"text":text}),
            Err(error) => json!({"ok":false,"error":error.to_string()}),
        };
        writeln!(output, "{reply}")?;
        output.flush()?;
        if retire() {
            return Ok(());
        }
    }
}

fn probabilities(session: &mut Session, audio: &[f32]) -> Result<Vec<f32>> {
    // Reset both the recurrent state and the 64-sample context per utterance.
    let mut state = [0f32; 256];
    let mut frame = [0f32; CONTEXT + WINDOW];
    let mut probs = Vec::with_capacity(audio.len().div_ceil(WINDOW));
    for chunk in audio.chunks(WINDOW) {
        frame[CONTEXT..CONTEXT + chunk.len()].copy_from_slice(chunk);
        frame[CONTEXT + chunk.len()..].fill(0.);
        let outputs = session.run(ort::inputs! {
            "input" => TensorRef::from_array_view(([1, frame.len()], &frame[..]))?,
            "state" => TensorRef::from_array_view(([2,1,128], &state[..]))?,
            "sr" => TensorRef::from_array_view(([] as [usize;0], &[RATE as i64][..]))?,
        })?;
        let (_, prob) = outputs["output"].try_extract_tensor::<f32>()?;
        probs.push(*prob.first().context("Missing Silero probability")?);
        let (_, next) = outputs["stateN"].try_extract_tensor::<f32>()?;
        ensure!(next.len() == state.len(), "Unexpected Silero state");
        state.copy_from_slice(next);
        frame.copy_within(WINDOW.., 0);
    }
    Ok(probs)
}

fn collect_speech_segments(probs: &[f32], len: usize) -> Vec<(usize, usize)> {
    const MIN_SPEECH: usize = RATE * 250 / 1000;
    const MIN_SILENCE: usize = RATE * 300 / 1000;
    const PAD: usize = RATE * 30 / 1000;
    let mut segments = Vec::new();
    let mut start = None;
    let mut silence = None;
    let mut finish = |begin: usize, end: usize| {
        if end.saturating_sub(begin) >= MIN_SPEECH {
            segments.push((begin.saturating_sub(PAD), (end + PAD).min(len)));
        }
    };
    for (i, &p) in probs.iter().enumerate() {
        let at = i * WINDOW;
        if p >= 0.55 {
            start.get_or_insert(at);
            silence = None;
        } else if p < 0.40
            && let Some(begin) = start
        {
            let end = *silence.get_or_insert(at);
            if at - end >= MIN_SILENCE {
                finish(begin, end);
                start = None;
                silence = None;
            }
        }
    }
    if let Some(begin) = start {
        finish(begin, len);
    }
    segments
}

fn join_segments(
    audio: &[f32],
    segments: Vec<(usize, usize)>,
    mut recognize: impl FnMut(Vec<f32>) -> Result<String>,
) -> Result<String> {
    let mut texts = Vec::new();
    for (start, end) in segments {
        let text = recognize(audio[start..end].to_vec())?;
        if !text.trim().is_empty() {
            texts.push(text.trim().to_owned());
        }
    }
    Ok(texts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_framing_rejects_oversized_and_odd_lengths() {
        assert!(validate_length(960_000).is_ok());
        for bytes in [
            960_002u32.to_le_bytes().to_vec(),
            3u32.to_le_bytes().to_vec(),
            vec![0, 0],
            vec![2, 0, 0, 0, 1],
        ] {
            assert!(serve(bytes.as_slice(), io::sink(), |_| unreachable!(), || false).is_err());
        }
        assert!(serve(io::empty(), io::sink(), |_| unreachable!(), || false).is_ok());
    }

    #[test]
    fn pcm_replies_before_retirement() -> Result<()> {
        let frame = [4, 0, 0, 0, 0, 128, 0, 64];
        let mut input = &frame.repeat(3)[..];
        let mut output = Vec::new();
        let mut count = 0;
        let mut retirement = [false, true].into_iter();
        serve(
            &mut input,
            &mut output,
            |samples| {
                assert_eq!(samples, [-1., 0.5]);
                count += 1;
                if count == 1 {
                    anyhow::bail!("fixture");
                }
                Ok("a\nb".into())
            },
            || retirement.next().unwrap(),
        )?;
        assert_eq!(input.len(), frame.len());
        let lines = String::from_utf8(output)?
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<Vec<serde_json::Value>>>()?;
        assert_eq!(
            lines,
            [
                json!({"ready":true}),
                json!({"ok":false,"error":"fixture"}),
                json!({"ok":true,"text":"a\nb"})
            ]
        );
        Ok(())
    }

    #[test]
    fn silero_segments_and_silence() -> Result<()> {
        assert!(collect_speech_segments(&[0.; 30], 30 * WINDOW).is_empty());
        assert!(collect_speech_segments(&[1.; 7], 7 * WINDOW).is_empty());
        let mut probs = vec![0.; 32];
        probs[1..10].fill(0.55);
        probs[3] = 0.4;
        probs[4] = 0.1;
        probs[22..].fill(0.9);
        let len = 32 * WINDOW - 17;
        assert_eq!(
            collect_speech_segments(&probs, len),
            [(WINDOW - 480, 10 * WINDOW + 480), (22 * WINDOW - 480, len)]
        );
        assert_eq!(collect_speech_segments(&[1.; 8], 4000), [(0, 4000)]);
        let mut words = [" open ", " ", "tabs "].into_iter();
        assert_eq!(
            join_segments(&[0.; 3], vec![(0, 1), (1, 2), (2, 3)], |_| Ok(words
                .next()
                .unwrap()
                .into()))?,
            "open tabs"
        );
        assert_eq!(join_segments(&[], vec![], |_| unreachable!())?, "");
        Ok(())
    }
}
