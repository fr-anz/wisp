//! Fixed cues and optional local synthesis share one cancellable playback gate.
use crate::safe_message::SafeMessage;
use anyhow::{Result, ensure};
use std::{
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};
use wisp_protocol::SpeechMode;

pub struct Output {
    mode: SpeechMode,
    worker: Option<JoinHandle<()>>,
    cancel: Option<oneshot::Sender<()>>,
    failed: Arc<AtomicBool>,
}

fn prompt(mode: SpeechMode, outcome: &Result<String>) -> Option<&'static [u8]> {
    if mode == SpeechMode::Off {
        return None;
    }
    match outcome {
        Err(_) => Some(include_bytes!("../prompts/error.pcm")),
        Ok(_) if mode == SpeechMode::Always => Some(include_bytes!("../prompts/done.pcm")),
        _ => None,
    }
}

impl Output {
    pub fn new(mode: SpeechMode) -> Self {
        Self {
            mode,
            worker: None,
            cancel: None,
            failed: Arc::default(),
        }
    }
    pub fn configure(&mut self, mode: SpeechMode) -> String {
        self.stop();
        self.mode = mode;
        self.failed.store(false, Ordering::Relaxed);
        self.status()
    }
    pub fn status(&self) -> String {
        let state = if self.busy() {
            "playing or cooling down"
        } else if self.failed.load(Ordering::Relaxed) {
            "playback failed. Check the output device"
        } else {
            crate::linux::audio_status().1
        };
        format!("Spoken replies: {:?} · {state}", self.mode)
    }
    pub fn busy(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| !w.is_finished())
    }
    pub fn stop(&mut self) {
        if let Some(tx) = self.cancel.take() {
            let _ = tx.send(());
        }
    }
    pub fn play(&mut self, outcome: &Result<String>) {
        let Some(data) = prompt(self.mode, outcome) else {
            return;
        };
        self.schedule(play_pcm(data));
    }
    pub fn speak_reply(&mut self, text: &str) {
        if self.mode == SpeechMode::Off {
            return;
        }
        self.speak(plain(text, 240));
    }
    pub fn speak_error(&mut self, error: &anyhow::Error) {
        if self.mode == SpeechMode::Off {
            return;
        }
        self.speak(error_reply(error));
    }
    fn speak(&mut self, text: String) {
        let cue = if text.starts_with("Error:") {
            include_bytes!("../prompts/error.pcm").as_slice()
        } else {
            include_bytes!("../prompts/done.pcm").as_slice()
        };
        self.schedule(async move {
            if synthesize(&text).await.is_err() {
                play_pcm(cue).await?;
            }
            Ok(())
        });
    }
    fn schedule(&mut self, playback: impl Future<Output = Result<()>> + Send + 'static) {
        if self.busy() {
            return;
        }
        let (tx, rx) = oneshot::channel();
        self.cancel = Some(tx);
        let failed = self.failed.clone();
        self.worker = Some(tokio::spawn(async move {
            tokio::select! {
                biased;
                _=rx=>(),
                result=timeout(Duration::from_secs(8),playback)=>{
                    failed.store(!matches!(result,Ok(Ok(()))),Ordering::Relaxed);
                }
            }
            sleep(Duration::from_millis(400)).await;
        }));
    }
}

const HIDDEN_ERROR: &str =
    "Error: Wisp hid this message because it may contain private information.";

/// Shows a message Wisp wrote itself when the error has one, on its own. Everything else in
/// the chain can carry outside text, so without one the root goes through the filter.
pub(crate) fn error_reply(error: &anyhow::Error) -> String {
    if let Some(message) = error.downcast_ref::<SafeMessage>() {
        return format!("Error: {message}");
    }
    let reply = plain(&format!("Error: {}", error.root_cause()), 200);
    if reply == "[redacted]" {
        return HIDDEN_ERROR.into();
    }
    // Keep the old pre-synthesis pass, including redaction of markers formed
    // by normalization. Display it too, so the bubble and voice agree.
    let reply = plain(&reply, 240);
    if reply == "[redacted]" {
        HIDDEN_ERROR.into()
    } else {
        reply
    }
}

fn date_like(group: &str) -> bool {
    let group = group.trim_matches(|c: char| !c.is_ascii_digit());
    let mut parts = group.split('-');
    let (Some(year), Some(month), Some(day), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    year.len() == 4
        && month.len() == 2
        && day.len() == 2
        && group.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        && matches!(month.parse::<u8>(), Ok(1..=12))
        && matches!(day.parse::<u8>(), Ok(1..=31))
}

fn sensitive_marker(text: &str) -> bool {
    // Keep compound labels such as accessToken and client_secret, but skip
    // ordinary continuations such as tokenizer and secretary.
    ["secret", "secrets", "token", "tokens", "otp", "pin"]
        .iter()
        .any(|label| {
            text.match_indices(label)
                .any(|(i, _)| !text[i + label.len()..].starts_with(char::is_alphabetic))
        })
        || text
            .match_indices("sk-")
            .any(|(i, _)| !text[..i].ends_with(char::is_alphanumeric))
}

pub fn plain(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = text.to_lowercase();
    if [
        "password",
        "passwd",
        "passcode",
        "api key",
        "api_key",
        "apikey",
        "private key",
        "bearer ",
        "ghp_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "passphrase",
        "one-time code",
        "verification code",
        "access key",
        "login code",
        "credential",
        "recovery phrase",
        "seed phrase",
        "authorization:",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
        || sensitive_marker(&lower)
        // Keep spaced and punctuated codes together without adding counts
        // across unrelated words. Exempt only a complete date-shaped group.
        || lower.split(char::is_alphabetic).any(|group| {
            group.bytes().filter(u8::is_ascii_digit).count() >= 6 && !date_like(group)
        })
        || lower.split_whitespace().any(|w| {
            w.len() > 32
                || (w.contains("eyj") && w.matches('.').count() >= 2)
                || w.split(|c: char| !c.is_ascii_alphanumeric()).any(|part| {
                    part.len() >= 20 && (part.starts_with("akia") || part.starts_with("asia"))
                })
                || w.contains(['=', '@'])
                || (w.len() >= 8
                    && w.contains(|c: char| c.is_ascii_digit())
                    && w.contains(|c: char| c.is_ascii_alphabetic()))
        })
    {
        return "[redacted]".into();
    }
    text.chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .take(limit)
        .collect()
}

async fn synthesize(text: &str) -> Result<()> {
    use crate::linux::tool;
    let mut command = if tool("espeak-ng") {
        let mut cmd = Command::new("espeak-ng");
        cmd.args(["--stdout", "--stdin"]);
        cmd
    } else if tool("piper")
        && let Some(model) = std::env::var_os("WISP_PIPER_MODEL")
    {
        let mut cmd = Command::new("piper");
        cmd.arg("--model").arg(model).args(["--output_file", "-"]);
        cmd
    } else if tool("spd-say") {
        let status = Command::new("spd-say")
            .args(["--wait", "--", text])
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await?;
        ensure!(status.success(), "Synthesis failed");
        return Ok(());
    } else {
        anyhow::bail!("No synthesizer");
    };
    let mut synth = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    synth
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .await?;
    let wav = read_wav(synth.stdout.take().unwrap()).await?;
    ensure!(synth.wait().await?.success(), "Synthesis failed");
    wisp_audio::play_wav(&wav).await
}

const MAX_WAV: usize = 16 * 1024 * 1024;

async fn read_wav(output: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    let mut wav = Vec::new();
    output
        .take(MAX_WAV as u64 + 1)
        .read_to_end(&mut wav)
        .await?;
    ensure!(wav.len() <= MAX_WAV, "Synthesized audio too large");
    // eSpeak cannot seek on stdout and writes placeholder chunk sizes.
    // Only finalize its canonical streaming PCM header. The audio crate
    // validates the complete WAV before opening a device.
    if wav.len() >= 44
        && &wav[..4] == b"RIFF"
        && &wav[8..16] == b"WAVEfmt "
        && &wav[36..40] == b"data"
        && wav[4..8] == 0x7ffff024u32.to_le_bytes()
        && wav[40..44] == 0x7ffff000u32.to_le_bytes()
    {
        let len = wav.len() as u32;
        wav[4..8].copy_from_slice(&(len - 8).to_le_bytes());
        wav[40..44].copy_from_slice(&(len - 44).to_le_bytes());
    }
    Ok(wav)
}

async fn play_pcm(data: &[u8]) -> Result<()> {
    wisp_audio::play_pcm_s16le(24_000, data).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use SpeechMode::*;

    #[tokio::test]
    async fn bounded_synthesis_finalizes_streaming_wav() {
        assert!(read_wav(tokio::io::repeat(0)).await.is_err());
        let header = b"RIFF\x24\xf0\xff\x7fWAVEfmt \x10\0\0\0\x01\0\x01\0\x22\x56\0\0\x44\xac\0\0\x02\0\x10\0data\0\xf0\xff\x7f";
        let wav = read_wav(&header[..]).await.unwrap();
        assert_eq!(wav[4..8], 36u32.to_le_bytes());
        assert_eq!(wav[40..44], 0u32.to_le_bytes());
        assert_eq!(read_wav(&wav[..]).await.unwrap(), wav);
        wisp_audio::play_wav(&wav).await.unwrap();
    }
    #[test]
    fn concise_plain_replies() {
        assert_eq!(plain("Hi\nthere\u{202e}!", 20), "Hi there!");
        assert_eq!(plain(&"é ".repeat(300), 240).chars().count(), 240);
        for value in [
            "passphrase example",
            "ghp_example",
            "a@b.test",
            "code 123456",
            "Abcd5678",
        ] {
            assert_eq!(plain(value, 120), "[redacted]");
        }
        let mut off = Output::new(Off);
        off.speak_reply("No playback");
        assert!(!off.busy());
    }
    #[test]
    fn a_safe_message_is_shown_without_the_text_around_it() {
        use anyhow::Context;

        fn required(value: Option<()>, message: SafeMessage) -> Result<()> {
            value.ok_or(message)?;
            Ok(())
        }

        let safe = SafeMessage::PASSWORD_CHECK_FAILED;
        let expected = format!("Error: {safe}");
        let missing = required(None, safe).unwrap_err();
        for error in [
            anyhow::Error::new(safe),
            missing,
            anyhow::Error::new(safe).context("ordinary context"),
            anyhow::Error::new(safe).context("password=planted-password"),
            anyhow::Error::new(safe).context("token=planted-token"),
            // A safe message replaces the outside error it wraps.
            anyhow::anyhow!("password=planted-password")
                .context(safe)
                .context("sk-planted-key"),
            Err::<(), _>(std::io::Error::other("token=planted-token"))
                .context(safe)
                .unwrap_err(),
            anyhow::anyhow!("Connection refused").context(safe),
        ] {
            assert_eq!(error_reply(&error), expected);
        }
    }

    #[test]
    fn outside_errors_never_inherit_safe_message_trust() {
        use crate::provider::InferenceError;

        for secret in [
            "password=planted-password",
            "token=planted-token",
            "sk-planted-key",
        ] {
            let app = format!("No installed desktop entry for {secret}");
            let path = format!("/home/example/{secret}/config.toml");
            let lookalike = format!("{} {secret}", SafeMessage::PASSWORD_CHECK_FAILED);
            for error in [
                InferenceError::http(
                    reqwest::StatusCode::BAD_REQUEST,
                    format!("Provider rejected request: {secret}"),
                ),
                InferenceError::Transient(format!("Provider failed: {secret}")).into(),
                anyhow::anyhow!(app),
                std::io::Error::other(path).into(),
                anyhow::anyhow!(secret.to_owned()).context("Cannot read the page"),
                anyhow::anyhow!(lookalike),
                anyhow::anyhow!(format!(
                    "{:#}",
                    anyhow::anyhow!(secret.to_owned()).context(SafeMessage::KEYRING_ACCESS)
                )),
            ] {
                assert_eq!(error_reply(&error), HIDDEN_ERROR, "{error:?}");
            }
        }
        // Even an exact copy of trusted wording is not a trusted error.
        let error = anyhow::anyhow!(SafeMessage::PASSWORD_CHECK_FAILED.to_string());
        assert_eq!(error_reply(&error), HIDDEN_ERROR);
    }

    #[test]
    fn error_display_limits_and_non_error_filtering_stay_strict() {
        let ordinary = "Connection refused. ".repeat(30);
        let error = anyhow::anyhow!(ordinary.clone());
        let expected = plain(&format!("Error: {ordinary}"), 200);
        assert_eq!(error_reply(&error), expected);
        assert_eq!(expected.chars().count(), 200);

        let error = anyhow::anyhow!(format!("{ordinary}password=planted-password"));
        assert_eq!(error_reply(&error), HIDDEN_ERROR);

        // Normalization must not bypass the existing second speech filter.
        let error = anyhow::anyhow!("pass\u{202e}word: example");
        assert_eq!(error_reply(&error), HIDDEN_ERROR);
        for message in [
            SafeMessage::PASSWORD_CHECK_FAILED,
            SafeMessage::KEYRING_ACCESS,
            SafeMessage::PROVIDER_TOKEN_LIMIT,
        ] {
            assert_eq!(plain(&message.to_string(), 200), "[redacted]");
        }
    }

    #[test]
    fn ordinary_replies_survive_redaction() {
        for reply in [
            "Opened your calendar for 2026-12-25.",
            "Checked your disk-usage report.",
            "Opened the tokenizer docs.",
            "Opened the secretary job listing.",
            "Opened Firefox and found the Rust book.",
            "Checked keyboard shortcuts and hotspot settings.",
            "Opened task-list and disk-space reports.",
            "Reviewed 2026-01-02 through 2026-12-25.",
            "Found 123 files in 456 folders.",
        ] {
            assert_eq!(plain(reply, 120), reply);
        }
    }

    #[test]
    fn credentials_and_codes_redact_the_entire_reply_before_truncation() {
        for value in [
            "ghp_example",
            "github_pat_example",
            "glpat-example",
            "xoxb-example",
            "(sk-example)",
            "sk-proj-example",
            "sk-ant-example",
            "Bearer abc",
            "eyJhbGciOiJub25lIn0.e30.",
            "AKIAABCDEFGHIJKLMNOP",
            "ASIAABCDEFGHIJKLMNOP",
            "secret=abc",
            "token: abc",
            "password: abc",
            "api_key=abc",
            "accessToken: abc",
            "CLIENT_SECRET: abc",
            "OTP: 1234",
            "PIN: 1234",
            "Verification code 1234",
            "123456",
            "123 456",
            "123-456",
            "4111 1111 1111 1111",
            "4111-1111-1111-1111",
            "1234-56-78",
            "2026-12-25 and 123456",
            "2026-12-25 and sk-example",
        ] {
            assert_eq!(
                plain(&format!("Here is the result: {value}"), 10),
                "[redacted]",
                "{value}"
            );
        }
    }

    #[tokio::test]
    async fn stop_keeps_cooldown_gate() {
        let mut output = Output::new(Always);
        output.schedule(std::future::pending());
        output.stop();
        assert!(output.busy());
        tokio::time::timeout(Duration::from_secs(2), output.worker.take().unwrap())
            .await
            .unwrap()
            .unwrap();
    }
    #[test]
    fn only_fixed_prompts() {
        let verified = Ok("Verified: sensitive content".into());
        assert!(prompt(Off, &Err(anyhow::anyhow!("private"))).is_none());
        assert!(prompt(Contextual, &verified).is_none());
        assert!(prompt(Contextual, &Err(anyhow::anyhow!("private"))).is_some());
        assert_eq!(
            prompt(Always, &verified),
            prompt(Always, &Ok("another reply".into()))
        );
    }
}
