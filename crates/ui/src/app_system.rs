use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::Write,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{fs::MetadataExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

// Bound short-lived helpers. The protocol handles IPC deadlines separately.
pub fn helper(program: &str) -> Command {
    let mut command = Command::new("timeout");
    command.args(["--foreground", "--kill-after=2s", "30s", program]);
    command
}

const AUTOSTART: &str = "[Desktop Entry]\nType=Application\nName=Wisp\nExec=systemctl --user start wispd.service\nTerminal=false\n";

pub fn autostart_dir() -> Result<PathBuf> {
    Ok(crate::app_backend::config_home()?.join("autostart"))
}

pub fn enabled(path: &Path) -> Result<bool> {
    match wisp_protocol::read_settings(path) {
        Ok(contents) => {
            ensure!(
                contents == AUTOSTART,
                "A custom Wisp login entry already exists. Manage it in your startup settings."
            );
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub fn autostart(path: &Path, enable: bool) -> Result<()> {
    if enabled(path)? == enable {
        return Ok(());
    }
    if enable {
        let dir = path.parent().context("Missing autostart directory")?;
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(AUTOSTART.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn daemon_command(exe: &Path) -> Option<(PathBuf, &'static [&'static str])> {
    let unified = exe.with_file_name("wisp");
    if unified.is_file() {
        return Some((unified, &["daemon"]));
    }
    let legacy = exe.with_file_name("wispd");
    legacy.is_file().then_some((legacy, &[]))
}

pub fn daemon(restart: bool) -> Result<String> {
    let action = if restart { "restart" } else { "start" };
    let result = helper("systemctl")
        .args(["--user", action, "wispd.service"])
        .output()?;
    if !result.status.success() {
        ensure!(
            !restart && String::from_utf8_lossy(&result.stderr).contains("not found"),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        // A source checkout may not have an installed unit. Keep the same
        // service name so subsequent restarts work through systemctl.
        let (sibling, args) = daemon_command(&std::env::current_exe()?)
            .context("Missing sibling wisp or wispd executable")?;
        let transient = helper("systemd-run")
            .args(["--user", "--collect", "--unit=wispd.service"])
            .arg(sibling)
            .args(args)
            .output()?;
        ensure!(
            transient.status.success(),
            "{}",
            String::from_utf8_lossy(&transient.stderr)
        );
    }
    Ok("Daemon start requested".into())
}

/// Opening the app brings Wisp up: the daemon if nothing answers, and the mascot, which hides without it.
pub fn open() -> Result<()> {
    let daemon = match crate::app_backend::status() {
        Ok(_) => Ok(()),
        Err(e) if e.downcast_ref::<wisp_protocol::BuildMismatch>().is_some() => Ok(()),
        Err(_) => daemon(false).map(drop),
    };
    hud(false)?;
    daemon
}

/// Whether Wisp is in the middle of something the user may want to stop.
pub fn working() -> bool {
    crate::app_backend::status().is_ok_and(|snap| snap.mode.is_active())
}

/// Run on a worker after the settings window closes. A reopened window
/// takes ownership of the HUD, even during the final grace period.
/// The wait applies even when the mascot stays, because work the app started ends with its process.
pub fn finish(keep_mascot: bool, reopened: impl FnMut() -> bool) -> Result<()> {
    wait_for_idle(
        keep_mascot,
        reopened,
        working,
        std::thread::sleep,
        close_hud,
    )
}

fn wait_for_idle(
    keep_mascot: bool,
    mut reopened: impl FnMut() -> bool,
    mut active: impl FnMut() -> bool,
    mut sleep: impl FnMut(Duration),
    close: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // Local Live can be briefly idle between turns.
    let mut idle = 0;
    while idle < 2 {
        if reopened() {
            return Ok(());
        }
        idle = if active() { 0 } else { idle + 1 };
        sleep(Duration::from_millis(400));
    }
    if reopened() || keep_mascot {
        Ok(())
    } else {
        close()
    }
}

pub fn runtime_dir() -> Result<PathBuf> {
    Ok(wisp_protocol::socket_path()?.parent().unwrap().to_owned())
}

fn running(dir: &Path) -> Result<bool> {
    let file = match fs::File::open(dir.join("hud.lock")) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

// Verify the lock belongs to this process, including during PID publication or reuse.
fn owns_lock(dir: &Path, pid: i32) -> Result<bool> {
    let lock = fs::metadata(dir.join("hud.lock"))?;
    for entry in fs::read_dir(format!("/proc/{pid}/fd"))?.flatten() {
        if let Ok(meta) = fs::metadata(entry.path())
            && (meta.dev(), meta.ino()) == (lock.dev(), lock.ino())
            && let Ok(info) = fs::read_to_string(
                PathBuf::from(format!("/proc/{pid}/fdinfo")).join(entry.file_name()),
            )
            && info.lines().any(|line| {
                line.starts_with("lock:") && line.contains("FLOCK") && line.contains("WRITE")
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn signal_owner(dir: &Path) -> Result<()> {
    // Pin the process before inspecting /proc. A numeric kill after the check
    // could signal a different process if the HUD exited in between.
    // Use raw syscalls instead of glibc wrappers (added in GLIBC 2.36) so
    // portable builds link cleanly against Ubuntu 22.04's GLIBC 2.35.
    let pid: i32 = wisp_protocol::read_settings(&dir.join("hud.pid"))?
        .trim()
        .parse()?;
    ensure!(pid > 1, "Invalid HUD PID");
    // SAFETY: SYS_pidfd_open returns a fresh owned descriptor or -1 on error.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0 as libc::c_uint) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw as std::os::fd::RawFd) };
    ensure!(owns_lock(dir, pid)?, "HUD PID does not own hud.lock");
    // SAFETY: fd is live and null info requests kernel-generated SIGTERM info.
    if unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGTERM,
            std::ptr::null::<libc::c_void>(),
            0 as libc::c_uint,
        )
    } < 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn terminate(dir: &Path) -> Result<()> {
    // The owner publishes the PID just after acquiring the lock and removes
    // it just before unlocking. Allow either transition to finish.
    let publication = Instant::now() + Duration::from_millis(150);
    while running(dir)? {
        match signal_owner(dir) {
            Ok(()) => break,
            Err(_) if Instant::now() < publication => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(e),
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while running(dir)? {
        ensure!(Instant::now() < deadline, "HUD did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

pub fn close_hud() -> Result<()> {
    terminate(&runtime_dir()?)
}

fn launch(dir: &Path, program: &Path, reload: bool) -> Result<String> {
    if reload {
        terminate(dir)?;
    } else if running(dir)? {
        return Ok("HUD already running".into());
    }
    let mut child = Command::new(program)
        .arg("hud")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Could not launch wisp hud")?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok("HUD launched".into())
}

pub fn hud(reload: bool) -> Result<String> {
    let sibling = std::env::current_exe()?.with_file_name("wisp");
    let program = if sibling.is_file() {
        &sibling
    } else {
        Path::new("wisp")
    };
    launch(&runtime_dir()?, program, reload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_resets_the_idle_count() -> Result<()> {
        for keep in [false, true] {
            let mut samples = [false, true, true, false, false].into_iter();
            let mut waits = vec![];
            let mut closed = false;
            wait_for_idle(
                keep,
                || false,
                || samples.next().unwrap(),
                |delay| waits.push(delay),
                || {
                    closed = true;
                    Ok(())
                },
            )?;
            assert_eq!(closed, !keep);
            assert_eq!(waits, [Duration::from_millis(400); 5]);
        }
        Ok(())
    }

    #[test]
    fn reopening_cancels_close_even_during_final_wait() -> Result<()> {
        use std::cell::Cell;
        for reopen_after in 0..=2 {
            let waits = Cell::new(0);
            wait_for_idle(
                false,
                || waits.get() == reopen_after,
                || false,
                |_| waits.set(waits.get() + 1),
                || panic!("window reopened"),
            )?;
            assert_eq!(waits.get(), reopen_after);
        }
        Ok(())
    }

    #[test]
    fn the_mascot_stays_while_wisp_works() {
        use wisp_protocol::DaemonMode::*;
        for (mode, stays) in [
            (Busy, true),
            (Listening, true),
            (Idle, false),
            (CaptureFailed, false),
        ] {
            assert_eq!(mode.is_active(), stays, "{mode}");
        }
    }

    #[test]
    fn transient_service_prefers_unified_daemon() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = dir.path().join("wisp-app");
        assert!(daemon_command(&app).is_none());
        let legacy = dir.path().join("wispd");
        fs::write(&legacy, "")?;
        assert_eq!(daemon_command(&app), Some((legacy, &[][..])));
        let unified = dir.path().join("wisp");
        fs::write(&unified, "")?;
        assert_eq!(daemon_command(&app), Some((unified, &["daemon"][..])));
        Ok(())
    }

    #[test]
    fn opening_keeps_a_running_hud_and_reports_failures() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let missing = dir.join("missing");
        let lock = fs::File::create(dir.join("hud.lock"))?;
        lock.lock()?;
        assert_eq!(launch(dir, &missing, false)?, "HUD already running");
        assert!(owns_lock(dir, std::process::id() as i32)?);
        fs::write(dir.join("hud.pid"), "0")?;
        assert!(launch(dir, &missing, true).is_err());
        drop(lock);
        terminate(dir)?;
        assert!(launch(dir, &missing, false).is_err());
        Ok(())
    }

    #[test]
    fn close_targets_the_live_lock_owner() -> Result<()> {
        use std::os::unix::process::ExitStatusExt;
        const CHILD: &str = "WISP_TEST_HUD_OWNER_DIR";
        if let Some(dir) = std::env::var_os(CHILD) {
            let dir = PathBuf::from(dir);
            let lock = fs::File::create(dir.join("hud.lock"))?;
            lock.lock()?;
            fs::write(dir.join("hud.pid"), std::process::id().to_string())?;
            // Parent closes the pipe on test failure.
            std::io::stdin().read_line(&mut String::new())?;
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let mut owner = Command::new(std::env::current_exe()?)
            .arg("close_targets_the_live_lock_owner")
            .env(CHILD, tmp.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while !tmp.path().join("hud.pid").exists() {
            ensure!(Instant::now() < deadline, "Owner did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        terminate(tmp.path())?;
        assert_eq!(owner.wait()?.signal(), Some(15));
        assert!(!running(tmp.path())?);
        Ok(())
    }

    #[test]
    fn login_entry_is_idempotent_and_preserves_custom_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("autostart/wisp.desktop");
        for flag in [true, true, false, false] {
            autostart(&path, flag).unwrap();
            assert_eq!(enabled(&path).unwrap(), flag);
            if flag {
                use std::os::unix::fs::MetadataExt;
                assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
            }
        }
        let target = dir.path().join("other.desktop");
        fs::write(&target, AUTOSTART).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(autostart(&path, false).is_err());
        assert!(path.is_symlink());
        fs::remove_file(&path).unwrap();
        fs::write(&path, "custom").unwrap();
        for flag in [true, false] {
            assert!(autostart(&path, flag).is_err());
        }
        assert_eq!(fs::read_to_string(path).unwrap(), "custom");
    }
}
