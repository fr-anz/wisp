use anyhow::{Context, Result, bail, ensure};
use std::{
    io::Write,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout, Command},
    sync::Mutex,
    time::timeout,
};
use wisp_protocol::parakeet as pk;

const IMPORT_RETRY: Duration = Duration::from_secs(30);
type FileIdentity = (u64, u64, i64, i64);

fn file_identity(path: &Path) -> Result<FileIdentity> {
    let m = path
        .metadata()
        .with_context(|| format!("Missing {}", path.display()))?;
    ensure!(m.is_file(), "Expected file {}", path.display());
    Ok((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

#[derive(Default)]
pub(super) struct Cache(Mutex<CacheState>);

#[derive(Default)]
struct CacheState {
    verified_models: Vec<FileIdentity>,
    python: Option<(FileIdentity, ImportState)>,
}

enum ImportState {
    Ready(Arc<Runtime>),
    Failed(Instant),
}

pub(crate) struct Runtime {
    dir: PathBuf,
    python: PathBuf,
    worker: Mutex<Option<ParakeetWorker>>,
}

impl Cache {
    pub async fn get(&self) -> Result<Arc<Runtime>> {
        self.get_with(pk::directory()?, pk::python()?, pk::verify, Instant::now)
            .await
    }

    async fn get_with(
        &self,
        dir: PathBuf,
        python: PathBuf,
        verify: impl FnOnce(&Path) -> Result<()> + Send + 'static,
        now: impl Fn() -> Instant,
    ) -> Result<Arc<Runtime>> {
        let mut cached = self.0.lock().await;
        let mut models = Vec::new();
        for (name, _, _) in pk::FILES {
            models.push(file_identity(&dir.join(name))?);
        }
        let silero = dir.join(pk::SILERO.0);
        if silero.try_exists()? {
            models.push(file_identity(&silero)?);
        }
        let interpreter = file_identity(&python)?;
        if cached.verified_models != models {
            let path = dir.clone();
            tokio::task::spawn_blocking(move || verify(&path)).await??;
            cached.verified_models = models;
            cached.python = None;
        }
        if let Some((identity, state)) = &cached.python
            && *identity == interpreter
        {
            match state {
                ImportState::Ready(runtime) => return Ok(runtime.clone()),
                // Installing packages can leave the interpreter unchanged.
                ImportState::Failed(at) if now().duration_since(*at) < IMPORT_RETRY => {
                    bail!("Cannot import onnx_asr and onnxruntime");
                }
                ImportState::Failed(_) => {}
            }
        }
        let status = timeout(
            Duration::from_secs(5),
            Command::new(&python)
                .args(["-c", pk::IMPORTS])
                .kill_on_drop(true)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await??;
        if !status.success() {
            cached.python = Some((interpreter, ImportState::Failed(now())));
            bail!("Cannot import onnx_asr and onnxruntime");
        }
        let runtime = Arc::new(Runtime {
            dir,
            python,
            worker: Mutex::default(),
        });
        cached.python = Some((interpreter, ImportState::Ready(runtime.clone())));
        Ok(runtime)
    }
}

struct ParakeetWorker {
    child: Child,
    output: BufReader<ChildStdout>,
}
impl ParakeetWorker {
    async fn read(&mut self) -> Result<serde_json::Value> {
        let mut line = Vec::new();
        (&mut self.output)
            .take(16384)
            .read_until(b'\n', &mut line)
            .await?;
        ensure!(
            line.last() == Some(&b'\n'),
            "Parakeet worker exited or sent an incomplete reply"
        );
        Ok(serde_json::from_slice(&line)?)
    }
    async fn start(python: &Path, dir: &Path, script: &str) -> Result<Self> {
        let mut child = Command::new(python)
            .arg("-c")
            .arg(script)
            .arg(dir)
            .env("HF_HUB_OFFLINE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("Cannot start Parakeet worker")?;
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut worker = Self { child, output };
        ensure!(
            worker.read().await?["ready"] == true,
            "Parakeet worker failed to load"
        );
        Ok(worker)
    }

    async fn request(&mut self, request: &[u8]) -> Result<serde_json::Value> {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(request)
            .await?;
        self.read().await
    }
}

impl Runtime {
    async fn start_worker(&self, script: &str) -> Result<ParakeetWorker> {
        timeout(
            Duration::from_secs(30),
            ParakeetWorker::start(&self.python, &self.dir, script),
        )
        .await
        .context("Parakeet load timed out")?
    }

    pub async fn warm(&self) -> Result<()> {
        self.warm_with(include_str!("../parakeet.py")).await
    }

    async fn warm_with(&self, script: &str) -> Result<()> {
        let mut slot = self.worker.lock().await;
        if let Some(worker) = slot.as_mut()
            && worker.child.try_wait()?.is_none()
        {
            return Ok(());
        }
        *slot = Some(self.start_worker(script).await?);
        Ok(())
    }

    pub async fn transcribe(&self, samples: &[u8]) -> Result<String> {
        self.recognize(samples, include_str!("../parakeet.py"))
            .await
    }

    async fn recognize(&self, samples: &[u8], script: &str) -> Result<String> {
        let mut builder = tempfile::Builder::new();
        builder.suffix(".wav");
        let mut file = builder
            .tempfile_in("/dev/shm")
            .or_else(|_| builder.tempfile())?;
        file.write_all(&super::wav_header(samples.len() as u32))?;
        file.write_all(samples)?;
        let mut request = serde_json::to_vec(&serde_json::json!({"wav":file.path()}))?;
        request.push(b'\n');
        let mut slot = self.worker.lock().await;
        // Taking ownership makes cancellation and timeout drop the child, so
        // a delayed response can never be read as the next command.
        let mut existing = slot.take();
        let reply = loop {
            let reused = existing.is_some();
            let mut worker = match existing.take() {
                Some(mut worker) => {
                    if worker.child.try_wait()?.is_some() {
                        continue;
                    }
                    worker
                }
                None => self.start_worker(script).await?,
            };
            match timeout(Duration::from_secs(15), worker.request(&request))
                .await
                .context("Parakeet transcription timed out")?
            {
                Ok(reply) => {
                    *slot = Some(worker);
                    break reply;
                }
                Err(_) if reused => continue, // exited after try_wait
                Err(error) => return Err(error),
            }
        };
        if reply["ok"] != true {
            bail!(
                "Parakeet: {}",
                reply["error"].as_str().unwrap_or("invalid reply")
            );
        }
        let text = reply["text"]
            .as_str()
            .context("Missing Parakeet transcript")?;
        ensure!(text.len() <= 1024, "Transcript too long");
        super::transcript(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_import_retries_without_rehashing_verified_models() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for (name, _, _) in pk::FILES {
            fs::write(dir.join(name), b"abc").unwrap();
        }
        let python = dir.join("python");
        fs::write(
            &python,
            r#"#!/bin/sh
echo probe >> "$0.probes"
test -f "$0.repaired"
"#,
        )
        .unwrap();
        fs::set_permissions(&python, fs::Permissions::from_mode(0o700)).unwrap();
        let verify = |path: &Path| {
            for (name, _, _) in pk::FILES {
                pk::verify_file(
                    &path.join(name),
                    3,
                    "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
                )?;
            }
            writeln!(
                fs::File::options()
                    .append(true)
                    .create(true)
                    .open(path.join("verified"))?,
                "verified"
            )?;
            Ok(())
        };
        let cache = Cache::default();
        let check = |at| cache.get_with(dir.into(), python.clone(), verify, move || at);
        let start = Instant::now();
        for seconds in [0, 5, 10, 30] {
            let err = check(start + Duration::from_secs(seconds))
                .await
                .err()
                .unwrap();
            assert_eq!(err.to_string(), "Cannot import onnx_asr and onnxruntime");
        }
        assert_eq!(
            fs::read_to_string(dir.join("python.probes")).unwrap(),
            "probe\nprobe\n"
        );

        fs::write(dir.join("python.repaired"), []).unwrap();
        let runtime = check(start + 2 * IMPORT_RETRY).await.unwrap();
        assert!(Arc::ptr_eq(
            &runtime,
            &check(start + 3 * IMPORT_RETRY).await.unwrap()
        ));
        assert_eq!(
            fs::read_to_string(dir.join("verified")).unwrap(),
            "verified\n"
        );

        fs::write(dir.join(pk::FILES[0].0), b"bad").unwrap();
        assert!(check(start + 4 * IMPORT_RETRY).await.is_err());
    }

    #[tokio::test]
    async fn silero_segments_and_silence() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(pk::SILERO.0), []).unwrap();
        let runtime = Runtime {
            python: "python3".into(),
            dir: tmp.path().into(),
            worker: Mutex::default(),
        };
        let script = concat!(
            r#"
import sys, types
class Model:
    words = [' open ', '', 'tabs']
    def with_vad(self, vad, **kw):
        assert vad == 'silero' and kw == dict(threshold=.55, min_speech_duration_ms=250, min_silence_duration_ms=300)
        return self
    def recognize(self, wav):
        words, self.words = self.words, []
        return (types.SimpleNamespace(text=w) for w in words)
sys.modules['onnx_asr'] = types.SimpleNamespace(load_model=lambda *a, **kw: Model(), load_vad=lambda name, **kw: name)
sys.modules['onnxruntime'] = types.SimpleNamespace(SessionOptions=types.SimpleNamespace)
"#,
            include_str!("../parakeet.py")
        );
        assert_eq!(
            runtime.recognize(&[0; 640], script).await.unwrap(),
            "open tabs"
        );
        assert_eq!(
            runtime
                .recognize(&[0; 640], script)
                .await
                .unwrap_err()
                .to_string(),
            "No speech detected"
        );
    }

    #[tokio::test]
    async fn warm_worker_reuse_error_and_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = Runtime {
            python: "python3".into(),
            dir: tmp.path().into(),
            worker: Mutex::default(),
        };
        // Exercise the embedded worker with fake imports, including its
        // session configuration and JSON error handling.
        let script = concat!(
            r#"
import sys, wave, types
from pathlib import Path
class Model:
    turn = 0
    def recognize(self, wav):
        self.turn += 1
        p = Path(wav)
        assert p.stat().st_mode & 0o777 == 0o600
        with wave.open(wav) as f:
            assert f.getframerate() == 16000 and f.getnframes() == 320
        (Path(sys.argv[1]) / 'last').write_text(wav)
        if self.turn == 2:
            raise ValueError('fixture error')
        if self.turn == 4:
            sys.exit()
        return f'[music] turn {self.turn}!'
def load_model(name, path, *, quantization, providers, sess_options):
    assert name == 'nemo-conformer-tdt' and path == sys.argv[1]
    assert quantization == 'int8' and providers == ['CPUExecutionProvider']
    assert (sess_options.intra_op_num_threads, sess_options.inter_op_num_threads) == (4, 1)
    return Model()
sys.modules['onnx_asr'] = types.SimpleNamespace(load_model=load_model)
sys.modules['onnxruntime'] = types.SimpleNamespace(SessionOptions=types.SimpleNamespace)
"#,
            include_str!("../parakeet.py")
        );
        runtime.warm_with(script).await.unwrap();
        let pid = runtime
            .worker
            .lock()
            .await
            .as_ref()
            .unwrap()
            .child
            .id()
            .unwrap();
        runtime.warm().await.unwrap();
        let call = || runtime.recognize(&[0; super::super::FRAME], script);
        assert_eq!(call().await.unwrap(), "turn 1");
        assert_eq!(
            runtime.worker.lock().await.as_ref().unwrap().child.id(),
            Some(pid)
        );
        let wav = std::fs::read_to_string(tmp.path().join("last")).unwrap();
        assert!(!Path::new(&wav).exists());
        assert!(
            call()
                .await
                .unwrap_err()
                .to_string()
                .contains("fixture error")
        );
        assert_eq!(call().await.unwrap(), "turn 3");
        assert_eq!(call().await.unwrap(), "turn 1");
    }
}
