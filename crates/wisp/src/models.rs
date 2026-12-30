use anyhow::{Context, Result, ensure};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
    process::Command,
};
use wisp_protocol::{SPEECH_MODEL, VAD_MODEL, model_dir, parakeet as pk};

const FILES: [(&str, &str, &str); 2] = [
    (
        SPEECH_MODEL,
        "ggerganov/whisper.cpp",
        "921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f",
    ),
    (
        VAD_MODEL,
        "ggml-org/whisper-vad",
        "2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987",
    ),
];

fn verify(file: &Path, expected: &str) -> Result<()> {
    ensure!(file.is_file(), "Missing {}", file.display());
    let out = Command::new("sha256sum")
        .arg("--")
        .arg(file)
        .output()
        .context("Need sha256sum")?;
    ensure!(
        out.status.success()
            && out.stdout.split(|&b| b == b' ').next() == Some(expected.as_bytes()),
        "SHA-256 mismatch for {}",
        file.display()
    );
    Ok(())
}

pub fn run(install: bool, source: Option<&Path>) -> Result<String> {
    let dir = model_dir()?;
    if install {
        fs::create_dir_all(&dir)?;
        let stage = tempfile::tempdir_in(&dir)?;
        let mut ready = Vec::new();
        for (name, repo, hash) in FILES {
            if verify(&dir.join(name), hash).is_ok() {
                continue;
            }
            let file = stage.path().join(name);
            if let Some(src) = source {
                fs::copy(src.join(name), &file)?;
            } else {
                eprintln!("Downloading {name}");
                let url = format!("https://huggingface.co/{repo}/resolve/main/{name}");
                ensure!(
                    Command::new("curl")
                        .args([
                            "-q",
                            "--fail",
                            "--location",
                            "--proto",
                            "=https",
                            "--max-time",
                            "600",
                            "--max-filesize",
                            "80000000",
                            "--output"
                        ])
                        .arg(&file)
                        .arg(url)
                        .status()
                        .context("Need curl")?
                        .success(),
                    "Download failed for {name}"
                );
            }
            verify(&file, hash)?;
            ready.push(name);
        }
        for name in ready {
            fs::rename(stage.path().join(name), dir.join(name))?;
        }
    }
    for (name, _, hash) in FILES {
        verify(&dir.join(name), hash)?;
    }
    Ok(format!(
        "Verified Tiny English and Silero in {}",
        dir.display()
    ))
}

const REVISIONS: [&str; 3] = [
    "676e7dfc730a954fba4463b3c03611ab513fa273",
    "52f237ef8ceb35228717b31a9f689eec2b5d704b",
    "30888a17aa193ffcca9f8c9348bc03cee370bcc5",
];

fn download(file: &Path, name: &str, size: u64, hash: &str) -> Result<()> {
    let (repo, revisions): (_, &[&str]) = if name == pk::SILERO.0 {
        (
            "silero-vad-onnx",
            &["4eb445749f1adca3812a6a971e870c7d344d733d"],
        )
    } else {
        ("parakeet-tdt-0.6b-v3-onnx", &REVISIONS)
    };
    for revision in revisions {
        eprintln!("Downloading {name} at {revision}");
        let url = format!("https://huggingface.co/istupakov/{repo}/resolve/{revision}/{name}");
        if Command::new("curl")
            .args([
                "-q",
                "--fail",
                "--location",
                "--proto",
                "=https",
                "--max-time",
                "1800",
                "--max-filesize",
                "750000000",
                "--progress-bar",
                "--output",
            ])
            .arg(file)
            .arg(url)
            .status()
            .context("Need curl")?
            .success()
        {
            match pk::verify_file(file, size, hash) {
                Ok(()) => return Ok(()),
                Err(e) => eprintln!("{e}"),
            }
        }
    }
    anyhow::bail!("Could not download a verified copy of {name}")
}

fn install_files(dir: &Path, source: Option<&Path>, files: &[(&str, u64, &str)]) -> Result<()> {
    let parent = dir.parent().context("Invalid model directory")?;
    fs::create_dir_all(parent)?;
    let stage = tempfile::tempdir_in(parent)?;
    let mut ready = Vec::new();
    for &(name, size, hash) in files {
        if pk::verify_file(&dir.join(name), size, hash).is_ok() {
            continue;
        }
        let file = stage.path().join(name);
        if let Some(src) = source {
            fs::copy(src.join(name), &file).with_context(|| format!("Cannot copy {name}"))?;
            pk::verify_file(&file, size, hash)?;
        } else {
            download(&file, name, size, hash)?;
        }
        ready.push(name);
    }
    // A reader must see either the previous set or the fully verified set.
    // Reuse valid files by hard link so repairs need no second encoder copy.
    if ready.is_empty() {
        return Ok(());
    }
    if !dir.exists() {
        fs::rename(stage.path(), dir)?;
    } else if let [name] = ready.as_slice() {
        fs::rename(stage.path().join(name), dir.join(name))?;
    } else {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        ensure!(
            dir.symlink_metadata()?.is_dir(),
            "Expected a dedicated model directory at {}",
            dir.display()
        );
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            ensure!(
                !entry.file_type()?.is_dir(),
                "Cannot atomically repair {} with nested directories. Use a dedicated model directory",
                dir.display()
            );
            if !ready.iter().any(|&n| name == n) {
                fs::hard_link(entry.path(), stage.path().join(name))?;
            }
        }
        renameat_with(CWD, stage.path(), CWD, dir, RenameFlags::EXCHANGE)?;
    }
    Ok(())
}

fn checked(cmd: &mut Command) -> Result<()> {
    ensure!(
        cmd.status()
            .with_context(|| format!("Cannot run {cmd:?}"))?
            .success(),
        "Failed to run {cmd:?}"
    );
    Ok(())
}

fn install_ort(dest: &Path, source: Option<&Path>, spec: &pk::OrtRuntimeSpec) -> Result<()> {
    if pk::verify_ort(dest).is_ok() {
        return Ok(());
    }
    let parent = dest.parent().context("Invalid ONNX Runtime destination")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    pk::verify_ort_dir(parent)?;
    let stage = tempfile::tempdir_in(parent)?;
    fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o700))?;
    let staged = stage.path().join(spec.lib_name);
    if let Some(lib) = source
        .map(|src| src.join(spec.lib_name))
        .filter(|p| p.is_file())
    {
        fs::copy(lib, &staged)?;
    } else {
        let archive = stage.path().join(spec.archive_name);
        if let Some(src) = source {
            let local = src.join(spec.archive_name);
            ensure!(
                local.is_file(),
                "Expected {} or {} in {}",
                spec.lib_name,
                spec.archive_name,
                src.display()
            );
            fs::copy(local, &archive)?;
        } else {
            eprintln!("Downloading {}", spec.archive_name);
            checked(
                Command::new("curl")
                    .args([
                        "-q",
                        "--fail",
                        "--location",
                        "--proto",
                        "=https",
                        "--max-time",
                        "600",
                        "--max-filesize",
                        "25000000",
                        "--progress-bar",
                        "--output",
                    ])
                    .arg(&archive)
                    .arg(spec.url),
            )?;
        }
        pk::verify_file(&archive, spec.archive_size, spec.archive_sha256)?;
        checked(
            Command::new("tar")
                .env_remove("TAR_OPTIONS")
                .arg("-xzf")
                .arg(&archive)
                .args(["-O", spec.lib_member])
                .stdout(fs::File::create(&staged)?),
        )?;
    }
    pk::verify_file(&staged, spec.lib_size, spec.lib_sha256)?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o644))?;
    fs::rename(staged, dest)?;
    Ok(())
}

pub fn parakeet(install: bool, source: Option<&Path>) -> Result<String> {
    let dir = pk::directory()?;
    let ort_lib = pk::ort_library()?;
    let spec = pk::ort_spec()?;
    if install {
        install_ort(&ort_lib, source, spec)?;
        let mut files = pk::FILES.to_vec();
        files.push(pk::SILERO);
        install_files(&dir, source, &files)?;
    } else {
        pk::verify_all(&dir, &ort_lib)?;
    }
    Ok(format!(
        "Verified Parakeet-TDT v3 INT8 in {} with ONNX Runtime {} ({})",
        dir.display(),
        spec.version,
        ort_lib.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parakeet_manifest_and_staged_copy() {
        assert_eq!(
            pk::FILES.map(|(_, size, _)| size),
            [131, 93939, 18202004, 652183999]
        );
        for (_, _, hash) in pk::FILES {
            assert!(hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path();
        let dir = src.join("models");
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let files = [("a", 3, hash), ("b", 3, hash)];
        fs::write(src.join("a"), b"abc").unwrap();
        fs::write(src.join("b"), b"bad").unwrap();
        assert!(
            install_files(&dir, Some(src), &files)
                .unwrap_err()
                .to_string()
                .contains("SHA-256")
        );
        assert!(!dir.exists());
        fs::write(src.join("b"), b"abc").unwrap();
        install_files(&dir, Some(src), &files).unwrap();
        assert!(pk::verify_file(&dir.join("a"), 4, hash).is_err());
        fs::write(dir.join("a"), b"old").unwrap();
        fs::write(dir.join("b"), b"old").unwrap();
        fs::write(src.join("b"), b"bad").unwrap();
        assert!(install_files(&dir, Some(src), &files).is_err());
        assert_eq!(fs::read(dir.join("a")).unwrap(), b"old");
        fs::write(src.join("b"), b"abc").unwrap();
        fs::write(dir.join("notes"), b"keep").unwrap();
        install_files(&dir, Some(src), &files).unwrap();
        for (name, size, hash) in files {
            pk::verify_file(&dir.join(name), size, hash).unwrap();
        }
        assert_eq!(fs::read(dir.join("notes")).unwrap(), b"keep");
    }

    #[test]
    fn runtime_manifests() {
        for spec in [pk::ORT_X86_64, pk::ORT_AARCH64] {
            assert!(spec.archive_size > 0 && spec.lib_size > 0);
            for hash in [spec.archive_sha256, spec.lib_sha256] {
                assert!(hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
            }
            assert!(spec.url.ends_with(spec.archive_name));
            assert!(spec.lib_member.ends_with(spec.lib_name));
        }
    }

    #[test]
    fn runtime_staged_install() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let src = tmp.path();
        let mut spec = pk::OrtRuntimeSpec {
            lib_size: 3,
            lib_sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ..pk::ORT_X86_64
        };
        let member = src.join(spec.lib_member);
        fs::create_dir_all(member.parent().unwrap())?;
        fs::write(&member, b"abc")?;
        fs::write(src.join("extra"), b"ignore")?;
        let archive = src.join(spec.archive_name);
        checked(
            Command::new("tar")
                .env_remove("TAR_OPTIONS")
                .current_dir(src)
                .args(["-czf", spec.archive_name, spec.lib_member, "extra"]),
        )?;
        spec.archive_size = archive.metadata()?.len();
        let dir = src.join("runtime");
        let dest = dir.join(spec.lib_name);
        let install = |spec: &pk::OrtRuntimeSpec| install_ort(&dest, Some(src), spec);
        let err = install(&spec).unwrap_err().to_string();
        assert!(err.contains("SHA-256") && err.contains(spec.archive_name));
        assert!(!dest.exists());
        assert_eq!(dir.metadata()?.permissions().mode() & 0o777, 0o700);

        let digest = Command::new("sha256sum")
            .stdin(fs::File::open(&archive)?)
            .output()?;
        assert!(digest.status.success());
        spec.archive_sha256 = String::from_utf8(digest.stdout[..64].to_vec())?.leak();
        fs::write(&dest, b"old")?;
        let old = src.join("old");
        fs::hard_link(&dest, &old)?;
        let bad = pk::OrtRuntimeSpec {
            lib_sha256: pk::ORT_X86_64.lib_sha256,
            ..spec
        };
        let err = install(&bad).unwrap_err().to_string();
        assert!(err.contains("SHA-256") && err.contains(spec.lib_name));
        assert_eq!(fs::read(&dest)?, b"old");
        install(&spec)?;
        assert_eq!(fs::read(&dest)?, b"abc");
        assert_eq!(fs::read(old)?, b"old");
        assert_eq!(dest.metadata()?.permissions().mode() & 0o777, 0o644);
        assert_eq!(fs::read_dir(dir)?.count(), 1);

        let local = src.join(spec.lib_name);
        fs::write(&local, b"bad")?;
        assert!(install(&spec).is_err());
        assert_eq!(fs::read(&dest)?, b"abc");
        fs::remove_file(archive)?;
        fs::write(local, b"abc")?;
        install(&spec)?;
        assert_eq!(fs::read(dest)?, b"abc");
        Ok(())
    }
}
