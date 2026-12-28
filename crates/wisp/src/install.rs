//! Per-user desktop integration. Only compiled-in destinations are ever touched.
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{ErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::NamedTempFile;

const MANIFEST: &str = "wisp/install-manifest.json";
const DESKTOP: &str = "applications/wisp.desktop";
const UNIT: &str = "systemd/user/wispd.service";
const ICONS: &[(&str, &str)] = &[
    (
        "icons/hicolor/scalable/apps/wisp.svg",
        include_str!("../../../assets/wisp.svg"),
    ),
    (
        "icons/hicolor/symbolic/apps/wisp-symbolic.svg",
        include_str!("../../../assets/wisp-symbolic.svg"),
    ),
];
const KWIN: &[(&str, &str)] = &[
    (
        "kwin/scripts/dev.wisp.kwin/metadata.json",
        include_str!("../../../kwin/wisp-kwin/metadata.json"),
    ),
    (
        "kwin/scripts/dev.wisp.kwin/contents/code/main.js",
        include_str!("../../../kwin/wisp-kwin/contents/code/main.js"),
    ),
];
const GNOME: &[(&str, &str)] = &[
    (
        "gnome-shell/extensions/wisp@fr-anz.github.io/metadata.json",
        include_str!("../../../gnome/wisp@fr-anz.github.io/metadata.json"),
    ),
    (
        "gnome-shell/extensions/wisp@fr-anz.github.io/extension.js",
        include_str!("../../../gnome/wisp@fr-anz.github.io/extension.js"),
    ),
];

struct InstallDirs {
    data_home: PathBuf,
    config_home: PathBuf,
    exe_path: PathBuf,
    desktop: String,
}

impl InstallDirs {
    fn current() -> Result<Self> {
        fn xdg(key: &str, default: &str) -> Result<PathBuf> {
            env::var_os(key)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| {
                    env::var_os("HOME")
                        .map(PathBuf::from)
                        .filter(|p| p.is_absolute())
                        .map(|p| p.join(default))
                })
                .with_context(|| format!("Set HOME or {key} to an absolute path"))
        }
        Ok(Self {
            data_home: xdg("XDG_DATA_HOME", ".local/share")?,
            config_home: xdg("XDG_CONFIG_HOME", ".config")?,
            exe_path: env::current_exe()?,
            desktop: env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        })
    }

    fn path(&self, name: &str) -> Result<PathBuf> {
        let base = if name == UNIT {
            &self.config_home
        } else {
            &self.data_home
        };
        // Trust the configured XDG roots, but never traverse links below them.
        let mut path = base.clone();
        for part in Path::new(name) {
            path.push(part);
            reject_link(&path)?;
        }
        Ok(path)
    }

    fn files(&self) -> Result<BTreeMap<String, String>> {
        let exe = self.exe_path.to_str().context("Wisp path must be UTF-8")?;
        ensure!(
            self.exe_path.is_absolute() && !exe.chars().any(char::is_control),
            "Invalid executable path"
        );
        // Desktop Exec quoting is parsed after key-file backslash escaping.
        let quoted = exe
            .replace('%', "%%")
            .replace('\\', r"\\")
            .replace('"', r#"\""#);
        let desktop = quoted
            .replace('$', r"\$")
            .replace('`', r"\`")
            .replace('\\', r"\\");
        let service = quoted.replace('$', "$$");
        let mut files = BTreeMap::from([
            (
                DESKTOP.into(),
                include_str!("../../../assets/wisp.desktop")
                    .replace("Exec=wisp app", &format!("Exec=\"{desktop}\" app")),
            ),
            (
                UNIT.into(),
                include_str!("../../../packaging/arch/wispd.service").replace(
                    "ExecStart=/usr/bin/wisp daemon",
                    &format!("ExecStart=\"{service}\" daemon"),
                ),
            ),
        ]);
        let kde = self
            .desktop
            .split(':')
            .any(|s| s.eq_ignore_ascii_case("KDE") || s.eq_ignore_ascii_case("Plasma"));
        for &(name, content) in ICONS
            .iter()
            .chain(KWIN.iter().filter(|_| kde))
            .chain(GNOME.iter().filter(|_| self.desktop.contains("GNOME")))
        {
            files.insert(name.into(), content.into());
        }
        Ok(files)
    }
}

fn reject_link(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => ensure!(!meta.is_symlink(), "Refusing symlink {}", path.display()),
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(e).with_context(|| path.display().to_string()),
    }
    Ok(())
}

fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    let mut file = match fs::File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| path.display().to_string()),
    };
    ensure!(
        file.metadata()?.is_file(),
        "Expected a file at {}",
        path.display()
    );
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    Ok(Some(data))
}

fn stage(path: &Path, data: &[u8]) -> Result<NamedTempFile> {
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

fn commit(tmp: NamedTempFile, path: &Path) -> Result<()> {
    reject_link(path)?;
    tmp.persist(path)
        .with_context(|| format!("Cannot install {}", path.display()))?;
    Ok(())
}

// Exact snapshots serve as ownership markers. During an upgrade both old and
// new contents are valid so an interrupted install can be retried or removed.
type Files = BTreeMap<String, Vec<String>>;

fn load(path: &Path) -> Result<Option<Files>> {
    let Some(data) = read(path)? else {
        return Ok(None);
    };
    let mut manifest: serde_json::Value = serde_json::from_slice(&data)?;
    ensure!(
        manifest["format"] == "wisp-install-v1",
        "Unknown Wisp manifest"
    );
    let files: Files = serde_json::from_value(manifest["files"].take())?;
    for (name, versions) in &files {
        ensure!(
            !versions.is_empty()
                && (matches!(name.as_str(), DESKTOP | UNIT)
                    || ICONS
                        .iter()
                        .chain(KWIN)
                        .chain(GNOME)
                        .any(|(known, _)| name == known)),
            "Invalid Wisp manifest entry {name}"
        );
    }
    Ok(Some(files))
}

fn save(path: &Path, files: &Files) -> Result<()> {
    let data =
        serde_json::to_vec_pretty(&serde_json::json!({"format":"wisp-install-v1","files":files}))?;
    commit(stage(path, &data)?, path)
}

fn owned(files: &Files, name: &str, data: &[u8]) -> bool {
    files
        .get(name)
        .is_some_and(|versions| versions.iter().any(|v| v.as_bytes() == data))
}

fn install_files(dirs: &InstallDirs) -> Result<()> {
    let manifest = dirs.path(MANIFEST)?;
    let mut files = load(&manifest)?.unwrap_or_default();
    let mut staged = Vec::new();
    let mut pending = files.clone();
    for (name, content) in dirs.files()? {
        let path = dirs.path(&name)?;
        let old = read(&path)?;
        if let Some(data) = &old {
            ensure!(
                owned(&files, &name, data),
                "Refusing to overwrite unmanaged or modified file {}",
                path.display()
            );
        }
        if old.as_deref() != Some(content.as_bytes()) {
            staged.push((
                path.clone(),
                stage(&path, content.as_bytes()).with_context(|| path.display().to_string())?,
            ));
            // Keep only the bytes actually on disk and their replacement.
            let versions = pending.entry(name.clone()).or_default();
            versions.retain(|v| Some(v.as_bytes()) == old.as_deref());
            versions.push(content.clone());
        }
        files.insert(name, vec![content]);
    }
    if !staged.is_empty() {
        save(&manifest, &pending)?;
        for (path, tmp) in staged {
            commit(tmp, &path)?;
        }
    }
    if files != pending {
        save(&manifest, &files)?;
    }
    Ok(())
}

fn uninstall_files(dirs: &InstallDirs) -> Result<Option<Files>> {
    let manifest = dirs.path(MANIFEST)?;
    let Some(files) = load(&manifest)? else {
        return Ok(None);
    };
    let mut remove = Vec::new();
    for name in files.keys() {
        let path = dirs.path(name)?;
        if let Some(data) = read(&path)? {
            if owned(&files, name, &data) {
                remove.push(path);
            } else {
                eprintln!("Keeping modified file {}", path.display());
            }
        }
    }
    for path in remove {
        fs::remove_file(&path).with_context(|| path.display().to_string())?;
    }
    fs::remove_file(manifest)?;
    for dir in [
        "kwin/scripts/dev.wisp.kwin/contents/code",
        "kwin/scripts/dev.wisp.kwin/contents",
        "kwin/scripts/dev.wisp.kwin",
        "gnome-shell/extensions/wisp@fr-anz.github.io",
        "wisp",
    ] {
        if dir == "wisp" || files.keys().any(|name| Path::new(name).starts_with(dir)) {
            match fs::remove_dir(dirs.data_home.join(dir)) {
                Ok(()) => (),
                Err(e)
                    if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty) => {}
                Err(e) => eprintln!("Cannot remove {dir}: {e}"),
            }
        }
    }
    Ok(Some(files))
}

fn reload() {
    match Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status()
    {
        Ok(status) if status.success() => (),
        Ok(status) => eprintln!("systemctl --user daemon-reload failed ({status})"),
        Err(e) => eprintln!("Cannot run systemctl --user daemon-reload: {e}"),
    }
}

pub fn install() -> Result<()> {
    let dirs = InstallDirs::current()?;
    fs::create_dir_all(&dirs.data_home)?;
    let lock = fs::File::open(&dirs.data_home)?;
    lock.lock()?;
    install_files(&dirs)?;
    reload();
    if crate::gnome::is_gnome() {
        // Files already match, so the existing helper only configures GNOME.
        crate::print_line(&crate::gnome::install()?)?;
    }
    crate::print_line("Installed Wisp desktop integration for this user.")
}

pub fn uninstall() -> Result<()> {
    let dirs = InstallDirs::current()?;
    if !dirs.data_home.try_exists()? {
        return Ok(());
    }
    let lock = fs::File::open(&dirs.data_home)?;
    lock.lock()?;
    if let Some(files) = uninstall_files(&dirs)? {
        reload();
        // The legacy helper recursively deletes the extension directory. Never
        // invoke it if a customized extension or unrelated file survived.
        if files.contains_key(GNOME[0].0) {
            if dirs.path(GNOME[0].0)?.parent().unwrap().try_exists()? {
                eprintln!("Kept customized GNOME extension directory and settings.");
            } else {
                crate::print_line(&crate::gnome::uninstall()?)?;
            }
        }
        crate::print_line("Removed Wisp desktop integration for this user.")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    fn fixture(desktop: &str) -> (tempfile::TempDir, InstallDirs) {
        let root = tempfile::tempdir().unwrap();
        let dirs = InstallDirs {
            data_home: root.path().join("data"),
            config_home: root.path().join("config"),
            exe_path: root.path().join("My Bin/wisp"),
            desktop: desktop.into(),
        };
        (root, dirs)
    }

    #[test]
    fn round_trip_and_reinstall_do_not_rewrite_unchanged_files() -> Result<()> {
        let (_root, dirs) = fixture("niri");
        install_files(&dirs)?;
        let desktop = fs::read_to_string(dirs.path(DESKTOP)?)?;
        let unit = fs::read_to_string(dirs.path(UNIT)?)?;
        assert!(
            desktop
                .lines()
                .any(|l| l == format!("Exec=\"{}\" app", dirs.exe_path.display()))
        );
        assert!(
            unit.lines()
                .any(|l| l == format!("ExecStart=\"{}\" daemon", dirs.exe_path.display()))
        );
        for &(name, content) in ICONS {
            assert_eq!(fs::read_to_string(dirs.path(name)?)?, content);
        }
        assert!(!dirs.path(KWIN[0].0)?.exists());
        assert!(!dirs.path(GNOME[0].0)?.exists());
        let files = load(&dirs.path(MANIFEST)?)?.unwrap();
        assert_eq!(files.len(), 4);
        let paths = files
            .keys()
            .map(String::as_str)
            .chain([MANIFEST])
            .map(|name| dirs.path(name))
            .collect::<Result<Vec<_>>>()?;
        let inodes = || {
            paths
                .iter()
                .map(|p| fs::metadata(p).unwrap().ino())
                .collect::<Vec<_>>()
        };
        let before = inodes();
        install_files(&dirs)?;
        assert_eq!(inodes(), before);
        uninstall_files(&dirs)?;
        assert!(paths.iter().all(|p| !p.exists()));
        assert!(!dirs.data_home.join("wisp").exists());
        assert!(uninstall_files(&dirs)?.is_none());
        Ok(())
    }

    #[test]
    fn bridges_survive_desktop_changes_until_uninstalled() -> Result<()> {
        let (_root, mut dirs) = fixture("KDE:Plasma");
        install_files(&dirs)?;
        assert!(!dirs.path(GNOME[0].0)?.exists());
        dirs.desktop = "ubuntu:GNOME".into();
        dirs.exe_path = dirs.data_home.join("new/wisp");
        install_files(&dirs)?;
        for &(name, content) in KWIN.iter().chain(GNOME) {
            assert_eq!(fs::read_to_string(dirs.path(name)?)?, content);
        }
        assert!(fs::read_to_string(dirs.path(UNIT)?)?.contains("new/wisp"));
        dirs.desktop.clear();
        uninstall_files(&dirs)?;
        assert!(!dirs.data_home.join("kwin/scripts/dev.wisp.kwin").exists());
        assert!(!dirs.path(GNOME[0].0)?.parent().unwrap().exists());
        Ok(())
    }

    #[test]
    fn rejects_symlinks_before_publishing_or_removing_files() -> Result<()> {
        let (root, dirs) = fixture("KDE");
        let target = root.path().join("private");
        fs::write(&target, "private")?;
        for name in ["kwin/scripts", MANIFEST, ICONS[0].0, UNIT] {
            let link = dirs.path(name)?;
            fs::create_dir_all(link.parent().unwrap())?;
            symlink(&target, &link)?;
            assert!(
                install_files(&dirs)
                    .unwrap_err()
                    .to_string()
                    .contains("symlink")
            );
            assert!(!dirs.path(DESKTOP)?.exists());
            fs::remove_file(link)?;
        }
        install_files(&dirs)?;
        let unit = dirs.path(UNIT)?;
        fs::remove_file(&unit)?;
        symlink(&target, &unit)?;
        assert!(uninstall_files(&dirs).is_err());
        assert!(dirs.path(DESKTOP)?.exists());
        assert!(unit.is_symlink());
        assert_eq!(fs::read_to_string(target)?, "private");
        Ok(())
    }

    #[test]
    fn preserves_unmanaged_and_customized_files() -> Result<()> {
        let (_root, dirs) = fixture("KDE");
        let unit = dirs.path(UNIT)?;
        fs::create_dir_all(unit.parent().unwrap())?;
        fs::write(&unit, "local service")?;
        assert!(install_files(&dirs).is_err());
        assert!(uninstall_files(&dirs)?.is_none());
        assert_eq!(fs::read_to_string(&unit)?, "local service");
        fs::remove_file(&unit)?;
        install_files(&dirs)?;
        let custom = dirs
            .data_home
            .join("kwin/scripts/dev.wisp.kwin/contents/code/custom.js");
        fs::write(&custom, "mine")?;
        fs::write(&unit, "modified")?;
        assert!(install_files(&dirs).is_err());
        uninstall_files(&dirs)?;
        assert_eq!(fs::read_to_string(custom)?, "mine");
        assert_eq!(fs::read_to_string(unit)?, "modified");
        assert!(!dirs.path(KWIN[1].0)?.exists());
        Ok(())
    }

    #[test]
    fn manifest_cannot_direct_removal_outside_known_destinations() -> Result<()> {
        let (root, dirs) = fixture("");
        let target = root.path().join("private");
        fs::write(&target, "mine")?;
        save(
            &dirs.path(MANIFEST)?,
            &Files::from([("../private".into(), vec!["mine".into()])]),
        )?;
        assert!(uninstall_files(&dirs).is_err());
        assert_eq!(fs::read_to_string(target)?, "mine");
        Ok(())
    }

    #[test]
    fn interrupted_upgrade_accepts_both_versions_then_retires_old_snapshots() -> Result<()> {
        let (_root, mut dirs) = fixture("");
        install_files(&dirs)?;
        let manifest = dirs.path(MANIFEST)?;
        let mut pending = load(&manifest)?.unwrap();
        dirs.exe_path = dirs.data_home.join("new/wisp");
        let next = dirs.files()?;
        for name in [DESKTOP, UNIT] {
            pending.get_mut(name).unwrap().push(next[name].clone());
        }
        save(&manifest, &pending)?;
        // Simulate interruption after replacing just the desktop entry.
        let path = dirs.path(DESKTOP)?;
        commit(stage(&path, next[DESKTOP].as_bytes())?, &path)?;
        install_files(&dirs)?;
        let complete = load(&manifest)?.unwrap();
        for (name, content) in next {
            assert_eq!(fs::read_to_string(dirs.path(&name)?)?, content);
            assert_eq!(complete[&name], [content]);
        }
        uninstall_files(&dirs)?;
        Ok(())
    }

    #[test]
    fn escapes_exec_syntax_and_rejects_line_injection() -> Result<()> {
        let (_root, mut dirs) = fixture("");
        dirs.exe_path = r#"/dir/"$%/wisp"#.into();
        let files = dirs.files()?;
        assert!(files[DESKTOP].contains(r#"Exec="/dir/\\"\\$%%/wisp" app"#));
        assert!(files[UNIT].contains(r#"ExecStart="/dir/\"$$%%/wisp" daemon"#));
        dirs.exe_path = "/bin/wisp\nExecStart=/bad".into();
        assert!(install_files(&dirs).is_err());
        Ok(())
    }
}
