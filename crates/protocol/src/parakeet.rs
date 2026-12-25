//! Shared installation layout and pinned INT8 model manifest.
use anyhow::{Context, Result, ensure};
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

pub const FILES: [(&str, u64, &str); 4] = [
    (
        "config.json",
        131,
        "7bca5613d27a6afbd685bc7fed04a216e75370c5e62db1d14dbd97bbdc8b29cd",
    ),
    (
        "vocab.txt",
        93939,
        "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
    ),
    (
        "decoder_joint-model.int8.onnx",
        18202004,
        "eea7483ee3d1a30375daedc8ed83e3960c91b098812127a0d99d1c8977667a70",
    ),
    (
        "encoder-model.int8.onnx",
        652183999,
        "6139d2fa7e1b086097b277c7149725edbab89cc7c7ae64b23c741be4055aff09",
    ),
];
pub const SILERO: (&str, u64, &str) = (
    "silero_vad.onnx",
    2204103,
    "f6f4407b41e05e277e7f5cfd9b9ae957b1dfe763c6076a934734c0b448e09b31",
);
pub const IMPORTS: &str = "import onnx_asr, onnxruntime";

pub fn directory() -> Result<PathBuf> {
    env::var_os("WISP_PARAKEET_DIR").map_or_else(
        || Ok(super::model_dir()?.join("parakeet-tdt-0.6b-v3-int8")),
        |p| Ok(p.into()),
    )
}
pub fn venv() -> Result<PathBuf> {
    Ok(super::data_dir()?.join("parakeet-venv"))
}
pub fn python() -> Result<PathBuf> {
    env::var_os("WISP_PARAKEET_PYTHON")
        .map_or_else(|| Ok(venv()?.join("bin/python")), |p| Ok(p.into()))
}

pub fn verify_file(path: &Path, size: u64, hash: &str) -> Result<()> {
    let file =
        std::fs::File::open(path).with_context(|| format!("Cannot open {}", path.display()))?;
    ensure!(
        file.metadata()?.len() == size,
        "Wrong size for {}",
        path.display()
    );
    let out = Command::new("sha256sum")
        .stdin(file)
        .output()
        .context("Need sha256sum")?;
    ensure!(
        out.status.success() && out.stdout.split(|&b| b == b' ').next() == Some(hash.as_bytes()),
        "SHA-256 mismatch for {}",
        path.display()
    );
    Ok(())
}
pub fn verify(dir: &Path) -> Result<()> {
    if dir.join(SILERO.0).try_exists()? {
        verify_file(&dir.join(SILERO.0), SILERO.1, SILERO.2)?;
    }
    for (name, size, hash) in FILES {
        verify_file(&dir.join(name), size, hash)?;
    }
    Ok(())
}
