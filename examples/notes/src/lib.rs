//! Notes: a tiny local-first notes app on the Windlass kernel, the worked
//! example of `docs/plans/windlass.md` (W2-E). See `README.md` for the
//! walkthrough.
//!
//! - [`NOTES`] and [`Notes`]: who the app is, to the daemon, the CLI and
//!   MCP ([`AppIdentity`]), and to the registry ([`Product`]).
//! - [`workspace`]: `notes.toml` and `notes/*.md` on disk.
//! - [`actions`]: `note.*` and `workspace.init`, the app's only behaviour.
//! - [`policy`]: who may run what without asking, as rule data.
//! - [`registry`]: everything assembled; the CLI, the daemon and the tests
//!   all start here.
//! - [`mcp`]: what `notes mcp` serves (tool groups, instructions).
//!
//! The CLI (`main.rs`) adds the note commands to the kernel's standard
//! ones; the daemon, MCP and approvals are the kernel's.

pub mod actions;
pub mod mcp;
pub mod policy;
pub mod workspace;

use std::path::PathBuf;
use std::sync::Arc;

use windlass_core::Product;
use windlass_core::action::{ApprovalBroker, AuditSink, RegistryError, register_approval_actions};
use windlass_core::known_roots::KnownRoots;
use windlass_core::policy::register_policy_actions;
use windlass_protocol::AppIdentity;

use crate::workspace::{Workspace, WorkspaceError};

/// The app's names and paths: socket `notes.sock` in the `notes`
/// directory, `NOTES_*` variables, keychain service and MCP server `notes`.
pub const NOTES: AppIdentity =
    AppIdentity::new("notes", "Notes", "NOTES", env!("CARGO_PKG_VERSION"))
        .with_socket_file("notes.sock");

/// The product marker the registry and broker are generic over.
#[derive(Debug)]
pub enum Notes {}

impl Product for Notes {
    // No events of its own: the kernel's (actions, jobs, approvals).
    type Event = windlass_core::events::Event;
    // "nobody can answer approvals here: ask the user to run `notes daemon
    // start` and `notes approvals watch`", and the like.
    windlass_core::cli_product_texts!(program: "notes", env_prefix: "NOTES");
}

pub type Registry = windlass_core::action::Registry<Notes>;
pub type Event = windlass_core::events::Event;

/// Where calls that name no workspace go: the one around the CLI's
/// current directory (in-process), or none (the daemon serves them all).
#[derive(Debug, Clone, Default)]
pub struct NotesHome {
    pub default: Option<PathBuf>,
}

impl NotesHome {
    /// The workspace `named` (an absolute path), else the default one.
    pub fn open(&self, named: Option<&str>) -> Result<Workspace, WorkspaceError> {
        match named.map(PathBuf::from).or_else(|| self.default.clone()) {
            Some(root) if root.is_absolute() => Workspace::open(&root),
            Some(root) => Err(WorkspaceError::Invalid(
                root,
                "the workspace must be an absolute path".into(),
            )),
            None => Err(WorkspaceError::NotFound(
                std::env::current_dir().unwrap_or_default(),
            )),
        }
    }
}

/// What [`registry`] is built from.
pub struct Options {
    /// The workspace of calls that name none.
    pub home: NotesHome,
    /// The workspaces the user approved for agents.
    pub known: Arc<KnownRoots>,
    /// The user's own rules (`policy.toml`), checked before the built-in ones.
    pub policy_file: Option<PathBuf>,
    pub audit: Option<Arc<dyn AuditSink>>,
    /// Interactive in the daemon; `no_responder` in-process (an agent's
    /// "ask" is denied at once, with how to start the daemon).
    pub broker: ApprovalBroker<Notes>,
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("home", &self.home)
            .field("policy_file", &self.policy_file)
            .finish_non_exhaustive()
    }
}

/// The app: its actions, policy (and `policy.rules`, `policy.test`),
/// audit and approvals.
pub fn registry(options: Options) -> Result<Arc<Registry>, RegistryError> {
    let mut builder = Registry::builder()
        .policy(policy::policy(options.policy_file))
        .approvals(options.broker)
        .service(options.home);
    builder.insert_service_arc(options.known);
    if let Some(audit) = options.audit {
        builder = builder.shared_audit(audit);
    }
    actions::register(&mut builder)?;
    register_approval_actions(&mut builder)?;
    register_policy_actions::<_, policy::NoteRule>(&mut builder)?;
    Ok(builder.build())
}

/// The approved workspaces (`$NOTES_KNOWN_ROOTS`, else
/// `<config dir>/notes/known-roots.json`), re-read on every call so the
/// daemon sees what `notes init` added.
pub fn known_roots() -> Arc<KnownRoots> {
    Arc::new(
        NOTES
            .known_roots_path()
            .map_or_else(KnownRoots::memory, KnownRoots::file),
    )
}
