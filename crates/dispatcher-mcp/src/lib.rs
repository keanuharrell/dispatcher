//! Dispatcher as an MCP server (ARCHITECTURE.md §8b), on rmcp 3.x.
//!
//! Every action a [`Backend`](dispatcher_protocol::Backend) offers becomes an
//! MCP tool, except `approval.*` and `agent.*`. Calls run as
//! `Caller::Mcp { client: <clientInfo.name> }`, so the approval policy and the
//! audit log treat each MCP client separately.
//!
//! - [`server`]: [`DispatcherMcpServer`], the rmcp `ServerHandler`, and the
//!   [`BackendProvider`]s that feed it.
//! - [`tools`]: spec → tool and result → tool result conversions.
//! - [`http`]: the streamable HTTP endpoint (token + origin guard) the daemon
//!   serves.
//! - [`serve_stdio`]: the stdio transport, for `dispatch mcp`.

pub mod client;
pub mod http;
pub mod server;
#[cfg(feature = "test-server")]
pub mod test_server;
pub mod tools;

pub use server::{
    BackendProvider, Connect, DispatcherMcpServer, PerClientBackend, SharedBackend, UNKNOWN_CLIENT,
};

use rmcp::ServiceExt;

/// Serves `server` on this process's stdin and stdout until the client
/// disconnects. Nothing else may write to stdout meanwhile.
pub async fn serve_stdio(
    server: DispatcherMcpServer,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let running = server.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}
