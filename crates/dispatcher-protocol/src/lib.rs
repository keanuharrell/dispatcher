//! Dispatcher's daemon protocol: the Windlass protocol
//! ([`windlass_protocol`], ARCHITECTURE.md §2b, §15) for Dispatcher.
//!
//! The protocol itself (wire types, server loop, client, build identity,
//! upgrades) lives in `windlass-protocol`. This crate adds Dispatcher's
//! [`AppIdentity`] ([`DISPATCHER`]) and re-exports the rest at the paths
//! Dispatcher's crates have always used, with the generic types fixed to
//! Dispatcher's event type ([`Event`]): [`Backend`], [`Client`],
//! [`EventStream`], [`RegistryBackend`], [`Checked`] and the functions that
//! return them.

mod dispatcher_identity;

use dispatcher_core::events::Event;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::time::Duration;

pub use dispatcher_identity::{DISPATCHER, SOCKET_PATH_ENV};
#[cfg(unix)]
pub use dispatcher_identity::{default_socket_path, serve};
pub use windlass_protocol::wire;
pub use windlass_protocol::{
    AppIdentity, BuildInfo, Capabilities, ClientInfo, ClientKind, DEFAULT_MAX_MESSAGE_BYTES,
    DaemonStatus, Freshness, IdleShutdown, InitializeResult, Lagged, PROTOCOL_VERSION, RpcError,
    SOCKET_FILE, ServerInfo, WireEvent, event_stream, is_retryable, kernel_event,
};
#[cfg(unix)]
pub use windlass_protocol::{
    BusyProbe, ClientConfig, ClientError, MAX_SOCKET_PATH_BYTES, Outcome, ServerConfig,
    ServerStats, prepare_socket_dir, serve_with_config,
};

/// Build identities ([`windlass_protocol::build_info`]), plus Dispatcher's
/// test variables.
pub mod build_info {
    pub use crate::dispatcher_identity::{TEST_BUILD_ID_ENV, TEST_VERSION_ENV};
    pub use windlass_protocol::build_info::*;
}

/// A [`windlass_protocol::Backend`] of Dispatcher's events: what
/// Dispatcher's clients program against. Implemented for every such
/// backend, so implement [`windlass_protocol::Backend`] (with
/// `type Event = Event`) and use `dyn Backend` / `B: Backend` here.
pub trait Backend: windlass_protocol::Backend<Event = Event> {}

impl<T: windlass_protocol::Backend<Event = Event> + ?Sized> Backend for T {}

/// A stream of Dispatcher's events ([`windlass_protocol::EventStream`]).
pub type EventStream = windlass_protocol::EventStream<Event>;

/// The in-process [`Backend`] over Dispatcher's registry.
pub type RegistryBackend = windlass_protocol::RegistryBackend<dispatcher_core::action::Dispatcher>;

/// A connection to Dispatcher's daemon ([`windlass_protocol::Client`]).
#[cfg(unix)]
pub type Client = windlass_protocol::Client<Event>;

/// A connection after [`replace_if_outdated`].
#[cfg(unix)]
pub type Checked = windlass_protocol::Checked<Event>;

/// [`windlass_protocol::connect_or_spawn`] for Dispatcher's daemon.
#[cfg(unix)]
pub async fn connect_or_spawn(
    path: impl AsRef<Path>,
    spawn: impl FnOnce() -> io::Result<()>,
) -> Result<Client, ClientError> {
    windlass_protocol::connect_or_spawn(path, spawn).await
}

/// [`windlass_protocol::connect_or_spawn_with`] for Dispatcher's daemon.
#[cfg(unix)]
pub async fn connect_or_spawn_with(
    path: impl AsRef<Path>,
    spawn: impl FnOnce() -> io::Result<()>,
    timeout: Duration,
) -> Result<Client, ClientError> {
    windlass_protocol::connect_or_spawn_with(path, spawn, timeout).await
}

/// [`windlass_protocol::replace_if_outdated`] for Dispatcher's daemon.
#[cfg(unix)]
pub async fn replace_if_outdated(
    client: Client,
    init: InitializeResult,
    socket: &Path,
    local: &BuildInfo,
    info: ClientInfo,
    spawn: impl FnOnce() -> io::Result<()>,
    timeout: Duration,
) -> Result<Checked, ClientError> {
    windlass_protocol::replace_if_outdated(client, init, socket, local, info, spawn, timeout).await
}
