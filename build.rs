//! Records the build target and, when the package is built from its own Git
//! checkout, the commit.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=WALLET_FOR_AGENTS_TARGET={target}");
    let commit = env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .and_then(|dir| git_commit(&dir))
        .unwrap_or_default();
    println!("cargo:rustc-env=WALLET_FOR_AGENTS_COMMIT={commit}");
}

/// The commit of `HEAD` when `dir` is the top of a Git working tree.
///
/// A package unpacked inside an unrelated repository, for example a registry
/// cache under a home directory kept in Git, must not report that
/// repository's commit.
fn git_commit(dir: &Path) -> Option<String> {
    let top = git(dir, &["rev-parse", "--show-toplevel"])?;
    if Path::new(&top).canonicalize().ok()? != dir.canonicalize().ok()? {
        return None;
    }
    for name in ["HEAD", "packed-refs"] {
        if let Some(path) = git_path(dir, name)
            && path.exists()
        {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    // A packed branch ref has no file of its own until the next commit on the
    // branch writes one. Watching the nearest existing directory of the ref
    // under `refs` notices that file when it appears.
    if let Some(branch_ref) = git(dir, &["symbolic-ref", "-q", "HEAD"])
        && let Some(path) = git_path(dir, &branch_ref)
        && let Some(refs) = git_path(dir, "refs")
        && let Some(existing) = path
            .ancestors()
            .find(|candidate| candidate.starts_with(&refs) && candidate.exists())
    {
        println!("cargo:rerun-if-changed={}", existing.display());
    }
    let commit = git(dir, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let is_hash = commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit());
    is_hash.then_some(commit)
}

/// The absolute path of `name` inside the Git directory of `dir`.
fn git_path(dir: &Path, name: &str) -> Option<PathBuf> {
    git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-path", name],
    )
    .map(PathBuf::from)
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    Some(text.trim().to_owned())
}
