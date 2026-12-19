//! Quarry (codename): a database client whose every capability is an
//! action, usable by people, the CLI and coding agents through the same
//! registry, approval policy and audit log.
//!
//! A spike of the Windlass plan (`docs/plans/windlass.md`): the kernel's
//! second product, built only on `windlass-core` (its own [`Product`],
//! [`Quarry`]), to find where the kernel is still HTTP- or
//! Dispatcher-shaped (`docs/plans/quarry-friction.md`).
//!
//! [`Product`]: windlass_core::Product

pub mod actions;
pub mod approvals;
pub mod audit;
pub mod classify;
pub mod engine;
pub mod known;
pub mod policy;
pub mod product;
pub mod schema;
pub mod secrets;
pub mod state;
pub mod workspace;

use std::path::PathBuf;
use std::sync::Arc;

use windlass_core::action::{AuditSink, RegistryError};
use windlass_core::secrets::SecretStore;

pub use classify::{Classification, StatementKind, classify};
pub use known::KnownWorkspaces;
pub use policy::{CallTarget, DbTarget, QuarryPolicy, QuarryRule};
pub use product::{ApprovalBroker, DomainEvent, Quarry, QuarryEvent, Registry, RegistryBuilder};
pub use state::{WORKSPACE_ACTIONS, WORKSPACE_FIELD, WorkspaceHandle};
pub use workspace::{Connection, ConnectionFile, Engine, Workspace, WorkspaceError};

/// Registers every Quarry action and the services they use. The policy is
/// the caller's to install ([`build`] installs [`QuarryPolicy`]).
pub fn register(
    builder: &mut RegistryBuilder,
    workspace: WorkspaceHandle,
    secrets: Arc<dyn SecretStore>,
    known: Arc<KnownWorkspaces>,
) -> Result<(), RegistryError> {
    builder.insert_service(workspace);
    builder.insert_service_arc(known);
    builder.insert_service::<Arc<dyn SecretStore>>(secrets);
    use actions::*;
    builder
        .register(ConnectionList)?
        .register(ConnectionTest)?
        .register(SchemaDescribe)?
        .register(QueryRun)?
        .register(QueryExplain)?
        .register(QueryList)?
        .register(QuerySave)?
        .register(ConnectionAdd)?
        .register(SecretSet)?
        .register(SecretDelete)?
        .register(WorkspaceInit)?
        .register(WorkspaceAdd)?;
    builder
        .register(approvals::ListApprovals)?
        .register(approvals::RespondApproval)?
        .register(approvals::ListGrants)?
        .register(approvals::RevokeGrant)?;
    policy::actions::register(builder)?;
    Ok(())
}

/// What [`build`] needs.
pub struct Options {
    pub workspace: WorkspaceHandle,
    pub secrets: Arc<dyn SecretStore>,
    /// The workspaces the user approved for agents ([`known`]).
    pub known: Arc<KnownWorkspaces>,
    /// The user's policy file (`policy.toml`), whose rules apply before the
    /// built-in ones; `None`: the built-in rules only.
    pub policy_file: Option<PathBuf>,
    /// Where invocations are recorded; `None`: nowhere.
    pub audit: Option<Arc<dyn AuditSink>>,
    /// Where an `ask` waits for the user: the daemon's interactive broker.
    /// `None` (embedded): an `ask` fails at once with `approval_required`.
    pub approvals: Option<ApprovalBroker>,
}

/// The assembled registry: Quarry's actions, [`QuarryPolicy`], the audit
/// sink and, in the daemon, the approval broker.
pub fn build(options: Options) -> Result<Arc<Registry>, RegistryError> {
    let policy = match options.policy_file {
        Some(path) => QuarryPolicy::with_file(path),
        None => QuarryPolicy::new(),
    };
    let mut builder = Registry::builder().policy(policy);
    if let Some(audit) = options.audit {
        builder = builder.shared_audit(audit);
    }
    if let Some(broker) = options.approvals {
        builder = builder.approvals(broker);
    }
    register(
        &mut builder,
        options.workspace,
        options.secrets,
        options.known,
    )?;
    Ok(builder.build())
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("workspace", &self.workspace)
            .field("secrets", &self.secrets)
            .field("known", &self.known.path())
            .field("policy_file", &self.policy_file)
            .field("audit", &self.audit.is_some())
            .field("approvals", &self.approvals.is_some())
            .finish()
    }
}
