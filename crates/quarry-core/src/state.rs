//! Services Quarry's actions share.

use std::path::{Path, PathBuf};

use crate::workspace::{Workspace, WorkspaceError};

/// Where the workspace is. Each call re-reads it from disk, so hand edits
/// and `git pull` apply at once. Embedded only: one workspace per process.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceHandle {
    root: Option<PathBuf>,
}

impl WorkspaceHandle {
    /// The workspace at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: Some(root.into()),
        }
    }

    /// No workspace: only `workspace.init` works.
    pub fn none() -> Self {
        Self::default()
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    pub fn open(&self) -> Result<Workspace, WorkspaceError> {
        match &self.root {
            Some(root) => Workspace::open(root),
            None => Err(WorkspaceError::NotFound(
                std::env::current_dir().unwrap_or_default(),
            )),
        }
    }
}
