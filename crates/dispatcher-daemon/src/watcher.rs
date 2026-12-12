//! The file watcher: turns edits made outside Dispatcher (an editor, a
//! `git pull`) into reloads and events (ARCHITECTURE.md §2b).
//!
//! - Every open workspace root is watched recursively. New workspaces are
//!   picked up on their `WorkspaceOpened` event, and a once-a-second
//!   reconcile catches anything missed and unwatches closed workspaces.
//! - Raw events are batched for [`DaemonConfig::debounce`](crate::DaemonConfig)
//!   from the first event, then applied on the blocking pool (reloads are
//!   synchronous file I/O under the workspace's write lock).
//! - A changed `.toml` is reloaded with `Workspace::reload_file`. An event is
//!   emitted only if the reload changed what is loaded (the request's
//!   revision, the environment or the manifest). So the daemon's own saves,
//!   which already updated memory and emitted their event, produce nothing.
//! - `.dispatcher/` and `.git/` are ignored, and so are the temp files of
//!   atomic writes (`.<name>.tmp-*`) and non-toml files. A path without an
//!   extension under `requests/` or `environments/` (a directory created,
//!   removed or renamed) reloads every file under it.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use dispatcher_core::action::CancellationToken;
use dispatcher_core::events::Event;
use dispatcher_core::state::{WorkspaceHandle, Workspaces};
use dispatcher_core::workspace::{ENVIRONMENTS_DIR, LOCAL_DIR, MANIFEST_FILE, REQUESTS_DIR};
use dispatcher_core::{FOLDER_FILE, RequestId};
use dispatcher_host::Host;
use notify::{EventKind, RecursiveMode, Watcher};
use tokio::sync::{broadcast, mpsc};
use tokio::time::{Instant, MissedTickBehavior};

/// How often the watched set is reconciled with the open workspaces.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(1);

/// Watches every open workspace until `stop` is cancelled.
pub(crate) async fn watch(host: Host, debounce: Duration, stop: CancellationToken) {
    let (tx, mut raw) = mpsc::unbounded_channel();
    let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        // Fails only once the watcher task is gone.
        let _ = tx.send(res);
    });
    let mut watcher = match watcher {
        Ok(w) => w,
        Err(e) => {
            tracing::error!(error = %e, "cannot start the file watcher; external edits won't be picked up");
            return;
        }
    };
    let mut state = Watched::default();
    let mut bus = host.subscribe();
    state.reconcile(&host, &mut watcher);
    let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut pending = BTreeSet::new();
    let mut deadline: Option<Instant> = None;

    loop {
        let flush = async {
            match deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = stop.cancelled() => break,
            event = bus.recv() => match event {
                Ok(Event::WorkspaceOpened { .. }) | Err(broadcast::error::RecvError::Lagged(_)) => {
                    state.reconcile(&host, &mut watcher);
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = tick.tick() => state.reconcile(&host, &mut watcher),
            Some(res) = raw.recv() => match res {
                Ok(event) => {
                    if matches!(event.kind, EventKind::Access(_)) {
                        continue;
                    }
                    pending.extend(event.paths);
                    deadline.get_or_insert_with(|| Instant::now() + debounce);
                }
                Err(e) => tracing::warn!(error = %e, "file watcher error"),
            },
            () = flush => {
                deadline = None;
                let batch = std::mem::take(&mut pending);
                let handles: Vec<WorkspaceHandle> = state.handles.values().cloned().collect();
                let host = host.clone();
                let applied =
                    tokio::task::spawn_blocking(move || apply(&host, &handles, &batch)).await;
                if let Err(e) = applied {
                    tracing::error!(error = %e, "applying file changes panicked");
                }
            }
        }
    }
    tracing::debug!("file watcher stopped");
}

/// The roots being watched.
#[derive(Default)]
struct Watched {
    handles: BTreeMap<PathBuf, WorkspaceHandle>,
    /// Roots that couldn't be watched, so the error is logged once.
    failed: BTreeSet<PathBuf>,
}

impl Watched {
    fn reconcile(&mut self, host: &Host, watcher: &mut impl Watcher) {
        let open = host
            .registry()
            .services()
            .get::<Workspaces>()
            .map(|w| w.list())
            .unwrap_or_default();
        let open: BTreeMap<PathBuf, WorkspaceHandle> = open
            .into_iter()
            .map(|h| (h.root().to_path_buf(), h))
            .collect();
        self.handles.retain(|root, _| {
            let keep = open.contains_key(root);
            if !keep {
                let _ = watcher.unwatch(root);
                tracing::info!(root = %root.display(), "stopped watching closed workspace");
            }
            keep
        });
        self.failed.retain(|root| open.contains_key(root));
        for (root, handle) in open {
            if let Some(existing) = self.handles.get_mut(&root) {
                // Closed and reopened between two reconciles.
                if !existing.ptr_eq(&handle) {
                    *existing = handle;
                }
                continue;
            }
            match watcher.watch(&root, RecursiveMode::Recursive) {
                Ok(()) => {
                    tracing::info!(root = %root.display(), "watching workspace");
                    self.failed.remove(&root);
                    self.handles.insert(root, handle);
                }
                Err(e) => {
                    if self.failed.insert(root.clone()) {
                        tracing::warn!(root = %root.display(), error = %e, "cannot watch workspace");
                    }
                }
            }
        }
    }
}

/// Reloads what changed among `paths` and emits the resulting events.
fn apply(host: &Host, handles: &[WorkspaceHandle], paths: &BTreeSet<PathBuf>) {
    for path in paths {
        let Some((handle, rel)) = locate(handles, path) else {
            continue;
        };
        if ignored(&rel) {
            continue;
        }
        let events = if rel.extension() == Some(OsStr::new("toml")) {
            reload(&handle, &rel).into_iter().collect()
        } else if rel.extension().is_none()
            && (rel.starts_with(REQUESTS_DIR) || rel.starts_with(ENVIRONMENTS_DIR))
        {
            rescan(&handle, &rel, path)
        } else {
            Vec::new()
        };
        for event in events {
            tracing::debug!(?event, "file change");
            host.events().emit(event);
        }
    }
}

/// The workspace containing `path` (the innermost, should roots nest) and
/// the path relative to its root.
fn locate(handles: &[WorkspaceHandle], path: &Path) -> Option<(WorkspaceHandle, PathBuf)> {
    let find = |path: &Path| {
        handles
            .iter()
            .filter_map(|h| Some((h, path.strip_prefix(h.root()).ok()?)))
            .max_by_key(|(h, _)| h.root().as_os_str().len())
            .map(|(h, rel)| (h.clone(), rel.to_path_buf()))
    };
    if let Some(found) = find(path) {
        return Some(found);
    }
    // Roots are canonical; an event path may not be (e.g. /var vs
    // /private/var on macOS). The file itself may be gone, so canonicalize
    // its parent.
    let parent = std::fs::canonicalize(path.parent()?).ok()?;
    find(&parent.join(path.file_name()?))
}

/// Paths the watcher never reloads: local and VCS directories, and atomic
/// write temp files.
fn ignored(rel: &Path) -> bool {
    let hidden_dir = rel.components().any(|c| {
        matches!(c, Component::Normal(s) if s == OsStr::new(LOCAL_DIR) || s == OsStr::new(".git"))
    });
    let temp = rel
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|n| n.starts_with('.') && n.contains(".tmp-"));
    hidden_dir || temp || rel.as_os_str().is_empty()
}

/// What a workspace-relative `.toml` path is.
enum FileKind {
    Manifest,
    Environment(String),
    Request(RequestId),
    /// A folder.toml: the folder's path under `requests/` (`""` for the top).
    Folder(String),
    Other,
}

fn classify(rel: &Path) -> FileKind {
    if rel == Path::new(MANIFEST_FILE) {
        return FileKind::Manifest;
    }
    if rel.extension() != Some(OsStr::new("toml")) {
        return FileKind::Other;
    }
    if rel.parent() == Some(Path::new(ENVIRONMENTS_DIR))
        && let Some(stem) = rel.file_stem().and_then(OsStr::to_str)
    {
        return FileKind::Environment(stem.to_owned());
    }
    if let Ok(sub) = rel.strip_prefix(REQUESTS_DIR) {
        if sub.file_name() == Some(OsStr::new(FOLDER_FILE)) {
            let segments: Option<Vec<&str>> = sub
                .parent()
                .map_or(Some(Vec::new()), |p| p.iter().map(OsStr::to_str).collect());
            if let Some(segments) = segments {
                return FileKind::Folder(segments.join("/"));
            }
        } else if let Ok(id) = RequestId::from_path(sub) {
            return FileKind::Request(id);
        }
    }
    FileKind::Other
}

/// Reloads one file; returns the event to emit if what's loaded changed.
fn reload(handle: &WorkspaceHandle, rel: &Path) -> Option<Event> {
    let kind = classify(rel);
    if matches!(kind, FileKind::Other) {
        return None;
    }
    let mut ws = handle.write();
    let changed = match &kind {
        FileKind::Request(id) => {
            let before = ws.request(id).map(|(_, rev)| rev);
            reload_file(&mut ws, rel)?;
            before != ws.request(id).map(|(_, rev)| rev)
        }
        FileKind::Environment(key) => {
            let before = ws.environment(key).cloned();
            reload_file(&mut ws, rel)?;
            before.as_ref() != ws.environment(key)
        }
        FileKind::Manifest => {
            let before = ws.manifest().clone();
            reload_file(&mut ws, rel)?;
            before != *ws.manifest()
        }
        FileKind::Folder(path) => {
            let before = ws.folder(path).cloned();
            reload_file(&mut ws, rel)?;
            before.as_ref() != ws.folder(path)
        }
        FileKind::Other => false,
    };
    drop(ws);
    if !changed {
        return None;
    }
    let workspace_id = handle.id().to_owned();
    Some(match kind {
        FileKind::Request(id) => Event::RequestChanged {
            workspace_id,
            id: id.to_string(),
        },
        _ => Event::WorkspaceChanged {
            workspace_id,
            path: slash_path(rel),
        },
    })
}

fn reload_file(ws: &mut dispatcher_core::Workspace, rel: &Path) -> Option<()> {
    match ws.reload_file(rel) {
        Ok(()) => Some(()),
        Err(e) => {
            tracing::warn!(path = %rel.display(), error = %e, "cannot reload file");
            None
        }
    }
}

/// A directory under `requests/` or `environments/` appeared, vanished or
/// moved: reloads every file that was loaded from it or is in it now.
fn rescan(handle: &WorkspaceHandle, rel: &Path, abs: &Path) -> Vec<Event> {
    let mut files = BTreeSet::new();
    {
        let ws = handle.read();
        files.extend(
            ws.requests()
                .map(|(id, _)| id.to_workspace_path())
                .filter(|p| p.starts_with(rel)),
        );
        files.extend(
            ws.environments()
                .map(|(key, _)| Path::new(ENVIRONMENTS_DIR).join(format!("{key}.toml")))
                .filter(|p| p.starts_with(rel)),
        );
        files.extend(
            ws.folders()
                .map(|(path, _)| Path::new(REQUESTS_DIR).join(path).join(FOLDER_FILE))
                .filter(|p| p.starts_with(rel)),
        );
    }
    let mut stack = vec![abs.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            } else if path.extension() == Some(OsStr::new("toml"))
                && let Ok(sub) = path.strip_prefix(abs)
            {
                files.insert(rel.join(sub));
            }
        }
    }
    files
        .iter()
        .filter(|f| !ignored(f))
        .filter_map(|f| reload(handle, f))
        .collect()
}

/// `rel` with `/` separators, for events.
fn slash_path(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_local_vcs_and_temp_files() {
        assert!(ignored(Path::new(".dispatcher/local.toml")));
        assert!(ignored(Path::new(".git/config")));
        assert!(ignored(Path::new("requests/.health.toml.tmp-12-34")));
        assert!(!ignored(Path::new("requests/health.toml")));
        assert!(!ignored(Path::new("dispatcher.toml")));
    }

    #[test]
    fn classifies_workspace_files() {
        assert!(matches!(
            classify(Path::new("dispatcher.toml")),
            FileKind::Manifest
        ));
        assert!(matches!(
            classify(Path::new("environments/dev.toml")),
            FileKind::Environment(k) if k == "dev"
        ));
        assert!(matches!(
            classify(Path::new("requests/users/create-user.toml")),
            FileKind::Request(id) if id.to_string() == "users/create-user"
        ));
        assert!(matches!(
            classify(Path::new("requests/users/folder.toml")),
            FileKind::Folder(p) if p == "users"
        ));
        assert!(matches!(
            classify(Path::new("requests/folder.toml")),
            FileKind::Folder(p) if p.is_empty()
        ));
        assert!(matches!(classify(Path::new("notes.md")), FileKind::Other));
    }
}
