//! Services Quarry's actions share.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::workspace::{Workspace, WorkspaceError};

/// The input field that names a call's workspace: an absolute path to the
/// directory holding `quarry.toml`. Every action that reads the workspace
/// takes it ([`WORKSPACE_ACTIONS`]), as an optional override: one daemon
/// serves every workspace of the user, so the CLI and `quarry mcp` name
/// theirs once, as the client root of their connection
/// (`ClientInfo::root`, read as `ActionContext::client_root`); an embedded
/// registry falls back to its [`WorkspaceHandle`]. Over MCP HTTP, which
/// has no client root, the tools take it.
pub const WORKSPACE_FIELD: &str = "workspace";

/// The actions whose input has a [`WORKSPACE_FIELD`].
pub const WORKSPACE_ACTIONS: &[&str] = &[
    "connection.add",
    "connection.list",
    "connection.test",
    "policy.test",
    "query.explain",
    "query.list",
    "query.run",
    "query.save",
    "schema.describe",
    "secret.delete",
    "secret.set",
];

/// The default workspace of an embedded registry. Each call re-reads it
/// from disk, so hand edits and `git pull` apply at once. A call that names
/// its own ([`WORKSPACE_FIELD`]), or comes with a client root, uses that
/// instead; a daemon's handle is [`named_only`](Self::named_only), so every
/// call there must name one.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceHandle {
    root: Option<PathBuf>,
    /// A daemon's handle: no default, and saying so is the error.
    named_only: bool,
}

impl WorkspaceHandle {
    /// The workspace at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: Some(root.into()),
            named_only: false,
        }
    }

    /// No workspace was found around the current directory: calls that
    /// name none fail with "no quarry.toml in <current dir>", and
    /// `workspace.init` works anyway.
    pub fn none() -> Self {
        Self::default()
    }

    /// A daemon's handle: every call must name its workspace.
    pub fn named_only() -> Self {
        Self {
            root: None,
            named_only: true,
        }
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// The default workspace.
    pub fn open(&self) -> Result<Workspace, WorkspaceError> {
        match &self.root {
            Some(root) => Workspace::open(root),
            None if self.named_only => Err(WorkspaceError::NoneGiven),
            None => Err(WorkspaceError::NotFound(
                std::env::current_dir().unwrap_or_default(),
            )),
        }
    }

    /// The workspace `named` (an input's [`WORKSPACE_FIELD`]), else the
    /// default one. A named workspace must be an absolute path: a daemon's
    /// current directory means nothing to its clients.
    pub fn open_named(&self, named: Option<&str>) -> Result<Workspace, WorkspaceError> {
        self.open_in(named, None)
    }

    /// The workspace `named` (an input's [`WORKSPACE_FIELD`]), else the
    /// connection's `client_root`, else the default one. Both must be
    /// absolute paths: a daemon's current directory means nothing to its
    /// clients.
    pub fn open_in(
        &self,
        named: Option<&str>,
        client_root: Option<&Path>,
    ) -> Result<Workspace, WorkspaceError> {
        let path = match (named, client_root) {
            (Some(path), _) => Path::new(path),
            (None, Some(root)) => root,
            (None, None) => return self.open(),
        };
        if !path.is_absolute() {
            return Err(WorkspaceError::NotAbsolute(path.to_path_buf()));
        }
        Workspace::open(path)
    }

    /// [`open_in`](Self::open_in) with the [`WORKSPACE_FIELD`] of a raw
    /// input (what the policy sees).
    pub fn open_for(
        &self,
        input: &Value,
        client_root: Option<&Path>,
    ) -> Result<Workspace, WorkspaceError> {
        self.open_in(
            input.get(WORKSPACE_FIELD).and_then(Value::as_str),
            client_root,
        )
    }
}
