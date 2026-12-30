use anyhow::{Context, Result, bail, ensure};
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout, Command},
    sync::Mutex,
    time::timeout,
};
use wisp_protocol::parakeet as pk;

#[path = "stt_worker.rs"]
mod worker;

impl super::Stt {
    pub(crate) fn run_worker(dir: &Path, ort_lib: &Path) -> Result<()> {
        worker::run_worker(dir, ort_lib)
    }
}

type FileIdentity = (u64, u64, i64, i64, u64);

fn identity(m: &std::fs::Metadata) -> FileIdentity {
    (m.dev(), m.ino(), m.ctime(), m.ctime_nsec(), m.len())
}

fn file_identity(path: &Path) -> Result<FileIdentity> {
    let m = path
        .metadata()
        .with_context(|| format!("Missing {}", path.display()))?;
    ensure!(m.is_file(), "Expected file {}", path.display());
    Ok(identity(&m))
}

fn model_ids(dir: &Path) -> Result<Vec<FileIdentity>> {
    let mut ids = Vec::new();
    for (name, _, _) in pk::FILES {
        ids.push(file_identity(&dir.join(name))?);
    }
    let silero = dir.join(pk::SILERO.0);
    if silero.try_exists()? {
        ids.push(file_identity(&silero)?);
    }
    Ok(ids)
}

#[derive(Default)]
pub(super) struct Cache(Mutex<CacheState>);

#[derive(Default)]
struct CacheState {
    verified_models: Vec<FileIdentity>,
    runtime: Option<(FileIdentity, Arc<Runtime>)>,
}

pub(crate) struct Runtime {
    dir: PathBuf,
    ort_lib: PathBuf,
    worker: Arc<Mutex<Option<ParakeetWorker>>>,
    idle: Duration,
    #[cfg(test)]
    launcher: Option<&'static str>,
}

impl Cache {
    pub async fn get(&self) -> Result<Arc<Runtime>> {
        self.get_with(
            pk::directory()?,
            pk::ort_library()?,
            pk::verify,
            pk::verify_ort,
        )
        .await
    }

    async fn get_with(
        &self,
        dir: PathBuf,
        ort_lib: PathBuf,
        verify: fn(&Path) -> Result<()>,
        verify_ort: fn(&Path) -> Result<()>,
    ) -> Result<Arc<Runtime>> {
        let mut cached = self.0.lock().await;
        let models = model_ids(&dir)?;
        let parent = ort_lib.parent().context("Missing runtime directory")?;
        pk::verify_ort_dir(parent)?;
        ensure!(
            !ort_lib.symlink_metadata()?.is_symlink(),
            "Expected regular ONNX Runtime library"
        );
        let library = file_identity(&ort_lib)?;
        if cached.verified_models != models {
            cached.runtime = None;
            let path = dir.clone();
            tokio::task::spawn_blocking(move || verify(&path)).await??;
            ensure!(
                models == model_ids(&dir)?,
                "Models changed during verification"
            );
            cached.verified_models = models;
        }
        if let Some((id, runtime)) = &cached.runtime
            && *id == library
            && runtime.dir == dir
            && runtime.ort_lib == ort_lib
        {
            return Ok(runtime.clone());
        }
        cached.runtime = None;
        let path = ort_lib.clone();
        tokio::task::spawn_blocking(move || verify_ort(&path)).await??;
        ensure!(
            library == file_identity(&ort_lib)?,
            "Runtime changed during verification"
        );
        let runtime = Arc::new(Runtime {
            dir,
            ort_lib,
            worker: Arc::default(),
            idle: Duration::from_secs(worker::setting("WISP_STT_IDLE_SECS", 300)),
            #[cfg(test)]
            launcher: None,
        });
        cached.runtime = Some((library, runtime.clone()));
        Ok(runtime)
    }
}

struct ParakeetWorker {
    child: Child,
    output: BufReader<ChildStdout>,
    reaper: Option<tokio::task::AbortHandle>,
}

impl Drop for ParakeetWorker {
    fn drop(&mut self) {
        if let Some(task) = self.reaper.take() {
            task.abort();
        }
    }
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

    async fn start(mut command: Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("Cannot start Parakeet worker")?;
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut worker = Self {
            child,
            output,
            reaper: None,
        };
        ensure!(
            worker.read().await?["ready"] == true,
            "Parakeet worker failed to load"
        );
        Ok(worker)
    }

    async fn request(&mut self, samples: &[u8]) -> Result<serde_json::Value> {
        let input = self.child.stdin.as_mut().unwrap();
        input
            .write_all(&(samples.len() as u32).to_le_bytes())
            .await?;
        input.write_all(samples).await?;
        self.read().await
    }
}

impl Runtime {
    async fn start_worker(&self) -> Result<ParakeetWorker> {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("--internal-stt-worker")
            .arg(&self.dir)
            .arg(&self.ort_lib);
        #[cfg(test)]
        if let Some(script) = self.launcher {
            command = Command::new("sh");
            command.args(["-c", script]);
        }
        timeout(Duration::from_secs(30), ParakeetWorker::start(command))
            .await
            .context("Parakeet load timed out")?
    }

    // Reset the timer only while holding the slot. A previous timer may
    // already be queued on the mutex, so check its identity before eviction.
    fn park(&self, mut worker: ParakeetWorker) -> ParakeetWorker {
        if let Some(task) = worker.reaper.take() {
            task.abort();
        }
        let idle = self.idle;
        if !idle.is_zero() {
            let slot = Arc::downgrade(&self.worker);
            worker.reaper = Some(
                tokio::spawn(async move {
                    tokio::time::sleep(idle).await;
                    if let Some(slot) = slot.upgrade() {
                        let mut guard = slot.lock().await;
                        if guard
                            .as_ref()
                            .and_then(|w| w.reaper.as_ref())
                            .is_some_and(|task| task.id() == tokio::task::id())
                        {
                            guard.take();
                        }
                    }
                })
                .abort_handle(),
            );
        }
        worker
    }

    pub async fn warm(&self) -> Result<()> {
        let mut slot = self.worker.lock().await;
        let worker = if let Some(mut worker) = slot.take()
            && worker.child.try_wait()?.is_none()
        {
            worker
        } else {
            self.start_worker().await?
        };
        *slot = Some(self.park(worker));
        Ok(())
    }

    pub async fn transcribe(&self, samples: &[u8]) -> Result<String> {
        worker::validate_length(samples.len())?;
        let mut slot = self.worker.lock().await;
        // Cancellation drops the in-flight child so a delayed response can
        // never be read as the next command.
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
                None => self.start_worker().await?,
            };
            match timeout(Duration::from_secs(15), worker.request(samples))
                .await
                .context("Parakeet transcription timed out")?
            {
                Ok(reply) => {
                    *slot = Some(self.park(worker));
                    break reply;
                }
                Err(_) if reused => continue,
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
    use std::fs;

    #[tokio::test]
    async fn failed_verify_retries_without_rehashing_verified_models() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        for (name, _, _) in pk::FILES {
            fs::write(dir.join(name), b"abc")?;
        }
        let library = dir.join("lib.so");
        fs::write(&library, b"bad")?;
        let verify = |dir: &Path| {
            for (name, _, _) in pk::FILES {
                ensure!(fs::read(dir.join(name))? == b"abc", "model mismatch");
            }
            if dir.join(pk::SILERO.0).exists() {
                bail!("vad mismatch");
            }
            fs::File::create_new(dir.join("hashed"))?;
            Ok(())
        };
        let cache = Cache::default();
        let check = || {
            cache.get_with(dir.into(), library.clone(), verify, |path| {
                ensure!(fs::read(path)? == b"abc", "runtime mismatch");
                Ok(())
            })
        };
        for _ in 0..2 {
            assert_eq!(check().await.err().unwrap().to_string(), "runtime mismatch");
        }
        fs::write(&library, b"abc")?;
        let runtime = check().await?;
        assert!(Arc::ptr_eq(&runtime, &check().await?));
        fs::write(dir.join("replacement"), b"bad")?;
        fs::rename(dir.join("replacement"), &library)?;
        assert_eq!(check().await.err().unwrap().to_string(), "runtime mismatch");
        fs::write(dir.join(pk::SILERO.0), b"bad")?;
        assert_eq!(check().await.err().unwrap().to_string(), "vad mismatch");
        fs::write(dir.join(pk::FILES[0].0), b"broken")?;
        assert_eq!(check().await.err().unwrap().to_string(), "model mismatch");
        Ok(())
    }

    fn fixture(idle: Duration) -> Runtime {
        Runtime {
            dir: PathBuf::new(),
            ort_lib: PathBuf::new(),
            idle,
            worker: Arc::default(),
            launcher: Some(
                r#"
echo '{"ready":true}'
for turn in 1 2 3 4; do
    set -- $(od -An -tu1 -N8)
    [ "$*" = "4 0 0 0 1 2 3 4" ] || exit 1
    case $turn in
        2) echo '{"ok":false,"error":"fixture error"}' ;;
        4) exit 1 ;;
        *) echo '{"ok":true,"text":"[music] turn '$turn'!"}' ;;
    esac
done
"#,
            ),
        }
    }

    #[tokio::test]
    async fn warm_worker_reuse_error_and_exit() -> Result<()> {
        let runtime = fixture(Duration::ZERO);
        runtime.warm().await?;
        let pid = runtime.worker.lock().await.as_ref().unwrap().child.id();
        runtime.warm().await?;
        let call = || runtime.transcribe(&[1, 2, 3, 4]);
        assert_eq!(call().await?, "turn 1");
        assert_eq!(
            runtime.worker.lock().await.as_ref().unwrap().child.id(),
            pid
        );
        assert!(
            call()
                .await
                .unwrap_err()
                .to_string()
                .contains("fixture error")
        );
        assert_eq!(call().await?, "turn 3");
        assert_eq!(call().await?, "turn 1");
        Ok(())
    }

    #[tokio::test]
    async fn idle_unload_reaps_worker() -> Result<()> {
        let runtime = fixture(Duration::from_millis(10));
        runtime.warm().await?;
        timeout(Duration::from_secs(2), async {
            while runtime.worker.lock().await.is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        assert_eq!(runtime.transcribe(&[1, 2, 3, 4]).await?, "turn 1");
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_request_discards_worker() -> Result<()> {
        let mut runtime = fixture(Duration::ZERO);
        runtime.launcher = Some(r#"echo '{"ready":true}'; read -r line"#);
        runtime.warm().await?;
        assert!(
            timeout(Duration::from_millis(20), runtime.transcribe(&[1, 2]))
                .await
                .is_err()
        );
        assert!(runtime.worker.lock().await.is_none());
        Ok(())
    }
}
