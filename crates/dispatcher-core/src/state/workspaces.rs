//! The [`Workspaces`] service: every workspace the daemon has open, keyed by
//! canonical root path (ARCHITECTURE.md §2b).
//!
//! # Locking and blocking I/O
//!
//! Each open workspace sits behind a [`std::sync::RwLock`] in its
//! [`WorkspaceHandle`]. Loading and saving are synchronous file I/O on small
//! files. The host runs action handlers on a thread where blocking is fine
//! (`spawn_blocking` or an equivalent); core only keeps lock hold times short:
//! take the lock, do one load or save, release it. Never hold a guard across
//! an `.await`. The guards are `!Send`, so a `Send` handler future that tried
//! would not compile.
//!
//! `std::sync::RwLock` rather than `parking_lot`: it needs no extra
//! dependency, its guards being `!Send` is exactly the guard rail we want, and
//! contention is low (a handful of clients, short critical sections). Poisoning
//! is recovered from instead of propagated: [`Workspace`] updates its
//! in-memory maps only after a file write succeeded, so a panicking holder
//! leaves it at worst stale, which a reload repairs.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::WorkspaceError;
use crate::store::FsStore;
use crate::workspace::{Workspace, find_root};

/// Identifies an open workspace: its id (the manifest `id`, a UUID) and its
/// canonical root directory.
///
/// The id is short and stable across renames and moves; the root is unique
/// among open workspaces. Two copies of one workspace share an id, so a
/// lookup by id can be ambiguous; a lookup by root never is.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct WorkspaceRef {
    /// The workspace id from `dispatcher.toml`.
    pub id: String,
    /// Canonical absolute path of the directory holding `dispatcher.toml`.
    pub root: PathBuf,
}

impl fmt::Display for WorkspaceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.id, self.root.display())
    }
}

/// Why a workspace couldn't be opened or found.
#[derive(Debug, thiserror::Error)]
pub enum WorkspacesError {
    /// The path given to open doesn't exist or can't be resolved.
    #[error("cannot open {}: {source}", path.display())]
    Path {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// Neither the path nor any parent directory holds a `dispatcher.toml`.
    #[error(
        "no workspace at {}: neither it nor any parent directory contains dispatcher.toml",
        .0.display()
    )]
    NoWorkspace(PathBuf),
    /// The workspace was found but couldn't be loaded.
    #[error("cannot load the workspace at {}: {source}", root.display())]
    Load {
        root: PathBuf,
        #[source]
        source: WorkspaceError,
    },
    /// No selector was given and no workspace is open.
    #[error("no workspace is open; open one with workspace.open")]
    NoneOpen,
    /// No selector was given and several workspaces are open.
    #[error(
        "{} workspaces are open, so `workspace` is required (an id or root path): {}",
        open.len(),
        list(open)
    )]
    Ambiguous { open: Vec<WorkspaceRef> },
    /// The selector is an id shared by several open workspaces (copies of
    /// one workspace).
    #[error(
        "workspace id {id} matches several open workspaces; pass the root path instead: {}",
        list(matches)
    )]
    AmbiguousId {
        id: String,
        matches: Vec<WorkspaceRef>,
    },
    /// The selector matches no open workspace.
    #[error(
        "workspace {selector:?} is not open (open it with workspace.open); open workspaces: {}",
        list(open)
    )]
    NotOpen {
        selector: String,
        open: Vec<WorkspaceRef>,
    },
}

fn list(refs: &[WorkspaceRef]) -> String {
    if refs.is_empty() {
        return "none".to_owned();
    }
    refs.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A shared handle to one open workspace. Clones share the workspace.
#[derive(Clone)]
pub struct WorkspaceHandle {
    inner: Arc<HandleInner>,
}

struct HandleInner {
    reference: WorkspaceRef,
    workspace: RwLock<Workspace>,
}

impl WorkspaceHandle {
    fn new(root: PathBuf, workspace: Workspace) -> Self {
        Self {
            inner: Arc::new(HandleInner {
                reference: WorkspaceRef {
                    id: workspace.manifest().id.clone(),
                    root,
                },
                workspace: RwLock::new(workspace),
            }),
        }
    }

    /// The workspace id, fixed when the workspace was opened.
    pub fn id(&self) -> &str {
        &self.inner.reference.id
    }

    /// The canonical root directory.
    pub fn root(&self) -> &Path {
        &self.inner.reference.root
    }

    /// The id and root.
    pub fn reference(&self) -> &WorkspaceRef {
        &self.inner.reference
    }

    /// Locks the workspace for reading. Keep the guard short-lived and never
    /// hold it across an `.await`.
    pub fn read(&self) -> RwLockReadGuard<'_, Workspace> {
        self.inner
            .workspace
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Locks the workspace for writing (saving, deleting, reloading). Keep the
    /// guard short-lived and never hold it across an `.await`.
    pub fn write(&self) -> RwLockWriteGuard<'_, Workspace> {
        self.inner
            .workspace
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether two handles point at the same open workspace.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl fmt::Debug for WorkspaceHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceHandle")
            .field("id", &self.inner.reference.id)
            .field("root", &self.inner.reference.root)
            .finish_non_exhaustive()
    }
}

/// Registry service: the open workspaces, keyed by canonical root path.
#[derive(Debug, Default)]
pub struct Workspaces {
    open: RwLock<BTreeMap<PathBuf, WorkspaceHandle>>,
}

impl Workspaces {
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the workspace containing `path` (the root or any path inside it;
    /// see [`find_root`]). Opening an already open workspace returns the same
    /// handle.
    pub fn open(&self, path: &Path) -> Result<WorkspaceHandle, WorkspacesError> {
        self.open_tracked(path).map(|(handle, _)| handle)
    }

    /// Like [`open`](Self::open), also returning whether this call opened the
    /// workspace (`false` if it was already open).
    pub fn open_tracked(&self, path: &Path) -> Result<(WorkspaceHandle, bool), WorkspacesError> {
        let canonical = std::fs::canonicalize(path).map_err(|source| WorkspacesError::Path {
            path: path.to_path_buf(),
            source,
        })?;
        let root = find_root(&canonical).ok_or(WorkspacesError::NoWorkspace(canonical))?;
        if let Some(handle) = self.map().get(&root) {
            return Ok((handle.clone(), false));
        }
        // Load without holding the map lock; if another caller won the race,
        // keep theirs so every client shares one handle.
        let workspace =
            Workspace::load(Arc::new(FsStore::new(root.clone()))).map_err(|source| {
                WorkspacesError::Load {
                    root: root.clone(),
                    source,
                }
            })?;
        let mut map = self.map_mut();
        match map.entry(root) {
            Entry::Occupied(entry) => Ok((entry.get().clone(), false)),
            Entry::Vacant(entry) => {
                let handle = WorkspaceHandle::new(entry.key().clone(), workspace);
                entry.insert(handle.clone());
                Ok((handle, true))
            }
        }
    }

    /// The open workspace with this root, if any.
    pub fn get(&self, reference: &WorkspaceRef) -> Option<WorkspaceHandle> {
        self.map().get(&reference.root).cloned()
    }

    /// Every open workspace, sorted by root.
    pub fn list(&self) -> Vec<WorkspaceHandle> {
        self.map().values().cloned().collect()
    }

    /// References to every open workspace, sorted by root.
    pub fn refs(&self) -> Vec<WorkspaceRef> {
        self.map().values().map(|h| h.reference().clone()).collect()
    }

    /// Closes a workspace and returns its handle. Clones of the handle that
    /// are still in use keep working; the workspace just stops being listed.
    pub fn close(&self, reference: &WorkspaceRef) -> Option<WorkspaceHandle> {
        self.map_mut().remove(&reference.root)
    }

    /// Picks the workspace an action targets.
    ///
    /// - `None`: the only open workspace; an error if none or several are open.
    /// - `Some(s)`: the open workspace whose id is `s`, otherwise the one
    ///   whose root is, or contains, the path `s`.
    pub fn resolve(&self, selector: Option<&str>) -> Result<WorkspaceHandle, WorkspacesError> {
        let all = self.list();
        let Some(selector) = selector else {
            return match all.as_slice() {
                [] => Err(WorkspacesError::NoneOpen),
                [only] => Ok(only.clone()),
                _ => Err(WorkspacesError::Ambiguous { open: refs(&all) }),
            };
        };
        let by_id: Vec<&WorkspaceHandle> = all.iter().filter(|h| h.id() == selector).collect();
        match by_id.as_slice() {
            [only] => return Ok((*only).clone()),
            [] => {}
            many => {
                return Err(WorkspacesError::AmbiguousId {
                    id: selector.to_owned(),
                    matches: many.iter().map(|h| h.reference().clone()).collect(),
                });
            }
        }
        let root = std::fs::canonicalize(selector)
            .ok()
            .and_then(|path| find_root(&path));
        root.and_then(|root| all.iter().find(|h| h.root() == root).cloned())
            .ok_or_else(|| WorkspacesError::NotOpen {
                selector: selector.to_owned(),
                open: refs(&all),
            })
    }

    fn map(&self) -> RwLockReadGuard<'_, BTreeMap<PathBuf, WorkspaceHandle>> {
        self.open.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn map_mut(&self) -> RwLockWriteGuard<'_, BTreeMap<PathBuf, WorkspaceHandle>> {
        self.open.write().unwrap_or_else(PoisonError::into_inner)
    }
}

fn refs(handles: &[WorkspaceHandle]) -> Vec<WorkspaceRef> {
    handles.iter().map(|h| h.reference().clone()).collect()
}
