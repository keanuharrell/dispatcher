//! Records the git commit this crate is built from, for the daemon's build
//! identity (`build_info.rs`, ARCHITECTURE.md §2b "Upgrades").
//!
//! Sets `DISPATCHER_GIT_COMMIT` (12 hex digits, empty without git) and
//! `DISPATCHER_GIT_DIRTY` (`1` if tracked files differ from the commit).
//! Builds without git (a source tarball, a vendored copy) get empty values;
//! the runtime then falls back to a fingerprint of the executable.
//!
//! The script reruns when `HEAD` or the branch it points at moves, not on
//! every edit: watching the index or the tree would rebuild every crate that
//! depends on this one after each `git status`. The dirty flag can therefore
//! be stale in a working tree, which is why debug and dirty builds also carry
//! the executable's fingerprint.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let commit = git(&dir, &["rev-parse", "--short=12", "HEAD"]).unwrap_or_default();
    let dirty = !commit.is_empty()
        && git(&dir, &["status", "--porcelain", "--untracked-files=no"])
            .is_some_and(|s| !s.is_empty());

    if !commit.is_empty() {
        let resolve = |p: String| {
            let p = PathBuf::from(p);
            if p.is_absolute() { p } else { dir.join(p) }
        };
        if let Some(git_dir) = git(&dir, &["rev-parse", "--git-dir"]).map(resolve) {
            let head = git_dir.join("HEAD");
            let common = git(&dir, &["rev-parse", "--git-common-dir"])
                .map(resolve)
                .unwrap_or_else(|| git_dir.clone());
            // The reflog moves on every commit and checkout, even when the
            // branch's ref is packed.
            let mut watch = vec![
                head.clone(),
                git_dir.join("logs/HEAD"),
                common.join("packed-refs"),
            ];
            if let Ok(contents) = std::fs::read_to_string(&head)
                && let Some(reference) = contents.trim().strip_prefix("ref: ")
            {
                watch.push(common.join(reference));
            }
            // A missing path would make cargo rerun the script on every build.
            for path in watch.iter().filter(|p| p.exists()) {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
    println!("cargo:rustc-env=DISPATCHER_GIT_COMMIT={commit}");
    println!(
        "cargo:rustc-env=DISPATCHER_GIT_DIRTY={}",
        if dirty { "1" } else { "0" }
    );
}
