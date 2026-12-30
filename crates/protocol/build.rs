use std::{env, fs, path::Path, process::Command};

fn revision() -> Option<String> {
    // A source archive may itself be unpacked inside an unrelated repository.
    let git = Path::new("../../.git");
    let dir = if git.is_file() {
        let link = fs::read_to_string(git).ok()?;
        git.parent()?.join(link.trim().strip_prefix("gitdir: ")?)
    } else {
        git.to_owned()
    };
    let head = dir.join("HEAD");
    let contents = fs::read_to_string(&head).ok()?;
    println!("cargo:rerun-if-changed={}", head.display());
    // HEAD normally names a branch and stays unchanged across commits.
    if let Some(branch) = contents.trim().strip_prefix("ref: ") {
        let common = fs::read_to_string(dir.join("commondir"))
            .map(|path| dir.join(path.trim()))
            .unwrap_or(dir);
        let reference = common.join(branch);
        // A commit on a packed branch creates a loose ref without changing
        // packed-refs. Watch its nearest existing parent until that happens.
        if let Some(tracked) = reference.ancestors().find(|path| path.exists()) {
            println!("cargo:rerun-if-changed={}", tracked.display());
        }
        let packed = common.join("packed-refs");
        if !reference.exists() && packed.is_file() {
            println!("cargo:rerun-if-changed={}", packed.display());
        }
    }
    let output = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()?;
    let hash = std::str::from_utf8(&output.stdout).ok()?.trim();
    (output.status.success() && !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hash.to_owned())
}

fn main() {
    println!("cargo:rerun-if-env-changed=WISP_BUILD_ID_OVERRIDE");
    let id = env::var("WISP_BUILD_ID_OVERRIDE")
        .ok()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty() && !id.contains(['\r', '\n']))
        .unwrap_or_else(|| {
            let rev = revision().unwrap_or_else(|| "source".into());
            format!("{}+{rev}", env!("CARGO_PKG_VERSION"))
        });
    println!("cargo:rustc-env=WISP_BUILD_ID={id}");
}
