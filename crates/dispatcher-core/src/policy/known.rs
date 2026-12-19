//! [`KnownWorkspaces`]: the workspace roots the user has opened, and their
//! ids (ARCHITECTURE.md §5, "Secrets").
//!
//! Keychain secrets are keyed by workspace id and environment, and an id is
//! just a string in `dispatcher.toml`: a copy of a workspace (or a directory
//! an agent wrote with someone else's id) would read the same secrets. So
//! the approval policy lets an agent or MCP client open only roots the user
//! has opened (or approved) before, and never one whose id belongs to
//! another known or open root.

use std::path::{Path, PathBuf};

use windlass_core::known_roots::KnownRoots;

/// Workspace roots opened by the user (or with their approval), with the
/// id each had then. In memory, or persisted to a JSON file so it survives
/// daemon restarts. A registry service. The kernel's
/// [`KnownRoots`], read once per process.
#[derive(Debug, Default)]
pub struct KnownWorkspaces {
    roots: KnownRoots,
}

impl KnownWorkspaces {
    /// In memory only.
    pub fn new() -> Self {
        Self::default()
    }

    /// Persisted to `path` (read now; a missing or unreadable file starts
    /// empty).
    pub fn with_file(path: impl Into<PathBuf>) -> Self {
        Self {
            roots: KnownRoots::cached_file(path),
        }
    }

    /// Remembers that `root` (canonical) was opened with `id`. Failing to
    /// save only loses the entry after a restart.
    pub fn record(&self, root: &Path, id: &str) {
        let _ = self.roots.record(root, id);
    }

    /// Whether `root` was opened before, with `id`.
    pub fn is_known(&self, root: &Path, id: &str) -> bool {
        self.roots.is_known(root, id)
    }

    /// Another known root with `id`, if any.
    pub fn other_root_with(&self, root: &Path, id: &str) -> Option<PathBuf> {
        self.roots.other_root_with(root, id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known.json");
        let known = KnownWorkspaces::with_file(&path);
        known.record(Path::new("/a"), "id-1");
        assert!(known.is_known(Path::new("/a"), "id-1"));
        assert!(!known.is_known(Path::new("/a"), "id-2"));
        assert_eq!(
            known.other_root_with(Path::new("/b"), "id-1"),
            Some(PathBuf::from("/a"))
        );
        assert_eq!(known.other_root_with(Path::new("/a"), "id-1"), None);
        let again = KnownWorkspaces::with_file(&path);
        assert!(again.is_known(Path::new("/a"), "id-1"));
    }
}
