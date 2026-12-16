use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=RBCS_VERSION");
    let version = env::var("RBCS_VERSION")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(git_version)
        .unwrap_or_else(|| {
            panic!(
                "unable to determine the RBCS version: set RBCS_VERSION or build from a git checkout"
            )
        });
    println!("cargo:rustc-env=RBCS_VERSION={version}");
}

fn git_version() -> Option<String> {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR")?);
    for path in ["HEAD", "packed-refs", "refs"] {
        if let Some(path) = git_path(&manifest_dir, path) {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    git_output(
        &manifest_dir,
        &["describe", "--tags", "--exact-match", "HEAD"],
    )
    .or_else(|| git_output(&manifest_dir, &["rev-parse", "--short", "HEAD"]))
}

fn git_path(directory: &Path, path: &str) -> Option<PathBuf> {
    let output = Command::new("git")
        .current_dir(directory)
        .args(["rev-parse", "--git-path", path])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8(output.stdout).ok()?;
    let path = PathBuf::from(path.trim());
    Some(if path.is_absolute() {
        path
    } else {
        directory.join(path)
    })
}

fn git_output(directory: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .current_dir(directory)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let output = String::from_utf8(output.stdout).ok()?;
    let output = output.trim();
    (!output.is_empty()).then(|| output.to_owned())
}
