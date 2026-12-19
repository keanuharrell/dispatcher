//! The per-user daemon (`notes daemon run`), on `windlass-daemon`: lock,
//! socket, idle exit, upgrades and job cleanup are the kernel's. The app
//! only says what it serves.

use std::sync::Arc;
use std::time::Duration;

use windlass_core::action::ApprovalBroker;
use windlass_daemon::{DaemonApp, DaemonConfig};
use windlass_protocol::{Backend, RegistryBackend};

use crate::backend::DynBackend;
use crate::{Event, Notes, NotesHome, Options, Registry};

struct NotesDaemon {
    registry: Arc<Registry>,
    backend: DynBackend,
}

impl DaemonApp for NotesDaemon {
    type Product = Notes;
    type Error = std::convert::Infallible;

    fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    fn backend(&self) -> Arc<dyn Backend<Event = Event>> {
        Arc::clone(&self.backend)
    }
}

/// Runs the daemon on a new runtime until it is told to stop.
pub fn run_blocking(
    config: DaemonConfig,
    audit: Option<Arc<dyn windlass_core::action::AuditSink>>,
) -> anyhow::Result<()> {
    let registry = crate::registry(Options {
        // Every call names its workspace.
        home: NotesHome::default(),
        known: crate::known_roots(),
        policy_file: crate::policy_path(),
        audit,
        // Agents' asks wait for `notes approvals watch`.
        broker: ApprovalBroker::interactive(),
    })?;
    let runtime = windlass_daemon::runtime(&config.identity)?;
    let result = runtime.block_on(async {
        // The backend's job spawner needs the runtime it is built in.
        let backend: DynBackend = Arc::new(RegistryBackend::tokio(Arc::clone(&registry)));
        windlass_daemon::run(config, NotesDaemon { registry, backend }).await
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    Ok(result?)
}
