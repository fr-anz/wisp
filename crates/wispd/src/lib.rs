mod chatgpt;
mod engine;
mod fastpath;
mod linux;
mod live;
mod provider;
mod skills;
mod speech;
mod voice;

use anyhow::{Context, Result, ensure};
use engine::Engine;
use std::{
    env, fs,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
    time::timeout,
};
use uuid::Uuid;
use wisp_protocol::{
    BUILD_ID, Command, Reply, Request, RequestOwnership, VERSION, build_id_matches, check_peer,
    read, safe_message, socket_path, write,
};

pub use linux::gnome::{GnomeShellProbe, probe_gnome_shell};

pub fn run_stt_worker(model_dir: &Path, ort_lib: &Path) -> Result<()> {
    voice::Stt::run_worker(model_dir, ort_lib)
}

pub fn stt_worker_args<'a>(args: &[&'a str]) -> Result<Option<(&'a Path, &'a Path)>> {
    match args {
        ["--internal-stt-worker", dir, lib] if !dir.is_empty() && !lib.is_empty() => {
            Ok(Some((Path::new(*dir), Path::new(*lib))))
        }
        ["--internal-stt-worker", ..] => {
            anyhow::bail!("Expected --internal-stt-worker MODEL_DIR ORT_LIBRARY")
        }
        _ => Ok(None),
    }
}

pub use wisp_audio::probe_backend;

pub async fn run_capture_worker() -> Result<()> {
    wisp_capture::run_capture_worker().await
}

pub fn capture_worker_args(args: &[&str]) -> Result<bool> {
    match args {
        ["--internal-capture-worker"] => Ok(true),
        ["--internal-capture-worker", ..] => {
            anyhow::bail!("Expected --internal-capture-worker without arguments")
        }
        _ => Ok(false),
    }
}

pub fn start_capture_worker() -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run_capture_worker())
}

pub async fn run_atspi_worker(doctor: bool) -> Result<()> {
    linux::atspi::run_worker(doctor).await
}

pub fn atspi_worker_args(args: &[&str]) -> Result<Option<bool>> {
    match args {
        ["--internal-atspi-worker"] => Ok(Some(false)),
        ["--internal-atspi-worker", "--doctor"] => Ok(Some(true)),
        ["--internal-atspi-worker", ..] => {
            anyhow::bail!("Expected --internal-atspi-worker [--doctor]")
        }
        _ => Ok(None),
    }
}

pub fn start_atspi_worker(doctor: bool) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run_atspi_worker(doctor))
}

struct Server {
    engine: Engine,
    session: Uuid,
}

async fn serve(mut client: UnixStream, server: Arc<Server>) -> Result<()> {
    check_peer(&client)?;
    let req: Request = read(&mut client).await?;
    let result = if req.version != VERSION {
        Err(anyhow::anyhow!("Unsupported protocol version"))
    } else if !matches!(req.command, Command::Stop)
        && !build_id_matches(req.build_id.as_deref(), BUILD_ID)
    {
        let client = req.build_id.as_deref().unwrap_or("unknown");
        Err(anyhow::anyhow!(
            "Daemon build mismatch (client {client}, daemon {BUILD_ID}). Restart wispd."
        ))
    } else {
        let worker = server.clone();
        let execute = async move {
            timeout(
                req.command.timeout(),
                worker.engine.handle_delayed(req.command, req.delay_secs),
            )
            .await
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "Timed out. Check the desktop before retrying."
                ))
            })
        };
        let mut extra = [0u8; 1];
        match req.ownership {
            RequestOwnership::Connection => tokio::select! {
                biased;
                _ = client.read(&mut extra) => return Ok(()),
                result = execute => result,
            },
            RequestOwnership::Detached => {
                // Poll here first so work registers for Stop without a spawn gap.
                // Transfer the same future (including its deadline) on disconnect.
                let mut work = Box::pin(execute);
                tokio::select! {
                    biased;
                    result = &mut work => result,
                    _ = client.read(&mut extra) => {
                        tokio::spawn(work);
                        return Ok(());
                    }
                }
            }
        }
    };
    write(&mut client, &command_reply(req.id, server.session, result)).await
}

fn command_reply(id: Uuid, session: Uuid, result: Result<String>) -> Reply {
    match result {
        Ok(message) => Reply::new(id, session, true, message),
        Err(error) => {
            let mut reply = Reply::new(id, session, false, format!("{error:#}"));
            reply.display_error = Some(speech::error_reply(&error));
            reply
        }
    }
}

/// Async code is compiled where it is polled. Starting the runtime here compiles
/// the daemon once, in this crate, instead of again in every program that runs it.
pub fn run_daemon() -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(daemon())
}

async fn daemon() -> Result<()> {
    let path = socket_path()?;
    let lock = fs::File::create(path.with_extension("lock"))?;
    lock.try_lock()
        .context("Another wispd instance is running")?;
    if let Ok(meta) = fs::symlink_metadata(&path) {
        ensure!(
            meta.file_type().is_socket(),
            "Refusing to replace a non-socket"
        );
        fs::remove_file(&path)?;
    }
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .context("Missing configuration path")?;
    ensure!(config.is_absolute(), "Expected absolute config directory");
    let server = Arc::new(Server {
        engine: Engine::new(config.join("wisp/config.toml"))?,
        session: Uuid::new_v4(),
    });
    {
        let server = server.clone();
        tokio::spawn(async move {
            server.engine.warm_background().await;
        });
    }
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    eprintln!("wispd listening on {}", path.display());
    loop {
        tokio::select! {
            _=term.recv()=>break,
            _=interrupt.recv()=>break,
            pair=listener.accept()=>{
                let (client,_)=pair?;
                let server=server.clone();
                tokio::spawn(async move{
                    // Malformed or disconnected clients affect only their connection.
                    let _=serve(client,server).await;
                });
            }
        }
    }
    server.engine.handle(wisp_protocol::Command::Stop).await?;
    fs::remove_file(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use wisp_protocol::Command;

    fn setup() -> Result<(tempfile::TempDir, Arc<Server>)> {
        let dir = tempfile::tempdir()?;
        let server = Server {
            engine: Engine::new(dir.path().join("config.toml"))?,
            session: Uuid::new_v4(),
        };
        Ok((dir, Arc::new(server)))
    }

    #[tokio::test]
    async fn command_errors_separate_display_from_cli_diagnostics() -> Result<()> {
        // Isolate process-wide recognizer overrides from concurrent tests.
        let dir = tempfile::tempdir()?;
        if env::var_os("WISP_TEST_ERROR_CHILD").is_none() {
            let status = std::process::Command::new(env::current_exe()?)
                .args([
                    "--exact",
                    "tests::command_errors_separate_display_from_cli_diagnostics",
                ])
                .env("WISP_TEST_ERROR_CHILD", "1")
                .env("WISP_PARAKEET_DIR", dir.path().join("token=planted-token"))
                .env("WISP_ORT_PATH", dir.path().join("runtime"))
                .status()?;
            assert!(status.success());
            return Ok(());
        }
        let path = dir.path().join("config.toml");
        fs::write(&path, "stt='parakeet'")?;
        fs::write(
            dir.path().join("provider.toml"),
            "endpoint='invalid'\nmodel='test'",
        )?;
        let server = Arc::new(Server {
            engine: Engine::new(path)?,
            session: Uuid::new_v4(),
        });
        for (command, display) in [
            (
                Command::Ptt,
                wisp_protocol::privacy::HIDDEN_ERROR.to_owned(),
            ),
            (
                Command::ReloadProvider,
                format!("Error: {}", safe_message::SafeMessage::PROVIDER_URL),
            ),
        ] {
            let ptt = matches!(command, Command::Ptt);
            let (mut client, peer) = UnixStream::pair()?;
            write(&mut client, &Request::new(command, 0)).await?;
            serve(peer, server.clone()).await?;
            let error = read::<Reply>(&mut client).await?.into_result().unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<wisp_protocol::CommandError>()
                    .unwrap()
                    .display,
                display
            );
            if ptt {
                let diagnostic = error.to_string();
                assert!(diagnostic.contains("Parakeet unavailable"));
                assert!(diagnostic.contains("Missing "));
                assert!(diagnostic.contains("token=planted-token"));
                assert!(diagnostic.contains(&std::io::Error::from_raw_os_error(2).to_string()));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn disconnect_cancels_delayed_drive() -> Result<()> {
        let (_dir, server) = setup()?;
        let (mut client, peer) = UnixStream::pair()?;
        let task = tokio::spawn(serve(peer, server.clone()));
        write(
            &mut client,
            &Request::new(
                Command::Drive {
                    goal: "open files".into(),
                },
                5,
            ),
        )
        .await?;
        // Synchronize with the delay so EOF cannot win before dispatch.
        timeout(Duration::from_secs(1), async {
            while !server.engine.is_busy() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let budget = Duration::from_millis(200);
        let start = Instant::now();
        drop(client);
        timeout(budget, task).await???;
        assert!(start.elapsed() < budget);
        server.engine.assert_idle(1);
        Ok(())
    }

    async fn stop_request(version: u8, budget: Duration) -> Result<Reply> {
        let (_dir, server) = setup()?;
        let (mut client, peer) = UnixStream::pair()?;
        let mut req = Request::new(Command::Stop, 0);
        req.version = version;
        req.build_id = Some("different-build".into());
        let task = tokio::spawn(serve(peer, server.clone()));
        let start = Instant::now();
        let reply: Reply = timeout(budget, async {
            write(&mut client, &req).await?;
            read(&mut client).await
        })
        .await??;
        assert!(start.elapsed() < budget);
        timeout(budget, task).await???;
        assert_eq!(reply.version, VERSION);
        assert_eq!(reply.id, req.id);
        assert_eq!(reply.session, server.session);
        Ok(reply)
    }

    #[tokio::test]
    async fn mismatched_stop_round_trip_under_25_ms() -> Result<()> {
        let reply = stop_request(VERSION, Duration::from_millis(25)).await?;
        assert!(reply.ok, "{}", reply.message);
        Ok(())
    }

    #[tokio::test]
    async fn rejects_unsupported_protocol_version() -> Result<()> {
        let reply = stop_request(VERSION + 1, Duration::from_secs(1)).await?;
        assert!(!reply.ok);
        assert!(reply.message.contains("Unsupported protocol version"));
        Ok(())
    }

    #[tokio::test]
    async fn rejects_foreign_build_before_dispatch() -> Result<()> {
        let (_dir, server) = setup()?;
        for command in [
            Command::Status,
            Command::Drive {
                goal: "test".into(),
            },
        ] {
            let mut req = Request::new(command, 0);
            req.build_id = Some("other".into());
            let (mut client, peer) = UnixStream::pair()?;
            write(&mut client, &req).await?;
            serve(peer, server.clone()).await?;
            let reply: Reply = read(&mut client).await?;
            assert!(!reply.ok);
            assert_eq!(reply.build_id.as_deref(), Some(BUILD_ID));
            assert_eq!(
                reply.message,
                format!("Daemon build mismatch (client other, daemon {BUILD_ID}). Restart wispd.")
            );
        }
        server.engine.assert_idle(0);
        Ok(())
    }

    #[tokio::test]
    async fn detached_drive_survives_disconnect_until_stop() -> Result<()> {
        let (_dir, server) = setup()?;
        let (mut client, peer) = UnixStream::pair()?;
        let req = Request::with_ownership(
            Command::Drive {
                goal: "test".into(),
            },
            5,
            RequestOwnership::Detached,
        );
        write(&mut client, &req).await?;
        drop(client);
        timeout(Duration::from_secs(1), serve(peer, server.clone())).await??;
        assert!(server.engine.is_busy());
        server.engine.handle(Command::Stop).await?;
        timeout(Duration::from_millis(200), async {
            while server.engine.is_busy() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn connected_detached_client_gets_reply() -> Result<()> {
        let (_dir, server) = setup()?;
        let (mut client, peer) = UnixStream::pair()?;
        let req = Request::with_ownership(
            Command::Effort { effort: None },
            0,
            RequestOwnership::Detached,
        );
        write(&mut client, &req).await?;
        serve(peer, server).await?;
        let reply: Reply = read(&mut client).await?;
        assert!(reply.ok);
        assert_eq!(reply.id, req.id);
        assert_eq!(reply.message, "effort default");
        Ok(())
    }
}
