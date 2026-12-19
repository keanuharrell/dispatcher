//! A product's actions over MCP (ARCHITECTURE.md §8b), on rmcp 3.x: an MCP
//! server and an MCP client, configured per product by an [`McpProduct`].
//!
//! The actions a [`Backend`](dispatcher_protocol::Backend) offers become MCP
//! tools: the product's default groups, more with `--tools`, never the ones
//! an MCP client can't use (`approval.*`, `secret.*`, and what the product
//! hides; Dispatcher adds `agent.*`, `*.allow`). Calls run as
//! `Caller::Mcp { client: <clientInfo.name> }`, so the approval policy and the
//! audit log treat each MCP client separately.
//!
//! - [`product`]: [`McpProduct`], what a product passes in.
//! - [`dispatcher`]: Dispatcher's preset (moves out with wave 2).
//! - [`server`]: [`McpServer`], the rmcp `ServerHandler`, and the
//!   [`BackendProvider`]s that feed it.
//! - [`tools`]: tool groups ([`ToolCatalog`]), spec → tool and result → tool
//!   result conversions.
//! - [`http`]: the streamable HTTP endpoint (token + origin guard) the daemon
//!   serves.
//! - [`serve_stdio`]: the stdio transport, for `dispatch mcp`.

pub mod client;
pub mod dispatcher;
pub mod http;
pub mod product;
pub mod server;
#[cfg(feature = "test-server")]
pub mod test_server;
pub mod tools;

pub use product::{ClientConfigLocation, McpIdentity, McpProduct};
pub use server::{
    BackendProvider, Connect, McpServer, PerClientBackend, SharedBackend, UNKNOWN_CLIENT,
};
pub use tools::{GroupSet, HiddenActions, ToolCatalog, ToolGroupDef};

use rmcp::ServiceExt;

/// Serves `server` on this process's stdin and stdout until the client
/// disconnects. Nothing else may write to stdout meanwhile.
pub async fn serve_stdio(
    server: McpServer,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let running = server.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}
