//! A path to the `dispatch` executable that survives upgrades, for files
//! that outlive this process: the browser's native-messaging manifest and
//! MCP client configs (ARCHITECTURE.md §13, "Stable executable paths").
//!
//! Under Homebrew, the running binary resolves to
//! `<prefix>/Cellar/dispatch/<version>/bin/dispatch`, which `brew upgrade`
//! deletes. The `<prefix>/bin/dispatch` link stays, so when it points at this
//! same binary we write the link instead. Every other path (a cargo target
//! dir, `~/.cargo/bin`, `Dispatcher.app/Contents/MacOS/dispatch`, where the
//! cask's own link resolves to) is returned unchanged.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// Prefixes Homebrew installs into by default, checked after the one the
/// Cellar path itself names and `$HOMEBREW_PREFIX`.
const DEFAULT_PREFIXES: &[&str] = &["/opt/homebrew", "/usr/local", "/home/linuxbrew/.linuxbrew"];

/// `exe`, or the Homebrew `bin` link that points at it when `exe` lives in a
/// Homebrew Cellar.
pub fn stabilize(exe: &Path) -> PathBuf {
    let mut prefixes: Vec<PathBuf> = std::env::var_os("HOMEBREW_PREFIX")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .collect();
    prefixes.extend(DEFAULT_PREFIXES.iter().map(PathBuf::from));
    stabilize_with(exe, &prefixes)
}

/// [`stabilize`] with an explicit list of fallback prefixes.
///
/// A candidate `<prefix>/bin/<file name>` is used only if it resolves to the
/// same file as `exe`, so a stale or foreign link is never written.
pub fn stabilize_with(exe: &Path, prefixes: &[PathBuf]) -> PathBuf {
    let Ok(canonical) = exe.canonicalize() else {
        return exe.to_path_buf();
    };
    let (Some(cellar_prefix), Some(name)) = (cellar_prefix(&canonical), canonical.file_name())
    else {
        return exe.to_path_buf();
    };
    std::iter::once(cellar_prefix)
        .chain(prefixes.iter().cloned())
        .map(|prefix| prefix.join("bin").join(name))
        .find(|link| link.canonicalize().is_ok_and(|target| target == canonical))
        .unwrap_or_else(|| exe.to_path_buf())
}

/// For `<prefix>/Cellar/<formula>/<version>/bin/<file>`, the `<prefix>`.
fn cellar_prefix(path: &Path) -> Option<PathBuf> {
    let parts: Vec<Component<'_>> = path.components().collect();
    // ... "Cellar", formula, version, "bin", file: the last five components.
    let at = parts.len().checked_sub(5)?;
    let tail = &parts[at..];
    let is = |c: &Component<'_>, s: &str| c.as_os_str() == OsStr::new(s);
    if !is(&tail[0], "Cellar") || !is(&tail[3], "bin") {
        return None;
    }
    Some(parts[..at].iter().collect())
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    /// A canonical temp dir (macOS's `/var` is a link to `/private/var`).
    fn root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        (dir, path)
    }

    fn file(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"#!/bin/sh\n").unwrap();
    }

    /// `<prefix>/Cellar/dispatch/<version>/bin/dispatch`, linked from
    /// `<prefix>/bin/dispatch` with a relative link, as brew does.
    fn brew_install(prefix: &Path, version: &str) -> PathBuf {
        let exe = prefix.join(format!("Cellar/dispatch/{version}/bin/dispatch"));
        file(&exe);
        fs::create_dir_all(prefix.join("bin")).unwrap();
        let link = prefix.join("bin/dispatch");
        let _ = fs::remove_file(&link);
        symlink(format!("../Cellar/dispatch/{version}/bin/dispatch"), &link).unwrap();
        exe
    }

    #[test]
    fn cellar_path_maps_to_the_prefix_bin_link() {
        let (_dir, prefix) = root();
        let exe = brew_install(&prefix, "0.1.0");
        assert_eq!(stabilize_with(&exe, &[]), prefix.join("bin/dispatch"));
    }

    #[test]
    fn cellar_path_maps_through_a_fallback_prefix() {
        // A custom HOMEBREW_CELLAR outside the prefix: the Cellar's parent has
        // no link, the configured prefix does.
        let (_dir, root) = root();
        let exe = root.join("cellars/Cellar/dispatch/0.2.0/bin/dispatch");
        file(&exe);
        let prefix = root.join("brew");
        fs::create_dir_all(prefix.join("bin")).unwrap();
        symlink(&exe, prefix.join("bin/dispatch")).unwrap();
        assert_eq!(
            stabilize_with(&exe, std::slice::from_ref(&prefix)),
            prefix.join("bin/dispatch")
        );
    }

    #[test]
    fn link_to_another_version_is_not_used() {
        let (_dir, prefix) = root();
        let old = brew_install(&prefix, "0.1.0");
        brew_install(&prefix, "0.2.0"); // the link now points at 0.2.0
        assert_eq!(stabilize_with(&old, &[]), old);
    }

    #[test]
    fn cellar_path_without_a_link_is_unchanged() {
        let (_dir, prefix) = root();
        let exe = prefix.join("Cellar/dispatch/0.1.0/bin/dispatch");
        file(&exe);
        assert_eq!(stabilize_with(&exe, &[]), exe);
    }

    #[test]
    fn app_bundle_path_is_unchanged() {
        let (_dir, root) = root();
        let exe = root.join("Applications/Dispatcher.app/Contents/MacOS/dispatch");
        file(&exe);
        // Even with a brew-style link to it (the cask's `binary` stanza).
        fs::create_dir_all(root.join("bin")).unwrap();
        symlink(&exe, root.join("bin/dispatch")).unwrap();
        assert_eq!(stabilize_with(&exe, std::slice::from_ref(&root)), exe);
    }

    #[test]
    fn other_paths_are_unchanged() {
        let (_dir, root) = root();
        let exe = root.join("target/release/dispatch");
        file(&exe);
        assert_eq!(stabilize_with(&exe, &[]), exe);
        let missing = root.join("nowhere/dispatch");
        assert_eq!(stabilize_with(&missing, &[]), missing);
    }

    #[test]
    fn cellar_prefix_needs_the_full_shape() {
        assert_eq!(
            cellar_prefix(Path::new(
                "/opt/homebrew/Cellar/dispatch/0.1.0/bin/dispatch"
            )),
            Some(PathBuf::from("/opt/homebrew"))
        );
        assert_eq!(
            cellar_prefix(Path::new(
                "/opt/homebrew/Cellar/dispatch/0.1.0/libexec/dispatch"
            )),
            None
        );
        assert_eq!(cellar_prefix(Path::new("/usr/local/bin/dispatch")), None);
        assert_eq!(cellar_prefix(Path::new("bin/dispatch")), None);
    }
}
