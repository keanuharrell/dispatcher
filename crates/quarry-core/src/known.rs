//! Known workspaces: the workspaces the user has approved for agents, as
//! `(id, canonical root)` pairs in a file the user owns (outside every
//! workspace: `<config dir>/quarry/workspaces.json`).
//!
//! An agent or MCP call may only touch a workspace whose `quarry.toml` id
//! *and* location match an entry. That closes two holes:
//!
//! - an agent can't point Quarry at a workspace it wrote itself (say, a
//!   connection to the production database without the `prod` tag);
//! - a copy of a user's `quarry.toml` elsewhere (same id, so the same
//!   keychain passwords) is a different location, so it unlocks nothing.
//!
//! Only the user's own clients add entries: `workspace.init` (`quarry init`)
//! and `workspace.add` (`quarry workspace add`), which the policy denies to
//! agents. The file is re-read on every check, so a daemon sees what the
//! CLI added.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::workspace::Workspace;

/// One approved workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnownWorkspace {
    /// The `id` in its `quarry.toml`.
    pub id: String,
    /// Its canonical root directory.
    pub root: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct KnownFile {
    #[serde(default)]
    workspaces: Vec<KnownWorkspace>,
}

/// The list, in a file or (tests) in memory.
#[derive(Debug)]
pub struct KnownWorkspaces {
    file: Option<PathBuf>,
    memory: Mutex<Vec<KnownWorkspace>>,
}

/// The canonical form of `root`, as entries store it.
pub fn canonical_root(root: &Path) -> io::Result<String> {
    Ok(fs::canonicalize(root)?.display().to_string())
}

impl KnownWorkspaces {
    /// The list kept in `file` (created on the first add).
    pub fn file(file: impl Into<PathBuf>) -> Self {
        Self {
            file: Some(file.into()),
            memory: Mutex::default(),
        }
    }

    /// A list kept in memory only (tests, and nowhere to store one).
    pub fn memory() -> Self {
        Self {
            file: None,
            memory: Mutex::default(),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// Every entry. An unreadable or invalid file counts as empty, so
    /// agents are refused rather than let through.
    pub fn list(&self) -> Vec<KnownWorkspace> {
        match &self.file {
            None => self
                .memory
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            Some(path) => fs::read_to_string(path)
                .ok()
                .and_then(|text| serde_json::from_str::<KnownFile>(&text).ok())
                .map(|f| f.workspaces)
                .unwrap_or_default(),
        }
    }

    /// Approves `workspace` for agents (replacing an entry for the same
    /// location). The user's clients only: callers check.
    pub fn add(&self, workspace: &Workspace) -> io::Result<KnownWorkspace> {
        let entry = KnownWorkspace {
            id: workspace.manifest().id.clone(),
            root: canonical_root(workspace.root())?,
        };
        let mut list = self.list();
        list.retain(|e| e.root != entry.root);
        list.push(entry.clone());
        match &self.file {
            None => *self.memory.lock().unwrap_or_else(PoisonError::into_inner) = list,
            Some(path) => {
                if let Some(dir) = path.parent() {
                    fs::create_dir_all(dir)?;
                }
                let text = serde_json::to_string_pretty(&KnownFile { workspaces: list })
                    .map_err(io::Error::other)?;
                // Write then rename, so a reader never sees half a file.
                let tmp = path.with_extension("json.tmp");
                fs::write(&tmp, text + "\n")?;
                fs::rename(&tmp, path)?;
            }
        }
        Ok(entry)
    }

    /// `Ok` if agents may use `workspace`: an entry has its location and
    /// its id. Otherwise the message for the agent, saying how the user can
    /// approve it.
    pub fn check(&self, workspace: &Workspace) -> Result<(), String> {
        let root = canonical_root(workspace.root())
            .unwrap_or_else(|_| workspace.root().display().to_string());
        let id = &workspace.manifest().id;
        let list = self.list();
        let how = format!(
            "Ask the user to run `quarry workspace add {root}` in their own terminal if they \
             want agents to use it."
        );
        match list.iter().find(|e| e.root == root) {
            Some(entry) if &entry.id == id => Ok(()),
            Some(_) => Err(format!(
                "the quarry.toml in {root} is not the one the user approved for agents (its id \
                 changed). {how}"
            )),
            None => Err(format!(
                "{root} is not a workspace the user has approved for agents. {how}"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn id_and_location_must_both_match() {
        let tmp = tempfile::tempdir().unwrap();
        let a = Workspace::init(&tmp.path().join("a"), None).unwrap();
        let known = KnownWorkspaces::file(tmp.path().join("cfg/workspaces.json"));
        assert!(
            known
                .check(&a)
                .unwrap_err()
                .contains("quarry workspace add")
        );
        known.add(&a).unwrap();
        known.check(&a).unwrap();

        // A copy of its quarry.toml elsewhere: same id, other place.
        let copy = tmp.path().join("copy");
        fs::create_dir_all(&copy).unwrap();
        fs::copy(a.root().join("quarry.toml"), copy.join("quarry.toml")).unwrap();
        let copy = Workspace::open(&copy).unwrap();
        assert_eq!(copy.manifest().id, a.manifest().id);
        assert!(known.check(&copy).is_err());

        // Another quarry.toml in the approved place: other id.
        fs::remove_file(a.root().join("quarry.toml")).unwrap();
        let b = Workspace::init(a.root(), None).unwrap();
        assert!(known.check(&b).unwrap_err().contains("id changed"));

        // A broken file approves nothing.
        fs::write(tmp.path().join("cfg/workspaces.json"), "{").unwrap();
        assert!(known.list().is_empty());
    }
}
