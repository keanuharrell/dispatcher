//! [`KnownWorkspaces`]: the workspace roots the user has opened, and their
//! ids (ARCHITECTURE.md §5, "Secrets").
//!
//! Keychain secrets are keyed by workspace id and environment, and an id is
//! just a string in `dispatcher.toml`: a copy of a workspace (or a directory
//! an agent wrote with someone else's id) would read the same secrets. So
//! the approval policy lets an agent or MCP client open only roots the user
//! has opened (or approved) before, and never one whose id belongs to
//! another known or open root.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    workspaces: Vec<Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    root: PathBuf,
    id: String,
}

/// Workspace roots opened by the user (or with their approval), with the
/// id each had then. In memory, or persisted to a JSON file so it survives
/// daemon restarts. A registry service.
#[derive(Debug, Default)]
pub struct KnownWorkspaces {
    path: Option<PathBuf>,
    roots: Mutex<BTreeMap<PathBuf, String>>,
}

impl KnownWorkspaces {
    /// In memory only.
    pub fn new() -> Self {
        Self::default()
    }

    /// Persisted to `path` (read now; a missing or unreadable file starts
    /// empty).
    pub fn with_file(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let roots = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<File>(&t).ok())
            .map(|f| f.workspaces.into_iter().map(|e| (e.root, e.id)).collect())
            .unwrap_or_default();
        Self {
            path: Some(path),
            roots: Mutex::new(roots),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<PathBuf, String>> {
        // Each critical section is one map operation.
        self.roots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remembers that `root` (canonical) was opened with `id`.
    pub fn record(&self, root: &Path, id: &str) {
        let changed = {
            let mut roots = self.lock();
            roots.insert(root.to_owned(), id.to_owned()).as_deref() != Some(id)
        };
        if changed {
            self.save();
        }
    }

    /// Whether `root` was opened before, with `id`.
    pub fn is_known(&self, root: &Path, id: &str) -> bool {
        self.lock().get(root).is_some_and(|known| known == id)
    }

    /// Another known root with `id`, if any.
    pub fn other_root_with(&self, root: &Path, id: &str) -> Option<PathBuf> {
        self.lock()
            .iter()
            .find(|(r, i)| r.as_path() != root && i.as_str() == id)
            .map(|(r, _)| r.clone())
    }

    fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let file = File {
            workspaces: self
                .lock()
                .iter()
                .map(|(root, id)| Entry {
                    root: root.clone(),
                    id: id.clone(),
                })
                .collect(),
        };
        let Ok(text) = serde_json::to_string_pretty(&file) else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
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
