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
//!
//! The list itself is the kernel's [`KnownRoots`] (file format, matching,
//! refusing agents); this module adds Quarry's words and its [`Workspace`]
//! type. The kernel reads the files earlier builds wrote as they are.

use std::io;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use windlass_core::action::Caller;
use windlass_core::known_roots::{AddRootError, KnownRoots, UnknownRoot};

use crate::workspace::Workspace;

/// One approved workspace (the output of `workspace.add`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnownWorkspace {
    /// The `id` in its `quarry.toml`.
    pub id: String,
    /// Its canonical root directory.
    pub root: String,
}

/// The canonical form of `root`, as entries store it.
pub fn canonical_root(root: &Path) -> io::Result<String> {
    Ok(windlass_core::known_roots::canonical_root(root)?
        .display()
        .to_string())
}

/// The list, in a file (re-read on every call) or (tests) in memory.
#[derive(Debug, Default)]
pub struct KnownWorkspaces {
    roots: KnownRoots,
}

impl KnownWorkspaces {
    /// The list kept in `file` (created on the first add).
    pub fn file(file: impl Into<PathBuf>) -> Self {
        Self {
            roots: KnownRoots::file(file),
        }
    }

    /// A list kept in memory only (tests, and nowhere to store one).
    pub fn memory() -> Self {
        Self {
            roots: KnownRoots::memory(),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.roots.path()
    }

    /// The kernel's list.
    pub fn roots(&self) -> &KnownRoots {
        &self.roots
    }

    /// Every entry. An unreadable or invalid file counts as empty, so
    /// agents are refused rather than let through.
    pub fn list(&self) -> Vec<KnownWorkspace> {
        self.roots
            .list()
            .into_iter()
            .map(|e| KnownWorkspace {
                id: e.id,
                root: e.root.display().to_string(),
            })
            .collect()
    }

    /// Approves `workspace` for agents (replacing an entry for the same
    /// location). Unchecked: callers make sure the user asked
    /// ([`add_for`](Self::add_for) checks).
    pub fn add(&self, workspace: &Workspace) -> io::Result<KnownWorkspace> {
        let root = windlass_core::known_roots::canonical_root(workspace.root())?;
        let id = &workspace.manifest().id;
        self.roots.record(&root, id)?;
        Ok(KnownWorkspace {
            id: id.clone(),
            root: root.display().to_string(),
        })
    }

    /// [`add`](Self::add), if `caller` is one of the user's own clients.
    pub fn add_for(
        &self,
        caller: &Caller,
        workspace: &Workspace,
    ) -> Result<KnownWorkspace, AddRootError> {
        let added = self
            .roots
            .add(caller, workspace.root(), &workspace.manifest().id)?;
        Ok(KnownWorkspace {
            id: added.id,
            root: added.root.display().to_string(),
        })
    }

    /// `Ok` if agents may use `workspace`: an entry has its location and
    /// its id. Otherwise the message for the agent, saying how the user can
    /// approve it.
    pub fn check(&self, workspace: &Workspace) -> Result<(), String> {
        let root = windlass_core::known_roots::canonical_root(workspace.root())
            .unwrap_or_else(|_| workspace.root().to_path_buf());
        let shown = root.display();
        let how = format!(
            "Ask the user to run `quarry workspace add {shown}` in their own terminal if they \
             want agents to use it."
        );
        match self.roots.check(&root, &workspace.manifest().id) {
            Ok(()) => Ok(()),
            Err(UnknownRoot::IdChanged { .. }) => Err(format!(
                "the quarry.toml in {shown} is not the one the user approved for agents (its id \
                 changed). {how}"
            )),
            Err(UnknownRoot::NotApproved) => Err(format!(
                "{shown} is not a workspace the user has approved for agents. {how}"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::fs;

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

    /// The file earlier builds wrote (`{"id", "root"}` entries, a trailing
    /// newline) still approves its workspaces.
    #[test]
    fn reads_the_files_earlier_builds_wrote() {
        let tmp = tempfile::tempdir().unwrap();
        let a = Workspace::init(&tmp.path().join("a"), None).unwrap();
        let root = canonical_root(a.root()).unwrap();
        let path = tmp.path().join("workspaces.json");
        let old = serde_json::json!({
            "workspaces": [{ "id": a.manifest().id, "root": root }]
        });
        fs::write(&path, serde_json::to_string_pretty(&old).unwrap() + "\n").unwrap();
        let known = KnownWorkspaces::file(&path);
        known.check(&a).unwrap();
        assert_eq!(known.list()[0].root, root);
    }

    #[test]
    fn only_the_user_adds() {
        let tmp = tempfile::tempdir().unwrap();
        let a = Workspace::init(&tmp.path().join("a"), None).unwrap();
        let known = KnownWorkspaces::memory();
        let agent = Caller::Mcp { client: "m".into() };
        assert!(matches!(
            known.add_for(&agent, &a),
            Err(AddRootError::NotTheUser)
        ));
        let user = Caller::Cli { client: "c".into() };
        known.add_for(&user, &a).unwrap();
        known.check(&a).unwrap();
    }
}
