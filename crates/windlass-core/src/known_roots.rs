//! [`KnownRoots`]: the roots (workspaces) the user has approved, as
//! `(canonical root, id)` pairs in a file the user owns, outside every
//! root.
//!
//! One daemon serves every root of the user, and a root's id is just a
//! string in a file inside it: a copy of a root elsewhere (same id, so the
//! same keychain secrets), or a root an agent wrote itself, would otherwise
//! look like the real one. So agents and MCP clients may only use a root
//! whose location *and* id match an entry ([`KnownRoots::check`],
//! [`KnownRoots::check_caller`] for policies), and only the user's own
//! clients add entries ([`KnownRoots::add`]).
//!
//! The file is JSON, `{"workspaces": [{"root": "...", "id": "..."}]}`,
//! sorted by root. [`KnownRoots::file`] re-reads it on every call, so a
//! daemon sees what the user's CLI added; [`KnownRoots::cached_file`] reads
//! it once and keeps this process's view, writing through. Every write
//! holds an OS lock on `<file>.lock` and keeps what other processes wrote
//! since, so concurrent writers never lose an entry.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

use crate::action::Caller;

/// One approved root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownRoot {
    /// The canonical root directory.
    pub root: PathBuf,
    /// The id the root had when it was approved.
    pub id: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct KnownFile {
    #[serde(default)]
    workspaces: Vec<KnownRoot>,
}

/// Why [`KnownRoots::check`] refused a root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownRoot {
    /// No entry for this location.
    NotApproved,
    /// An entry for this location, with another id: the root's id file
    /// was replaced since the user approved it.
    IdChanged { approved: String },
}

/// Why [`KnownRoots::add`] refused.
#[derive(Debug, thiserror::Error)]
pub enum AddRootError {
    /// Only the user's own clients may approve roots.
    #[error("only the user can approve a root for agents")]
    NotTheUser,
    #[error("cannot update the list of approved roots: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// In memory only.
    Memory,
    /// The file, read now; this process's view after that.
    Cached,
    /// The file, read on every call.
    Reread,
}

/// The user's approved roots (see the module docs). A registry service.
pub struct KnownRoots {
    path: Option<PathBuf>,
    mode: Mode,
    /// Root → id: the whole list in `Memory` and `Cached` mode.
    roots: Mutex<BTreeMap<PathBuf, String>>,
}

impl fmt::Debug for KnownRoots {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KnownRoots")
            .field("path", &self.path)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl Default for KnownRoots {
    fn default() -> Self {
        Self::memory()
    }
}

/// The canonical form of `root`, as entries store it.
pub fn canonical_root(root: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(root)
}

fn read_file(path: &Path) -> BTreeMap<PathBuf, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<KnownFile>(&t).ok())
        .map(|f| f.workspaces.into_iter().map(|e| (e.root, e.id)).collect())
        .unwrap_or_default()
}

fn write_file(path: &Path, roots: &BTreeMap<PathBuf, String>) -> io::Result<()> {
    let file = KnownFile {
        workspaces: roots
            .iter()
            .map(|(root, id)| KnownRoot {
                root: root.clone(),
                id: id.clone(),
            })
            .collect(),
    };
    let text = serde_json::to_string_pretty(&file).map_err(io::Error::other)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Write then rename, so a reader never sees half a file. The
    // temporary name is this writer's own: two writers sharing one would
    // rename each other's file away (ENOENT).
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let n = WRITES.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.{}.{n}.tmp", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Holds `<path>.lock` (an OS file lock) for one read-modify-write of the
/// file, so concurrent writers (the daemon, several CLI processes) don't
/// lose each other's entries.
fn lock_file(path: &Path) -> io::Result<std::fs::File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("json.lock"))?;
    file.lock()?;
    Ok(file)
}

impl KnownRoots {
    /// A list in memory only (tests, or nowhere to store one).
    pub fn memory() -> Self {
        Self {
            path: None,
            mode: Mode::Memory,
            roots: Mutex::default(),
        }
    }

    /// The list in `path`, re-read on every call, so several processes
    /// (the daemon, the CLI) share it. An unreadable or invalid file counts
    /// as empty: agents are refused rather than let through.
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
            mode: Mode::Reread,
            roots: Mutex::default(),
        }
    }

    /// The list in `path`, read now (a missing or unreadable file starts
    /// empty) and kept in memory; changes are written through.
    pub fn cached_file(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let roots = read_file(&path);
        Self {
            path: Some(path),
            mode: Mode::Cached,
            roots: Mutex::new(roots),
        }
    }

    /// The file, if the list has one.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<PathBuf, String>> {
        // Each critical section is one map operation.
        self.roots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn snapshot(&self) -> BTreeMap<PathBuf, String> {
        match (self.mode, &self.path) {
            (Mode::Reread, Some(path)) => read_file(path),
            _ => self.lock().clone(),
        }
    }

    /// Every entry, sorted by root.
    pub fn list(&self) -> Vec<KnownRoot> {
        self.snapshot()
            .into_iter()
            .map(|(root, id)| KnownRoot { root, id })
            .collect()
    }

    /// Records `root` (canonical) with `id`, replacing an entry for the
    /// same root, and returns whether anything changed. Unchecked: the
    /// caller made sure the user asked ([`add`](Self::add) checks).
    pub fn record(&self, root: &Path, id: &str) -> io::Result<bool> {
        match (self.mode, &self.path) {
            (Mode::Reread, Some(path)) => {
                // Released when dropped, after the rename.
                let _lock = lock_file(path)?;
                let mut roots = read_file(path);
                if roots.insert(root.to_owned(), id.to_owned()).as_deref() == Some(id) {
                    return Ok(false);
                }
                write_file(path, &roots)?;
                Ok(true)
            }
            (_, path) => {
                let snapshot = {
                    let mut roots = self.lock();
                    if roots.insert(root.to_owned(), id.to_owned()).as_deref() == Some(id) {
                        return Ok(false);
                    }
                    roots.clone()
                };
                if let Some(path) = path {
                    // The same lock as `Reread` mode, and what other
                    // processes added since this one read the file is kept:
                    // this process's view wins for its own entries.
                    let _lock = lock_file(path)?;
                    let mut merged = read_file(path);
                    merged.extend(snapshot);
                    write_file(path, &merged)?;
                }
                Ok(true)
            }
        }
    }

    /// Approves `root` (made canonical here) with `id` for agents, if
    /// `caller` is one of the user's own clients.
    pub fn add(&self, caller: &Caller, root: &Path, id: &str) -> Result<KnownRoot, AddRootError> {
        if caller.is_agent() {
            return Err(AddRootError::NotTheUser);
        }
        let root = canonical_root(root)?;
        self.record(&root, id)?;
        Ok(KnownRoot {
            root,
            id: id.to_owned(),
        })
    }

    /// Whether `root` is approved with `id`.
    pub fn is_known(&self, root: &Path, id: &str) -> bool {
        self.snapshot().get(root).is_some_and(|known| known == id)
    }

    /// Another approved root with `id`, if any.
    pub fn other_root_with(&self, root: &Path, id: &str) -> Option<PathBuf> {
        self.snapshot()
            .into_iter()
            .find(|(r, i)| r.as_path() != root && i == id)
            .map(|(r, _)| r)
    }

    /// `Ok` if `root` (canonical) is approved with `id`.
    pub fn check(&self, root: &Path, id: &str) -> Result<(), UnknownRoot> {
        match self.snapshot().get(root) {
            Some(known) if known == id => Ok(()),
            Some(known) => Err(UnknownRoot::IdChanged {
                approved: known.clone(),
            }),
            None => Err(UnknownRoot::NotApproved),
        }
    }

    /// The policy helper: the user's own clients may use any root; an
    /// agent or MCP client only an approved one. `Err` is the denial for
    /// the agent: what is wrong, then `how` (how the user can approve the
    /// root, e.g. "Ask the user to run `notes workspace add <root>`.").
    pub fn check_caller(
        &self,
        caller: &Caller,
        root: &Path,
        id: &str,
        how: &str,
    ) -> Result<(), String> {
        if caller.acts_for_user() {
            return Ok(());
        }
        let shown = root.display();
        match self.check(root, id) {
            Ok(()) => Ok(()),
            Err(UnknownRoot::IdChanged { .. }) => Err(format!(
                "{shown} is not the root the user approved for agents (its id changed). {how}"
            )),
            Err(UnknownRoot::NotApproved) => Err(format!(
                "{shown} is not a root the user has approved for agents. {how}"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn user() -> Caller {
        Caller::Cli { client: "c".into() }
    }

    /// Several writers at once (the daemon and CLI processes share the
    /// file), in a directory that doesn't exist yet: every add lands.
    #[test]
    fn concurrent_adds_under_a_missing_directory_all_land() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("missing/dir/known-roots.json");
        let roots: Vec<PathBuf> = (0..16)
            .map(|i| {
                let root = tmp.path().join(format!("r{i}"));
                std::fs::create_dir_all(&root).unwrap();
                root
            })
            .collect();
        std::thread::scope(|scope| {
            for (i, root) in roots.iter().enumerate() {
                let file = file.clone();
                scope.spawn(move || {
                    // One list per writer, as in separate processes.
                    KnownRoots::file(file)
                        .add(&user(), root, &format!("id{i}"))
                        .unwrap();
                });
            }
        });
        assert_eq!(KnownRoots::file(&file).list().len(), roots.len());
    }

    /// Two processes each keep their own cached view; neither write loses
    /// the other's entry, and each keeps only its own view in memory.
    #[test]
    fn cached_writers_keep_each_others_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("cfg/known.json");
        let first = KnownRoots::cached_file(&file);
        let second = KnownRoots::cached_file(&file);
        assert!(first.record(Path::new("/a"), "id-a").unwrap());
        assert!(second.record(Path::new("/b"), "id-b").unwrap());
        assert!(!first.is_known(Path::new("/b"), "id-b"), "its own view");
        let fresh = KnownRoots::cached_file(&file);
        assert!(fresh.is_known(Path::new("/a"), "id-a"));
        assert!(fresh.is_known(Path::new("/b"), "id-b"));
        // Many writers at once, as separate processes would be.
        std::thread::scope(|scope| {
            for i in 0..16 {
                let file = file.clone();
                scope.spawn(move || {
                    KnownRoots::cached_file(file)
                        .record(Path::new(&format!("/r{i}")), &format!("id{i}"))
                        .unwrap();
                });
            }
        });
        assert_eq!(KnownRoots::file(&file).list().len(), 18);
    }

    fn agent() -> Caller {
        Caller::Mcp { client: "m".into() }
    }

    #[test]
    fn cached_records_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known.json");
        let known = KnownRoots::cached_file(&path);
        assert!(known.record(Path::new("/a"), "id-1").unwrap());
        assert!(!known.record(Path::new("/a"), "id-1").unwrap());
        assert!(known.is_known(Path::new("/a"), "id-1"));
        assert!(!known.is_known(Path::new("/a"), "id-2"));
        assert_eq!(
            known.other_root_with(Path::new("/b"), "id-1"),
            Some(PathBuf::from("/a"))
        );
        assert_eq!(known.other_root_with(Path::new("/a"), "id-1"), None);
        let again = KnownRoots::cached_file(&path);
        assert!(again.is_known(Path::new("/a"), "id-1"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"workspaces\": [\n    {\n      \"root\": \"/a\",\n      \"id\": \"id-1\"\n    }\n  ]\n}"
        );
    }

    #[test]
    fn a_shared_file_is_reread() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg/known.json");
        let daemon = KnownRoots::file(&path);
        let cli = KnownRoots::file(&path);
        let root = dir.path().join("w");
        std::fs::create_dir_all(&root).unwrap();
        let added = cli.add(&user(), &root, "w-1").unwrap();
        assert!(daemon.is_known(&added.root, "w-1"));
        // A broken file approves nothing.
        std::fs::write(&path, "{").unwrap();
        assert!(daemon.list().is_empty());
    }

    #[test]
    fn only_the_user_adds_and_agents_need_a_match() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("w");
        std::fs::create_dir_all(&root).unwrap();
        let known = KnownRoots::memory();
        assert!(matches!(
            known.add(&agent(), &root, "w-1"),
            Err(AddRootError::NotTheUser)
        ));
        let root = known.add(&user(), &root, "w-1").unwrap().root;
        let how = "Ask the user.";
        assert!(known.check_caller(&agent(), &root, "w-1", how).is_ok());
        assert!(
            known
                .check_caller(&agent(), &root, "other", how)
                .unwrap_err()
                .contains("its id changed")
        );
        let elsewhere = dir.path().join("copy");
        assert!(
            known
                .check_caller(&agent(), &elsewhere, "w-1", how)
                .unwrap_err()
                .ends_with("is not a root the user has approved for agents. Ask the user.")
        );
        assert!(known.check_caller(&user(), &elsewhere, "x", how).is_ok());
    }
}
