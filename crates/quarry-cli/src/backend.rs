//! Where a command's actions run: the daemon over its socket, or a
//! registry in this process. Behavior is the same either way, except that
//! only the daemon can wait for an approval.
//!
//! The kernel's CLI wiring (`windlass-cli`) with Quarry's [`CliApp`]:
//!
//! - Auto (default): embedded when `$CI` is set (and no agent runs us);
//!   else the daemon if one answers on the socket, else embedded. Never
//!   starts a daemon: a one-shot command must not leave a background
//!   process behind.
//! - `--daemon`: the daemon, started if needed.
//! - `--no-daemon`: embedded.
//!
//! A daemon of another build is replaced when it is outdated and idle;
//! outdated and busy, Auto runs embedded. The daemon connection names the
//! workspace as its client root, and forwards `QUARRY_SECRET_*`
//! ([`ForwardSecretEnv`]); when a coding agent runs `quarry`, the backend
//! is an [`AgentCliBackend`] (the "waiting for approval" notice, exit 3
//! when nobody can answer).
//!
//! [`windlass_cli::backend::open_backend`] would do all of this, but its
//! handshake can't carry a client root (docs/plans/quarry-friction.md,
//! F30): [`open`] is the same steps with one.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};

use anyhow::Context;
use quarry_core::{Options, Quarry, QuarryEvent, Registry, WorkspaceHandle};
use quarry_daemon::QUARRY;
use windlass_cli::CliApp;
use windlass_cli::agent_backend::AgentCliBackend;
use windlass_cli::backend::{
    BackendKind, BackendMode, DynBackend, EmbeddedReason, ForwardSecretEnv, OpenedBackend, ci,
    outcome_message,
};
use windlass_cli::spawn::{Connected, SpawnOptions, check_build, connect_or_start_as, local_build};
use windlass_core::action::AuditSink;
use windlass_core::file_audit::FileAudit;
use windlass_protocol::{Client, ClientError, ClientInfo, Outcome, RegistryBackend};

use crate::secrets;

/// Where the audit log goes, instead of `<state dir>/quarry/audit.jsonl`.
pub const AUDIT_ENV: &str = "QUARRY_AUDIT_LOG";

static APP: LazyLock<CliApp> =
    LazyLock::new(|| CliApp::new(QUARRY, "quarry", env!("CARGO_PKG_VERSION")));

/// Quarry's CLI, as the kernel's CLI helpers see it.
pub fn app() -> &'static CliApp {
    &APP
}

/// The audit log: `$QUARRY_AUDIT_LOG`, else `<state dir>/quarry/audit.jsonl`.
pub fn audit_path() -> Option<PathBuf> {
    std::env::var_os(AUDIT_ENV)
        .map(PathBuf::from)
        .or_else(|| QUARRY.audit_path())
}

/// This process's audit log, opened on first use.
static AUDIT: OnceLock<Option<Arc<FileAudit>>> = OnceLock::new();

/// The audit sink both the CLI and the daemon use (`None` without a state
/// directory, or when the log can't be opened).
pub fn audit_sink() -> Option<Arc<dyn AuditSink>> {
    let audit = AUDIT.get_or_init(|| {
        let path = audit_path()?;
        match quarry_core::audit::file_audit(&path) {
            Ok(audit) => Some(Arc::new(audit)),
            Err(e) => {
                eprintln!("quarry: cannot open the audit log {}: {e}", path.display());
                None
            }
        }
    });
    audit.clone().map(|a| a as Arc<dyn AuditSink>)
}

/// Waits until every audit record is written: the log is written on a
/// background thread that exiting the process would cut short.
pub fn flush_audit() {
    if let Some(Some(audit)) = AUDIT.get() {
        audit.flush();
    }
}

/// The in-process registry, on the workspace `root` (if one was found).
/// No approval broker: an `ask` fails with `approval_required`.
pub fn embedded_registry(root: Option<&Path>) -> anyhow::Result<Arc<Registry>> {
    quarry_core::build(Options {
        workspace: root.map_or_else(WorkspaceHandle::none, WorkspaceHandle::new),
        secrets: secrets::secret_store(),
        known: quarry_daemon::known_workspaces(),
        policy_file: quarry_daemon::policy_path(),
        audit: audit_sink(),
        approvals: None,
    })
    .context("internal error: cannot build Quarry's registry")
}

/// Who the CLI is in `initialize` ([`CliApp::client_info`]), naming the
/// workspace `root` as its client root.
pub fn client_info(root: Option<&Path>) -> ClientInfo {
    app().client_info().with_root(root.map(Path::to_path_buf))
}

/// A backend in `mode`, on the workspace `root`. Inside a tokio runtime.
pub async fn open(
    mode: BackendMode,
    socket: &Path,
    root: Option<&Path>,
    verbose: u8,
) -> anyhow::Result<OpenedBackend<QuarryEvent>> {
    let app = app();
    let spawn = SpawnOptions {
        verbose,
        ..SpawnOptions::default()
    };
    let info = client_info(root);
    let connected = match mode {
        BackendMode::Embedded => Err(EmbeddedReason::Requested),
        // Cursor's agent terminals set `CI=1`: an agent still prefers the
        // user's daemon, where its approvals can be answered.
        BackendMode::Auto if ci() && app.detected().is_none() => Err(EmbeddedReason::Ci),
        BackendMode::Auto => auto(socket, &spawn, info).await,
        BackendMode::Daemon => {
            let connected = connect_or_start_as(app, socket, &spawn, info).await?;
            report(&connected, false);
            Ok(connected)
        }
    };
    let opened = match connected {
        Err(reason) => {
            let registry = embedded_registry(root)?;
            OpenedBackend {
                backend: Arc::new(RegistryBackend::tokio(registry)) as DynBackend<QuarryEvent>,
                kind: BackendKind::Embedded(reason),
            }
        }
        Ok(connected) => OpenedBackend {
            kind: BackendKind::Daemon {
                pid: connected.init.server.pid,
                started: connected.spawned.is_some(),
            },
            backend: Arc::new(ForwardSecretEnv::new(
                connected.client,
                &QUARRY.secret_env_prefix(),
            )),
        },
    };
    tracing::info!(socket = %socket.display(), "backend: {}", opened.kind);
    Ok(match app.detected() {
        Some(agent) => OpenedBackend {
            backend: Arc::new(AgentCliBackend::<Quarry>::new(
                app.clone(),
                opened.backend,
                agent.caller(),
                !opened.kind.is_daemon(),
            )),
            kind: opened.kind,
        },
        None => opened,
    })
}

/// Auto mode: the daemon if one answers (replaced when outdated and idle),
/// else why not.
async fn auto(
    socket: &Path,
    spawn: &SpawnOptions,
    info: ClientInfo,
) -> Result<Connected<QuarryEvent>, EmbeddedReason> {
    let client = match Client::connect(socket).await {
        Ok(client) => client,
        Err(ClientError::Connect { .. }) => return Err(EmbeddedReason::NoDaemon),
        Err(error) => {
            tracing::warn!(%error, "cannot reach the daemon; running embedded");
            return Err(EmbeddedReason::NoDaemon);
        }
    };
    let init = match client.initialize(info.clone()).await {
        Ok(init) => init,
        Err(error) => {
            tracing::warn!(%error, socket = %socket.display(), "the daemon socket answered but the handshake failed; running embedded");
            return Err(EmbeddedReason::NoDaemon);
        }
    };
    match check_build(app(), client, init, socket, spawn, info).await {
        Ok(connected) => {
            let bypass = matches!(connected.outcome, Outcome::Busy { .. });
            report(&connected, bypass);
            if bypass {
                Err(EmbeddedReason::OutdatedDaemon)
            } else {
                Ok(connected)
            }
        }
        // The old daemon may be gone already: carry on without one rather
        // than fail the command.
        Err(error) => {
            eprintln!("warning: {error:#}; running this command in-process");
            Err(EmbeddedReason::NoDaemon)
        }
    }
}

/// One stderr line for an upgrade or a mismatch, if any.
pub fn report(connected: &Connected<QuarryEvent>, bypassed: bool) {
    let app = app();
    if let Some(message) = outcome_message(
        app,
        &connected.outcome,
        &connected.init,
        &local_build(app),
        bypassed,
    ) {
        eprintln!("{message}");
    }
}
