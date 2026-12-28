use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output},
};

// Bound short-lived helpers. The CLI handles its own IPC deadlines and live sessions.
pub fn helper(program: &str) -> Command {
    let mut command = Command::new("timeout");
    command.args(["--foreground", "--kill-after=2s", "30s", program]);
    command
}

const AUTOSTART: &str = "[Desktop Entry]\nType=Application\nName=Wisp\nExec=systemctl --user start wispd.service\nTerminal=false\n";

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

pub fn daemon(restart: bool) -> Result<String> {
    let action = if restart { "restart" } else { "start" };
    let result = helper("systemctl")
        .args(["--user", action, "wispd.service"])
        .output()?;
    if !result.status.success() {
        let sibling = std::env::current_exe()?.with_file_name("wispd");
        ensure!(
            !restart
                && sibling.exists()
                && String::from_utf8_lossy(&result.stderr).contains("not found"),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        // A source checkout may not have an installed unit. Keep the same
        // service name so subsequent restarts work through systemctl.
        let transient = helper("systemd-run")
            .args(["--user", "--collect", "--unit=wispd.service"])
            .arg(sibling)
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
    let daemon = match crate::backend::cli(&["status"]) {
        Ok(_) => Ok(String::new()),
        Err(_) => daemon(false),
    };
    hud(false)?;
    daemon.map(drop)
}

/// Starts the HUD. A running one is kept unless `reload` is set.
fn launch(qs: impl Fn(&[&str]) -> std::io::Result<Output>, reload: bool) -> Result<String> {
    if reload {
        qs(&["kill"])?;
    }
    let result = qs(&["-d", "-n"])?;
    // timeout(1) reports a missing program as 127.
    ensure!(
        result.status.code() != Some(127),
        "Install Quickshell to see the mascot"
    );
    ensure!(
        result.status.success(),
        "Could not launch the HUD. {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok("HUD launched".into())
}

/// Whether Wisp is in the middle of something the user may want to stop.
pub fn working() -> bool {
    crate::backend::cli(&["status"]).is_ok_and(|status| active(&status))
}

fn active(status: &str) -> bool {
    let line = status.lines().next().unwrap_or_default();
    ["Wisp busy", "Wisp listening"]
        .iter()
        .any(|state| line.starts_with(state))
}

pub fn close_hud() -> Result<()> {
    overlay()?(&["kill"])?;
    Ok(())
}

pub fn hud(reload: bool) -> Result<String> {
    launch(overlay()?, reload)
}

/// Runs Quickshell on the installed overlay, or on the one in a source checkout.
fn overlay() -> Result<impl Fn(&[&str]) -> std::io::Result<Output>> {
    let exe = std::env::current_exe()?;
    let installed = Path::new("/usr/share/wisp/overlay.qml");
    let path = if installed.is_file() {
        installed.to_path_buf()
    } else {
        let target = exe
            .ancestors()
            .nth(2)
            .filter(|p| p.ends_with("target"))
            .context("Install the Wisp HUD")?;
        target
            .parent()
            .context("Missing project root")?
            .join("ui/overlay.qml")
    };
    ensure!(path.exists(), "Wisp overlay.qml is missing");
    // The HUD runs `wisp`, which a launcher's PATH may lack in a source checkout.
    let mut dirs: Vec<_> = exe.parent().map(Path::to_path_buf).into_iter().collect();
    dirs.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let search = std::env::join_paths(dirs)?;
    Ok(move |args: &[&str]| {
        helper("qs")
            .arg("-p")
            .arg(&path)
            .args(args)
            .env("PATH", &search)
            .output()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mascot_stays_while_wisp_works() {
        for (status, stays) in [
            ("Wisp idle\nChatGPT busy", false),
            ("Wisp busy\nProvider busy", true),
            ("Wisp listening\n", true),
            ("Wisp capture failed · release for details", false),
            ("", false),
        ] {
            assert_eq!(active(status), stays, "{status}");
        }
    }

    #[test]
    fn opening_keeps_a_running_hud_and_reports_failures() {
        use std::{cell::RefCell, os::unix::process::ExitStatusExt, process::ExitStatus};
        let calls = RefCell::new(Vec::new());
        let run = |code: i32, reload: bool| {
            calls.borrow_mut().clear();
            launch(
                |args| {
                    calls.borrow_mut().push(args.join(" "));
                    Ok(Output {
                        status: ExitStatus::from_raw(code << 8),
                        stdout: vec![],
                        stderr: b"broken".to_vec(),
                    })
                },
                reload,
            )
        };
        run(0, false).unwrap();
        assert_eq!(*calls.borrow(), ["-d -n"]);
        run(0, true).unwrap();
        assert_eq!(*calls.borrow(), ["kill", "-d -n"]);
        let error = |code| run(code, false).unwrap_err().to_string();
        assert!(error(127).contains("Install Quickshell"));
        assert!(error(1).contains("broken"));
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
