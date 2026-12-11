//! An `Arc<dyn Backend>` for commands that invoke actions (ARCHITECTURE.md
//! §2b, "Embedded mode"): the daemon over its socket, or a [`Host`] in this
//! process. Behaviour is identical either way.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use dispatcher_core::EnvSecretStore;
use dispatcher_host::{ApprovalMode, Host, SecretStoreChoice};
use dispatcher_protocol::Backend;

use crate::daemon_spawn::{SpawnOptions, connect, connect_or_start};

/// Selects the secret store of an embedded host, and of a daemon started by
/// `dispatch daemon run` (including auto-started ones, which inherit the
/// environment): `keychain` (the default: the OS keychain, then
/// `DISPATCHER_SECRET_*`), `env` (only `DISPATCHER_SECRET_*`, never touching
/// the keychain; for CI and tests) or `memory` (an empty in-process store;
/// tests of `secret.set`).
pub const SECRETS_ENV: &str = "DISPATCHER_SECRETS";

/// Where actions run (`--daemon`, `--no-daemon`, or neither).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendMode {
    /// Embedded when `$CI` is set. Otherwise the daemon if one answers on
    /// the socket (so the app sees CLI sends live), else embedded. Never
    /// starts a daemon: a one-shot command must not leave a background
    /// process behind.
    #[default]
    Auto,
    /// The daemon, started if needed (`--daemon`).
    Daemon,
    /// In this process (`--no-daemon`).
    Embedded,
}

impl BackendMode {
    /// The mode chosen by the global flags (clap makes them exclusive).
    pub fn from_flags(daemon: bool, no_daemon: bool) -> Self {
        match (daemon, no_daemon) {
            (true, _) => Self::Daemon,
            (_, true) => Self::Embedded,
            _ => Self::Auto,
        }
    }
}

/// Which backend [`open_backend`] picked, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendKind {
    /// In this process.
    Embedded(EmbeddedReason),
    /// The daemon with this pid; `started` if this call spawned it.
    Daemon { pid: u32, started: bool },
}

impl BackendKind {
    pub fn is_daemon(&self) -> bool {
        matches!(self, Self::Daemon { .. })
    }

    /// `"embedded"` or `"daemon"`, for JSON output.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Embedded(_) => "embedded",
            Self::Daemon { .. } => "daemon",
        }
    }
}

/// Why [`open_backend`] ran actions in-process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddedReason {
    /// `--no-daemon`.
    Requested,
    /// `$CI` is set.
    Ci,
    /// Auto mode and no daemon answered.
    NoDaemon,
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Embedded(EmbeddedReason::Requested) => f.write_str("embedded (--no-daemon)"),
            Self::Embedded(EmbeddedReason::Ci) => f.write_str("embedded ($CI is set)"),
            Self::Embedded(EmbeddedReason::NoDaemon) => {
                f.write_str("embedded (no daemon running; not starting one)")
            }
            Self::Daemon { pid, started: true } => write!(f, "daemon (pid {pid}, just started)"),
            Self::Daemon {
                pid,
                started: false,
            } => write!(f, "daemon (pid {pid})"),
        }
    }
}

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

fn ci() -> bool {
    std::env::var_os("CI").is_some_and(|v| !v.is_empty())
}

/// A backend in `mode`. Must be called inside a tokio runtime (the remote
/// client spawns its connection tasks on it).
///
/// - Embedded: [`embedded_host`], with its own runtime.
/// - Daemon: [`connect_or_start`] on `socket`.
/// - Auto: embedded if `$CI` is set; else [`connect`] on `socket`, falling
///   back to embedded if nothing answers.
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
    let embedded = |reason| -> anyhow::Result<OpenedBackend> {
        Ok(OpenedBackend {
            backend: Arc::new(embedded_host_with(approvals)?),
            kind: BackendKind::Embedded(reason),
        })
    };
    let opened = match mode {
        BackendMode::Embedded => embedded(EmbeddedReason::Requested)?,
        BackendMode::Auto if ci() => embedded(EmbeddedReason::Ci)?,
        BackendMode::Auto => match connect(socket).await {
            Ok(Some((client, init))) => OpenedBackend {
                backend: Arc::new(client),
                kind: BackendKind::Daemon {
                    pid: init.server.pid,
                    started: false,
                },
            },
            Ok(None) => embedded(EmbeddedReason::NoDaemon)?,
            Err(error) => {
                tracing::warn!(%error, socket = %socket.display(), "the daemon socket answered but the handshake failed; running embedded");
                embedded(EmbeddedReason::NoDaemon)?
            }
        },
        BackendMode::Daemon => {
            let connected = connect_or_start(socket, spawn).await?;
            OpenedBackend {
                kind: BackendKind::Daemon {
                    pid: connected.init.server.pid,
                    started: connected.spawned.is_some(),
                },
                backend: Arc::new(connected.client),
            }
        }
    };
    tracing::info!(socket = %socket.display(), "backend: {}", opened.kind);
    Ok(opened)
}

/// The in-process host: the default one, except for the secret store
/// ([`secrets_from_env`]).
pub fn embedded_host() -> anyhow::Result<Host> {
    embedded_host_with(ApprovalMode::default())
}

/// [`embedded_host`] with an approval mode.
pub fn embedded_host_with(approvals: ApprovalMode) -> anyhow::Result<Host> {
    let mut builder = Host::builder().approvals(approvals);
    if let Some(choice) = secrets_from_env()? {
        builder = builder.secrets(choice);
    }
    Ok(builder.build()?)
}

/// [`embedded_host`] that also connects to the external MCP servers in
/// `mcp.toml` (`dispatch mcp inspect` without a daemon). Dropping it stops
/// them.
pub fn embedded_host_with_mcp_clients() -> anyhow::Result<Host> {
    let mut builder = Host::builder().mcp_clients(true);
    if let Some(choice) = secrets_from_env()? {
        builder = builder.secrets(choice);
    }
    Ok(builder.build()?)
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
