//! The daemon protocol (ARCHITECTURE.md §2b): wire types, the server loop
//! and the client.
//!
//! - **Framing.** JSON-RPC 2.0, one message per line (newline-delimited
//!   JSON), at most [`DEFAULT_MAX_MESSAGE_BYTES`] per message by default.
//!   Batches are not supported.
//! - **Transport.** A Unix domain socket in a user-only (0700) directory; see
//!   [`default_socket_path`]. The transport is `cfg(unix)`: Windows will use
//!   a named pipe in a later milestone, while the wire types and [`Backend`]
//!   already build everywhere.
//! - **Handshake.** `initialize` must come first. It checks the protocol
//!   version and fixes the connection's [`Caller`](dispatcher_core::action::Caller)
//!   from the client's kind and name ([`ClientInfo::caller`]).
//! - **Interface.** [`Backend`] is what clients program against.
//!   [`RegistryBackend`] (in-process) and [`Client`] (remote) implement it,
//!   and [`serve`] exposes any `Backend` on a socket.
//!
//! The method table lives in ARCHITECTURE.md §2b ("Wire protocol") and in
//! [`wire::methods`].

mod backend;
#[cfg(unix)]
mod frame;
pub mod wire;

#[cfg(unix)]
mod client;
#[cfg(unix)]
mod paths;
#[cfg(unix)]
mod server;

pub use backend::{Backend, EventStream, RegistryBackend, event_stream};
pub use wire::{
    Capabilities, ClientInfo, ClientKind, DEFAULT_MAX_MESSAGE_BYTES, DaemonStatus,
    InitializeResult, Lagged, PROTOCOL_VERSION, RpcError, ServerInfo,
};

#[cfg(unix)]
pub use client::{Client, ClientConfig, ClientError, connect_or_spawn, connect_or_spawn_with};
#[cfg(unix)]
pub use paths::{
    MAX_SOCKET_PATH_BYTES, SOCKET_FILE, SOCKET_PATH_ENV, default_socket_path, prepare_socket_dir,
};
#[cfg(unix)]
pub use server::{ServerConfig, ServerStats, serve, serve_with_config};
