//! An `Arc<dyn Backend>` for commands that invoke actions (ARCHITECTURE.md
//! §2b, "Embedded mode"): the daemon over its socket, or a [`Host`] in this
//! process. Behaviour is identical either way.

use std::path::Path;
use std::sync::Arc;

use dispatcher_host::Host;
use dispatcher_protocol::Backend;

use crate::daemon_spawn::{SpawnOptions, connect_or_start};

/// Where actions run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendMode {
    /// Embedded when `$CI` is set, otherwise the daemon (started if needed).
    #[default]
    Auto,
    /// The daemon, started if needed.
    Daemon,
    /// In this process (`--no-daemon`).
    Embedded,
}

impl BackendMode {
    /// [`Auto`](Self::Auto) resolved against the environment.
    pub fn resolve(self) -> Self {
        match self {
            Self::Auto if std::env::var_os("CI").is_some_and(|v| !v.is_empty()) => Self::Embedded,
            Self::Auto => Self::Daemon,
            other => other,
        }
    }
}

/// A backend in `mode`. Must be called inside a tokio runtime (the remote
/// client spawns its connection tasks on it).
///
/// - Embedded: a default [`Host`] with its own runtime.
/// - Daemon: [`connect_or_start`] on `socket`; the connection is already
///   initialized as the `cli` caller.
pub async fn open_backend(
    mode: BackendMode,
    socket: &Path,
    spawn: &SpawnOptions,
) -> anyhow::Result<Arc<dyn Backend>> {
    match mode.resolve() {
        BackendMode::Embedded => Ok(Arc::new(Host::new()?)),
        _ => Ok(Arc::new(connect_or_start(socket, spawn).await?.client)),
    }
}
