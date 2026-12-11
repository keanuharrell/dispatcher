//! Error types for the workspace model and file format.

use std::path::PathBuf;

use crate::id::RequestId;
use crate::workspace::{Diagnostic, Revision};

/// Errors from a [`WorkspaceStore`](crate::WorkspaceStore).
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The file or directory doesn't exist.
    #[error("not found: {}", .0.display())]
    NotFound(PathBuf),
    /// The path is absolute or escapes the workspace root.
    #[error("invalid workspace path: {}", .0.display())]
    InvalidPath(PathBuf),
    /// Any other I/O failure.
    #[error("I/O error on {}: {source}", path.display())]
    Io {
        /// Path relative to the workspace root.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
}

/// A [`RequestId`] string that doesn't follow the id rules.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid request id {id:?}: {reason}")]
pub struct RequestIdError {
    /// The rejected input.
    pub id: String,
    /// Why it was rejected.
    pub reason: &'static str,
}

/// A string that isn't a valid HTTP method token.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid HTTP method {0:?}: expected a token such as GET or PURGE")]
pub struct MethodError(pub String);

/// Errors from loading or saving a workspace.
#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    /// Reading or writing a file failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// `dispatcher.toml` doesn't exist at the workspace root.
    #[error("no dispatcher.toml at the workspace root")]
    ManifestMissing,
    /// `dispatcher.toml` couldn't be parsed.
    #[error("invalid dispatcher.toml: {0}")]
    InvalidManifest(Diagnostic),
    /// `dispatcher.toml` declares a file-format version this build can't read.
    #[error(
        "dispatcher.toml has format = {found}, but this version of Dispatcher only reads format {supported}"
    )]
    UnsupportedFormat {
        /// The `format` value in the file.
        found: i64,
        /// The format this build reads and writes.
        supported: u32,
    },
    /// `Workspace::init` was called where `dispatcher.toml` already exists.
    #[error("a workspace already exists here (dispatcher.toml found)")]
    AlreadyInitialized,
    /// An invalid request id.
    #[error(transparent)]
    InvalidRequestId(#[from] RequestIdError),
    /// No request with this id exists.
    #[error("request not found: {0}")]
    RequestNotFound(RequestId),
    /// The file changed on disk since the caller read it.
    #[error("request {id} changed on disk since it was read")]
    Conflict {
        /// The request that was being saved or deleted.
        id: RequestId,
        /// The revision of the file currently on disk; `None` if it was deleted.
        current: Option<Revision>,
    },
    /// A value couldn't be serialized to TOML.
    #[error("could not serialize {what} to TOML: {message}")]
    Serialize {
        /// What was being serialized.
        what: String,
        /// The serializer's message.
        message: String,
    },
}
