//! Dispatcher over MCP (ARCHITECTURE.md §8b): the Windlass MCP layer
//! ([`windlass_mcp`]) with Dispatcher's preset.
//!
//! The server, tool catalog, HTTP endpoint and MCP client live in
//! `windlass-mcp`, configured per product by an [`McpProduct`]. This crate
//! holds what makes them Dispatcher's ([`dispatcher`]: the product value,
//! the tool groups as types, `mcp.toml`'s location, the HTTP address) and
//! re-exports the rest at the paths Dispatcher's crates have always used,
//! with the server types fixed to Dispatcher's event type.
//!
//! Dispatcher's MCP tests live here too (`tests/`): the tool list snapshot,
//! the server and the reconnecting proxy, all against Dispatcher's host.

pub mod dispatcher;

use dispatcher_core::events::Event;

pub use windlass_mcp::{
    BackendProvider, CONFIG_FILE, GroupSet, HiddenActions, McpProduct, Text, ToolCatalog,
    ToolGroupDef, UNKNOWN_CLIENT, client, http, product, serve_stdio, server, tools,
};

/// A Dispatcher backend as the MCP server holds it.
pub type DynBackend = windlass_mcp::DynBackend<Event>;

/// The MCP server over Dispatcher's backends ([`windlass_mcp::McpServer`]).
pub type McpServer = windlass_mcp::McpServer<Event>;

/// One in-process Dispatcher backend for every MCP client.
pub type SharedBackend = windlass_mcp::SharedBackend<Event>;

/// One daemon connection per MCP client name.
pub type PerClientBackend = windlass_mcp::PerClientBackend<Event>;

/// Opens a Dispatcher backend for an MCP client name.
pub type Connect = windlass_mcp::Connect<Event>;
