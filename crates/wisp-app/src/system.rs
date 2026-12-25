use anyhow::{Context, Result, ensure};
use std::{fs, io::Write, path::Path, process::Command};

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

pub fn hud() -> Result<String> {
    let exe = std::env::current_exe()?;
    let installed = Path::new("/usr/share/wisp/overlay.qml");
    let local;
    let path = if installed.is_file() {
        installed
    } else {
        let target = exe
            .ancestors()
            .nth(2)
            .filter(|p| p.ends_with("target"))
            .context("Install the Wisp HUD")?;
        local = target
            .parent()
            .context("Missing project root")?
            .join("ui/overlay.qml");
        &local
    };
    ensure!(path.exists(), "Wisp overlay.qml is missing");
    let qs = || {
        let mut command = helper("qs");
        command.arg("-p").arg(path);
        command
    };
    qs().arg("kill")
        .output()
        .context("Install Quickshell to use the HUD")?;
    let result = qs().args(["-d", "-n"]).output()?;
    ensure!(
        result.status.success(),
        "Could not launch the HUD. {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok("HUD launched".into())
}

#[cfg(test)]
mod tests {
    use super::*;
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
