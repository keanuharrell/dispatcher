//! An `Arc<dyn Backend>` for commands that invoke actions (ARCHITECTURE.md
//! §2b, "Embedded mode"): the daemon over its socket, or a [`Host`] in this
//! process. Behaviour is identical either way. The choice is the kernel's
//! ([`windlass_cli::backend`]); the embedded host is Dispatcher's.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use dispatcher_core::EnvSecretStore;
use dispatcher_core::action::Dispatcher;
use dispatcher_host::{ApprovalMode, Host, SecretStoreChoice};
use dispatcher_protocol::Backend;
use windlass_protocol::{BuildInfo, InitializeResult, Outcome};

pub use windlass_cli::backend::{BackendKind, BackendMode, BusyDaemon, EmbeddedReason};

use crate::daemon_spawn::{SpawnOptions, app};

/// Selects the secret store of an embedded host, and of a daemon started by
/// `dispatch daemon run` (including auto-started ones, which inherit the
/// environment): `keychain` (the default: the OS keychain, then
/// `DISPATCHER_SECRET_*`), `env` (only `DISPATCHER_SECRET_*`, never touching
/// the keychain; for CI and tests) or `memory` (an empty in-process store;
/// tests of `secret.set`).
pub const SECRETS_ENV: &str = "DISPATCHER_SECRETS";

/// A backend and what it is.
#[derive(Clone)]
pub struct OpenedBackend {
    pub backend: Arc<dyn Backend>,
    pub kind: BackendKind,
}

impl fmt::Debug for OpenedBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenedBackend")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// A daemon connection that sends this shell's `DISPATCHER_SECRET_*`
/// variables with every invocation (the kernel's
/// [`ForwardSecretEnv`](windlass_cli::backend::ForwardSecretEnv)), so they
/// win over the daemon's own environment and a secret resolves exactly as
/// it would in-process (ARCHITECTURE.md §5, "Secret environment variables").
pub type ForwardSecretEnv<B> = windlass_cli::backend::ForwardSecretEnv<B>;

/// Wraps `inner` so it forwards this process's `DISPATCHER_SECRET_*`
/// variables.
pub fn forward_secret_env<B>(inner: B) -> ForwardSecretEnv<B> {
    ForwardSecretEnv::new(inner, EnvSecretStore::PREFIX)
}

/// A backend in `mode`. Must be called inside a tokio runtime (the remote
/// client spawns its connection tasks on it).
///
/// - Embedded: [`embedded_host`], with its own runtime.
/// - Daemon: [`connect_or_start`](crate::daemon_spawn::connect_or_start) on
///   `socket`.
/// - Auto: embedded if `$CI` is set; else
///   [`connect`](crate::daemon_spawn::connect) on `socket`, falling back to
///   embedded if nothing answers.
///
/// A daemon of another build goes through
/// [`check_build`](crate::daemon_spawn::check_build): restarted when
/// outdated and idle; when outdated and busy, Auto runs embedded and Daemon
/// keeps it; a newer daemon is kept. Each case prints one line on stderr
/// ([`outcome_message`]).
///
/// Remote connections are already initialized as the `cli` caller. The
/// choice is logged at info level (`-v`).
pub async fn open_backend(
    mode: BackendMode,
    socket: &Path,
    spawn: &SpawnOptions,
) -> anyhow::Result<OpenedBackend> {
    open_backend_with(mode, socket, spawn, ApprovalMode::default()).await
}

/// [`open_backend`], with `approvals` as the embedded host's approval mode.
/// `dispatch agent --no-daemon` passes [`ApprovalMode::Interactive`] when it
/// can prompt on the terminal, so it answers its agent's approvals itself.
pub async fn open_backend_with(
    mode: BackendMode,
    socket: &Path,
    spawn: &SpawnOptions,
    approvals: ApprovalMode,
) -> anyhow::Result<OpenedBackend> {
    open_backend_full(mode, socket, spawn, approvals, BusyDaemon::default()).await
}

/// [`open_backend_with`], choosing what Auto mode does with an outdated but
/// busy daemon.
pub async fn open_backend_full(
    mode: BackendMode,
    socket: &Path,
    spawn: &SpawnOptions,
    approvals: ApprovalMode,
    busy: BusyDaemon,
) -> anyhow::Result<OpenedBackend> {
    let opened =
        windlass_cli::backend::open_backend::<Dispatcher>(app(), mode, socket, spawn, busy, || {
            let host: windlass_cli::backend::DynBackend<_> =
                Arc::new(embedded_host_with(approvals)?);
            Ok(host)
        })
        .await?;
    Ok(OpenedBackend {
        backend: Arc::new(opened.backend),
        kind: opened.kind,
    })
}

/// The one stderr line for what
/// [`check_build`](crate::daemon_spawn::check_build) found, if any. `init`
/// is the connection it returned (the new daemon after a restart);
/// `bypassed` says whether a busy daemon is bypassed (the command runs
/// in-process) or kept.
pub fn outcome_message(
    outcome: &Outcome,
    init: &InitializeResult,
    local: &BuildInfo,
    bypassed: bool,
) -> Option<String> {
    windlass_cli::backend::outcome_message(app(), outcome, init, local, bypassed)
}

/// The in-process host: the default one, except for the secret store
/// ([`secrets_from_env`]).
pub fn embedded_host() -> anyhow::Result<Host> {
    embedded_host_with(ApprovalMode::default())
}

/// [`embedded_host`] with an approval mode.
pub fn embedded_host_with(approvals: ApprovalMode) -> anyhow::Result<Host> {
    let mut builder = Host::builder().approvals(approvals);
    if let Some(path) = dispatcher_host::known_workspaces_path() {
        builder = builder.known_workspaces_file(path);
    }
    if let Some(choice) = secrets_from_env()? {
        builder = builder.secrets(choice);
    }
    if let (Some(exe), Ok(socket)) = (
        native_host_exe(),
        dispatcher_protocol::DISPATCHER.default_socket_path(),
    ) {
        builder = builder.native_host(exe, socket);
    }
    Ok(builder.build()?)
}

/// This `dispatch`, as a path that survives upgrades: what a
/// native-messaging host installed by `browser.host.install` runs.
pub fn native_host_exe() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(crate::stable_exe::stabilize(
        &exe.canonicalize().unwrap_or(exe),
    ))
}

/// The secret store `$DISPATCHER_SECRETS` asks for: `None` for the default
/// chain (`keychain`, empty or unset), `env` for `DISPATCHER_SECRET_*` only,
/// `memory` for an empty in-process store (tests of the write path). Both
/// keep the process away from the OS keychain.
pub fn secrets_from_env() -> anyhow::Result<Option<SecretStoreChoice>> {
    match std::env::var(SECRETS_ENV).as_deref() {
        Ok("env") => Ok(Some(SecretStoreChoice::Custom(Arc::new(
            EnvSecretStore::new(),
        )))),
        Ok("memory") => Ok(Some(SecretStoreChoice::Memory)),
        Ok("keychain") | Ok("") | Err(_) => Ok(None),
        Ok(other) => {
            anyhow::bail!("{SECRETS_ENV} must be `keychain`, `env` or `memory`, not {other:?}")
        }
    }
}
