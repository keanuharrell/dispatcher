//! Replacing a daemon started by another build (ARCHITECTURE.md §2b,
//! "Upgrades"). The CLI and the app call [`replace_if_outdated`] right after
//! the handshake; spawning the binary stays their business, as with
//! [`connect_or_spawn`](crate::connect_or_spawn).

use std::io;
use std::path::Path;
use std::time::Duration;

use crate::backend::WireEvent;
use crate::build_info::{BuildInfo, Freshness, freshness};
use crate::client::{Client, ClientError, connect_or_spawn_with};
use crate::wire::{ClientInfo, InitializeResult, ServerInfo};

/// A connection after [`replace_if_outdated`].
#[derive(Debug)]
pub struct Checked<E> {
    pub client: Client<E>,
    pub init: InitializeResult,
    pub outcome: Outcome,
}

/// What [`replace_if_outdated`] found and did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The daemon is this build; the original connection.
    Current,
    /// The daemon was outdated and idle: it exited, a new one started and
    /// this is a connection to it. `was` is the old daemon.
    Restarted { was: ServerInfo },
    /// The daemon is outdated but in use, so it was left alone; the
    /// original connection. `busy` says why (`"1 running job"`, ...).
    Busy { busy: Vec<String> },
    /// The daemon is [`Freshness::Newer`] or [`Freshness::Unordered`]: never
    /// replaced; the original connection.
    NotOlder(Freshness),
}

/// Checks the daemon behind `client` (already initialized, `init`) against
/// `local`, and replaces it if it is outdated and idle:
/// `daemon.shutdown_if_idle`, wait until it has let go of `socket`, `spawn`
/// the local build, connect and initialize as `info`. Each wait is bounded by
/// `timeout`.
pub async fn replace_if_outdated<E: WireEvent>(
    client: Client<E>,
    init: InitializeResult,
    socket: &Path,
    local: &BuildInfo,
    info: ClientInfo,
    spawn: impl FnOnce() -> io::Result<()>,
    timeout: Duration,
) -> Result<Checked<E>, ClientError> {
    let unchanged = |client, init, outcome| {
        Ok(Checked {
            client,
            init,
            outcome,
        })
    };
    match freshness(local, &init.server) {
        Freshness::Current => return unchanged(client, init, Outcome::Current),
        f @ (Freshness::Newer | Freshness::Unordered) => {
            return unchanged(client, init, Outcome::NotOlder(f));
        }
        Freshness::Outdated => {}
    }
    let idle = client.shutdown_if_idle().await?;
    if !idle.shutdown {
        let busy = idle.busy;
        return unchanged(client, init, Outcome::Busy { busy });
    }
    drop(client);
    wait_released::<E>(socket, timeout).await?;
    let client = connect_or_spawn_with(socket, spawn, timeout).await?;
    let new_init = client.initialize(info).await?;
    Ok(Checked {
        client,
        init: new_init,
        outcome: Outcome::Restarted { was: init.server },
    })
}

/// Waits until no daemon serves `socket`: the file is gone (a daemon removes
/// it as its last step before releasing its lock), or nothing listens on it
/// any more (a daemon that died).
async fn wait_released<E: WireEvent>(socket: &Path, timeout: Duration) -> Result<(), ClientError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if std::fs::symlink_metadata(socket).is_err() {
            return Ok(());
        }
        if let Err(ClientError::Connect { source, .. }) = Client::<E>::connect(socket).await
            && source.kind() == io::ErrorKind::ConnectionRefused
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(ClientError::NotStopped(timeout));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
