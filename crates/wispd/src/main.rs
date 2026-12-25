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
    path::PathBuf,
    sync::Arc,
};
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
    time::timeout,
};
use uuid::Uuid;
use wisp_protocol::{Reply, Request, VERSION, check_peer, read, socket_path, write};

struct Server {
    engine: Engine,
    session: Uuid,
}

async fn serve(mut client: UnixStream, server: Arc<Server>) -> Result<()> {
    check_peer(&client)?;
    let req: Request = read(&mut client).await?;
    let result = if req.version != VERSION {
        Err(anyhow::anyhow!("Unsupported protocol version"))
    } else {
        // A vanished CLI must not leave a delayed action waiting to run.
        let mut extra = [0u8; 1];
        tokio::select! {
            biased;
            _=client.read(&mut extra)=>return Ok(()),
            result=timeout(req.command.timeout(),server.engine.handle_delayed(req.command,req.delay_secs))=>
                result.unwrap_or_else(|_|Err(anyhow::anyhow!("Timed out. Check the desktop before retrying.")))
        }
    };
    let reply = Reply {
        version: VERSION,
        id: req.id,
        session: server.session,
        ok: result.is_ok(),
        message: result.unwrap_or_else(|e| format!("{e:#}")),
    };
    write(&mut client, &reply).await
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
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
