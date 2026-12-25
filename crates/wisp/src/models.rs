use anyhow::{Context, Result, ensure};
use std::{fs, path::Path, process::Command};
use wisp_protocol::{SPEECH_MODEL, VAD_MODEL, model_dir};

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
