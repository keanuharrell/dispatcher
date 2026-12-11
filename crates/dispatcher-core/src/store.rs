//! Storage abstraction for workspace files (ARCHITECTURE.md §10, seam 4).
//!
//! All workspace I/O goes through [`WorkspaceStore`], so a sync add-on can
//! wrap the filesystem store instead of patching file access. Paths are
//! always relative to the workspace root.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use crate::error::StoreError;

/// File access for one workspace. Paths are relative to the workspace root.
/// The files are small, so the API is synchronous.
pub trait WorkspaceStore: Send + Sync + fmt::Debug {
    /// Reads a UTF-8 file. Returns [`StoreError::NotFound`] if it doesn't exist.
    fn read_to_string(&self, path: &Path) -> Result<String, StoreError>;

    /// Replaces a file atomically (write a temp file, then rename), creating
    /// parent directories as needed. Readers see the old or the new content,
    /// never a partial write.
    fn write_atomic(&self, path: &Path, contents: &str) -> Result<(), StoreError>;

    /// Lists every file under `dir`, recursively, as paths relative to the
    /// workspace root, sorted. A missing directory yields an empty list.
    fn list_files(&self, dir: &Path) -> Result<Vec<PathBuf>, StoreError>;

    /// Whether a file or directory exists.
    fn exists(&self, path: &Path) -> Result<bool, StoreError>;

    /// Creates a directory and its parents.
    fn create_dir_all(&self, path: &Path) -> Result<(), StoreError>;

    /// Removes a file. Returns [`StoreError::NotFound`] if it doesn't exist.
    fn remove_file(&self, path: &Path) -> Result<(), StoreError>;
}

/// [`WorkspaceStore`] backed by a directory on the local filesystem.
#[derive(Clone, Debug)]
pub struct FsStore {
    root: PathBuf,
}

impl FsStore {
    /// A store rooted at `root` (the directory holding `dispatcher.toml`).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The workspace root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolves a workspace-relative path, rejecting absolute paths and `..`.
    fn resolve(&self, path: &Path) -> Result<PathBuf, StoreError> {
        let ok = path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
        if ok {
            Ok(self.root.join(path))
        } else {
            Err(StoreError::InvalidPath(path.to_path_buf()))
        }
    }

    fn walk(&self, abs: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> Result<(), StoreError> {
        let entries = match fs::read_dir(abs) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_err(rel, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| io_err(rel, e))?;
            let file_type = entry.file_type().map_err(|e| io_err(rel, e))?;
            let rel_child = rel.join(entry.file_name());
            if file_type.is_dir() {
                // Symlinked directories are skipped (file_type doesn't follow
                // links), which also rules out cycles.
                self.walk(&entry.path(), &rel_child, out)?;
            } else if file_type.is_file() || (file_type.is_symlink() && entry.path().is_file()) {
                out.push(rel_child);
            }
        }
        Ok(())
    }
}

fn io_err(path: &Path, source: io::Error) -> StoreError {
    if source.kind() == io::ErrorKind::NotFound {
        StoreError::NotFound(path.to_path_buf())
    } else {
        StoreError::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

impl WorkspaceStore for FsStore {
    fn read_to_string(&self, path: &Path) -> Result<String, StoreError> {
        fs::read_to_string(self.resolve(path)?).map_err(|e| io_err(path, e))
    }

    fn write_atomic(&self, path: &Path, contents: &str) -> Result<(), StoreError> {
        let abs = self.resolve(path)?;
        let file_name = abs
            .file_name()
            .ok_or_else(|| StoreError::InvalidPath(path.to_path_buf()))?
            .to_string_lossy()
            .into_owned();
        let dir = abs
            .parent()
            .ok_or_else(|| StoreError::InvalidPath(path.to_path_buf()))?;
        fs::create_dir_all(dir).map_err(|e| io_err(path, e))?;

        // The temp file sits next to the target so the rename stays on one
        // filesystem. Its name doesn't end in .toml, so loaders ignore it.
        let tmp = dir.join(format!(
            ".{file_name}.tmp-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let result = (|| {
            let mut file = fs::File::create_new(&tmp)?;
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            fs::rename(&tmp, &abs)
        })();
        if let Err(e) = result {
            let _ = fs::remove_file(&tmp);
            return Err(io_err(path, e));
        }
        Ok(())
    }

    fn list_files(&self, dir: &Path) -> Result<Vec<PathBuf>, StoreError> {
        let abs = self.resolve(dir)?;
        let mut out = Vec::new();
        self.walk(&abs, dir, &mut out)?;
        out.sort();
        Ok(out)
    }

    fn exists(&self, path: &Path) -> Result<bool, StoreError> {
        self.resolve(path)?
            .try_exists()
            .map_err(|e| io_err(path, e))
    }

    fn create_dir_all(&self, path: &Path) -> Result<(), StoreError> {
        fs::create_dir_all(self.resolve(path)?).map_err(|e| io_err(path, e))
    }

    fn remove_file(&self, path: &Path) -> Result<(), StoreError> {
        fs::remove_file(self.resolve(path)?).map_err(|e| io_err(path, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_escaping_paths() {
        let store = FsStore::new("/nonexistent-root");
        assert!(matches!(
            store.read_to_string(Path::new("../x")),
            Err(StoreError::InvalidPath(_))
        ));
        assert!(matches!(
            store.read_to_string(Path::new("/etc/passwd")),
            Err(StoreError::InvalidPath(_))
        ));
    }

    #[test]
    fn write_list_remove() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path());
        store
            .write_atomic(Path::new("a/b/c.toml"), "x = 1\n")
            .unwrap();
        store
            .write_atomic(Path::new("a/b/c.toml"), "x = 2\n")
            .unwrap();
        store.write_atomic(Path::new("a/d.toml"), "").unwrap();
        assert_eq!(
            store.read_to_string(Path::new("a/b/c.toml")).unwrap(),
            "x = 2\n"
        );
        assert_eq!(
            store.list_files(Path::new("a")).unwrap(),
            vec![Path::new("a/b/c.toml"), Path::new("a/d.toml")]
        );
        assert!(store.list_files(Path::new("missing")).unwrap().is_empty());
        store.remove_file(Path::new("a/d.toml")).unwrap();
        assert!(!store.exists(Path::new("a/d.toml")).unwrap());
        assert!(matches!(
            store.remove_file(Path::new("a/d.toml")),
            Err(StoreError::NotFound(_))
        ));
    }
}
