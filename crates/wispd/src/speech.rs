//! Fixed cues and optional local synthesis share one cancellable playback gate.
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
    io::AsyncWriteExt,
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
    let Ok(message) = outcome else {
        return Some(include_bytes!("../prompts/error.pcm"));
    };
    let line = message
        .strip_prefix("Heard: ")
        .and_then(|s| s.split_once('\n'))
        .map_or(message.as_str(), |(_, s)| s);
    if line.starts_with("Approval required:") {
        return Some(include_bytes!("../prompts/approve.pcm"));
    }
    if mode != SpeechMode::Always {
        return None;
    }
    if line.starts_with("Verified:") {
        Some(include_bytes!("../prompts/done.pcm"))
    } else if line.starts_with("Dispatched, result unverified:") {
        Some(include_bytes!("../prompts/check.pcm"))
    } else if line.starts_with("Preview:") {
        Some(include_bytes!("../prompts/preview.pcm"))
    } else {
        None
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
        } else if !crate::linux::tool("pw-play") {
            "pw-play missing"
        } else {
            "pw-play installed"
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
        let text = plain(text, 240);
        let cue = if text.starts_with("Approval required:") {
            include_bytes!("../prompts/approve.pcm").as_slice()
        } else if text.starts_with("Error:") {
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

pub fn plain(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = text.to_lowercase();
    if [
        "password",
        "passwd",
        "passcode",
        "secret",
        "token",
        "api key",
        "api_key",
        "apikey",
        "private key",
        "bearer ",
        "otp",
        "pin ",
        "sk-",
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
        || lower.chars().filter(char::is_ascii_digit).count() >= 6
        || lower.split_whitespace().any(|w| {
            w.len() > 32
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
    let audio: Stdio = synth.stdout.take().unwrap().try_into()?;
    let mut player = Command::new("pw-play")
        .arg("-")
        .stdin(audio)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    ensure!(
        player.wait().await?.success() && synth.wait().await?.success(),
        "Playback failed"
    );
    Ok(())
}

async fn play_pcm(data: &[u8]) -> Result<()> {
    let mut child = Command::new("pw-play")
        .args([
            "--raw",
            "--format",
            "s16",
            "--channels",
            "1",
            "--rate",
            "24000",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    child.stdin.take().unwrap().write_all(data).await?;
    ensure!(child.wait().await?.success(), "Playback failed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use SpeechMode::*;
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
        assert!(prompt(Contextual, &Ok("Approval required: private".into())).is_some());
        assert_eq!(
            prompt(Always, &verified),
            prompt(Always, &Ok("Heard: secret\nVerified: other".into()))
        );
        assert_ne!(
            prompt(Always, &verified),
            prompt(Always, &Ok("Dispatched, result unverified: test".into()))
        );
        assert!(prompt(Always, &Ok("untrusted arbitrary reply".into())).is_none());
    }
}
