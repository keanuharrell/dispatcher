//! Shared in-memory state the daemon owns on behalf of all its clients
//! (ARCHITECTURE.md §2b): the open [`Workspaces`] and the [`ResponseStore`].
//! Both are registry services, installed by [`crate::actions::register`].

pub mod captures;
pub mod responses;
pub mod workspaces;

pub use captures::{CaptureStore, RunVar};
pub use responses::{DEFAULT_HISTORY_PER_REQUEST, Response, ResponseId, ResponseStore};
pub use workspaces::{WorkspaceHandle, WorkspaceRef, Workspaces, WorkspacesError};
