//! Shared installation layout and pinned INT8 model manifest.
use anyhow::{Context, Result, ensure};
use std::{
    env, fs,
    os::unix::fs::MetadataExt,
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

pub fn directory() -> Result<PathBuf> {
    env::var_os("WISP_PARAKEET_DIR").map_or_else(
        || Ok(super::model_dir()?.join("parakeet-tdt-0.6b-v3-int8")),
        |p| Ok(p.into()),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrtRuntimeSpec {
    pub version: &'static str,
    pub url: &'static str,
    pub archive_name: &'static str,
    pub archive_size: u64,
    pub archive_sha256: &'static str,
    pub lib_member: &'static str,
    pub lib_name: &'static str,
    pub lib_size: u64,
    pub lib_sha256: &'static str,
}

pub const ORT_X86_64: OrtRuntimeSpec = OrtRuntimeSpec {
    version: "1.23.2",
    url: "https://github.com/microsoft/onnxruntime/releases/download/v1.23.2/onnxruntime-linux-x64-1.23.2.tgz",
    archive_name: "onnxruntime-linux-x64-1.23.2.tgz",
    archive_size: 8_309_231,
    archive_sha256: "1fa4dcaef22f6f7d5cd81b28c2800414350c10116f5fdd46a2160082551c5f9b",
    lib_member: "onnxruntime-linux-x64-1.23.2/lib/libonnxruntime.so.1.23.2",
    lib_name: "libonnxruntime.so.1.23.2",
    lib_size: 22_326_072,
    lib_sha256: "13ab8084954fa4a47c777880180b90810d6020f021441395712b48a75b74c68b",
};

pub const ORT_AARCH64: OrtRuntimeSpec = OrtRuntimeSpec {
    url: "https://github.com/microsoft/onnxruntime/releases/download/v1.23.2/onnxruntime-linux-aarch64-1.23.2.tgz",
    archive_name: "onnxruntime-linux-aarch64-1.23.2.tgz",
    archive_size: 7_254_068,
    archive_sha256: "7c63c73560ed76b1fac6cff8204ffe34fe180e70d6582b5332ec094810241e5c",
    lib_member: "onnxruntime-linux-aarch64-1.23.2/lib/libonnxruntime.so.1.23.2",
    lib_size: 18_693_384,
    lib_sha256: "648ffa64fbe027ae27139109410900cf776a030dec2dbbac51053318cc44c286",
    ..ORT_X86_64
};

pub fn ort_spec() -> Result<&'static OrtRuntimeSpec> {
    #[cfg(target_arch = "x86_64")]
    {
        Ok(&ORT_X86_64)
    }
    #[cfg(target_arch = "aarch64")]
    {
        Ok(&ORT_AARCH64)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    anyhow::bail!(
        "Unsupported ONNX Runtime architecture: {}",
        env::consts::ARCH
    )
}

pub fn ort_dir() -> Result<PathBuf> {
    Ok(super::data_dir()?.join(format!("runtime/onnxruntime-{}", ort_spec()?.version)))
}

pub fn ort_library() -> Result<PathBuf> {
    resolve_library(env::var_os("WISP_ORT_PATH").map(PathBuf::from))
}

fn resolve_library(path: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = path {
        ensure!(path.is_absolute(), "WISP_ORT_PATH must be an absolute path");
        return Ok(path);
    }
    Ok(ort_dir()?.join(ort_spec()?.lib_name))
}

pub fn verify_ort_dir(parent: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(parent)?;
    let uid = rustix::process::getuid().as_raw();
    ensure!(
        meta.is_dir() && (meta.uid() == uid || meta.uid() == 0) && meta.mode() & 0o022 == 0,
        "Unsafe ONNX Runtime directory: {}",
        parent.display()
    );
    Ok(())
}

pub fn verify_ort(path: &Path) -> Result<()> {
    let spec = ort_spec()?;
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("Cannot inspect {}", path.display()))?;
    ensure!(
        meta.is_file(),
        "Expected a regular file at {}",
        path.display()
    );
    verify_ort_dir(path.parent().context("Invalid ONNX Runtime path")?)?;
    ensure!(
        (meta.uid() == rustix::process::getuid().as_raw() || meta.uid() == 0)
            && meta.mode() & 0o022 == 0,
        "Unsafe ONNX Runtime library: {}",
        path.display()
    );
    verify_file(path, spec.lib_size, spec.lib_sha256)
}

pub fn verify_all(model_dir: &Path, ort_lib: &Path) -> Result<()> {
    verify(model_dir)?;
    verify_ort(ort_lib)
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
        .context(crate::safe_message::SafeMessage::CHECKSUM_TOOL)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_matches_target() {
        match env::consts::ARCH {
            "x86_64" => assert_eq!(ort_spec().unwrap(), &ORT_X86_64),
            "aarch64" => assert_eq!(ort_spec().unwrap(), &ORT_AARCH64),
            _ => assert!(ort_spec().is_err()),
        }
    }

    #[test]
    fn runtime_override_requires_absolute_path() {
        for path in ["", "relative/lib.so", "../lib.so"] {
            assert!(resolve_library(Some(path.into())).is_err());
        }
        let path = PathBuf::from("/opt/ort/lib.so");
        assert_eq!(resolve_library(Some(path.clone())).unwrap(), path);
    }

    #[test]
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn rejects_invalid_runtime() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = env::temp_dir().join(format!("wisp-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let path = dir.join("lib.so");
        let file = fs::File::create(&path)?;
        file.set_permissions(fs::Permissions::from_mode(0o644))?;
        assert!(
            verify_ort(&path)
                .unwrap_err()
                .to_string()
                .contains("Wrong size")
        );
        file.set_len(ort_spec()?.lib_size)?;
        assert!(
            verify_ort(&path)
                .unwrap_err()
                .to_string()
                .contains("SHA-256")
        );
        let link = dir.join("link");
        symlink(&path, &link)?;
        assert!(
            verify_ort(&link)
                .unwrap_err()
                .to_string()
                .contains("regular file")
        );
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o770))?;
        assert!(verify_ort_dir(&dir).is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
