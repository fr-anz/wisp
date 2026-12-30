//! One settings app per session. A later launch asks the first one to show its window.
use anyhow::{Result, ensure};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::{
        fs::OpenOptionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

pub struct Instance {
    _lock: File,
    socket: PathBuf,
}

impl Instance {
    /// Returns None once a running app has shown its window.
    pub fn acquire(dir: &Path) -> Result<Option<Self>> {
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join("app.lock"))?;
        let socket = dir.join("app.sock");
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match lock.try_lock() {
                Ok(()) => {
                    return Ok(Some(Self {
                        _lock: lock,
                        socket,
                    }));
                }
                Err(fs::TryLockError::WouldBlock) => (),
                Err(fs::TryLockError::Error(e)) => return Err(e.into()),
            }
            // The owner may still be starting, or exit before it answers.
            if ask(&socket).is_ok() {
                return Ok(None);
            }
            ensure!(
                Instant::now() < deadline,
                "Wisp is already open but does not respond"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Passes every later launch to `open`, which answers with one byte.
    pub fn listen(self, open: impl Fn(UnixStream) + Send + 'static) -> Result<Self> {
        match fs::remove_file(&self.socket) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => (),
        }
        let listener = UnixListener::bind(&self.socket)?;
        thread::spawn(move || listener.incoming().flatten().for_each(open));
        Ok(self)
    }
}

fn ask(socket: &Path) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.read_exact(&mut [0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        sync::atomic::{AtomicUsize, Ordering::SeqCst},
    };

    #[test]
    fn later_launches_reach_the_first_and_a_dropped_one_is_retried() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let first = Instance::acquire(dir.path())?.unwrap();
        let first = first.listen(move |mut caller| {
            // Answer only the second request. The first and any after `first` is dropped
            // get no reply, as from an exiting app.
            if seen.fetch_add(1, SeqCst) == 1 {
                caller.write_all(&[1]).unwrap();
            }
        })?;
        assert!(Instance::acquire(dir.path())?.is_none());
        assert_eq!(calls.load(SeqCst), 2);
        drop(first);
        // The old socket file is still there.
        let next = Instance::acquire(dir.path())?.unwrap();
        next.listen(|_| ())?;
        Ok(())
    }
}
