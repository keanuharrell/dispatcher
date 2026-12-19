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
pub mod audit;
pub mod classify;
pub mod engine;
pub mod policy;
pub mod product;
pub mod schema;
pub mod secrets;
pub mod state;
pub mod workspace;

use std::sync::Arc;

use windlass_core::action::{AuditRecord, AuditSink, RegistryError};
use windlass_core::secrets::SecretStore;

pub use classify::{Classification, StatementKind, classify};
pub use policy::{DbTarget, QuarryPolicy};
pub use product::{ApprovalBroker, DomainEvent, Quarry, QuarryEvent, Registry, RegistryBuilder};
pub use state::WorkspaceHandle;
pub use workspace::{Connection, ConnectionFile, Engine, Workspace, WorkspaceError};

/// Registers every Quarry action and the services they use. The policy is
/// the caller's to install ([`build`] installs [`QuarryPolicy`]).
pub fn register(
    builder: &mut RegistryBuilder,
    workspace: WorkspaceHandle,
    secrets: Arc<dyn SecretStore>,
) -> Result<(), RegistryError> {
    builder.insert_service(workspace);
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
        .register(WorkspaceInit)?;
    Ok(())
}

/// What [`build`] needs.
pub struct Options {
    pub workspace: WorkspaceHandle,
    pub secrets: Arc<dyn SecretStore>,
    /// Where invocations are recorded; `None`: nowhere.
    pub audit: Option<Arc<dyn AuditSink>>,
}

/// The assembled registry: Quarry's actions, [`QuarryPolicy`] and the audit
/// sink. No approval broker: an `ask` fails with `approval_required` (the
/// spike has no daemon to wait in).
pub fn build(options: Options) -> Result<Arc<Registry>, RegistryError> {
    let handle = Arc::new(options.workspace.clone());
    let mut builder = Registry::builder().policy(QuarryPolicy::new(handle));
    if let Some(audit) = options.audit {
        builder = builder.audit(SharedAudit(audit));
    }
    register(&mut builder, options.workspace, options.secrets)?;
    Ok(builder.build())
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("workspace", &self.workspace)
            .field("secrets", &self.secrets)
            .field("audit", &self.audit.is_some())
            .finish()
    }
}

/// `RegistryBuilder::audit` takes the sink by value; this shares one.
struct SharedAudit(Arc<dyn AuditSink>);

impl AuditSink for SharedAudit {
    fn record(&self, record: &AuditRecord) {
        self.0.record(record);
    }
}
