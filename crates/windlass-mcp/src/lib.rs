//! A product's actions over MCP (ARCHITECTURE.md §8b), on rmcp 3.x: an MCP
//! server and an MCP client, configured per product by an [`McpProduct`].
//!
//! The actions a [`Backend`](windlass_protocol::Backend) offers become MCP
//! tools: the product's default groups, more with `--tools`, never the ones
//! an MCP client can't use (`approval.*`, `secret.*`, and what the product
//! hides). Calls run as `Caller::Mcp { client: <clientInfo.name> }`, so the
//! approval policy and the audit log treat each MCP client separately.
//!
//! - [`product`]: [`McpProduct`], what a product passes in (its
//!   [`AppIdentity`](windlass_protocol::AppIdentity) among it).
//! - [`server`]: [`McpServer`], the rmcp `ServerHandler`, and the
//!   [`BackendProvider`]s that feed it.
//! - [`tools`]: tool groups ([`ToolCatalog`]), spec → tool and result → tool
//!   result conversions.
//! - [`http`]: the streamable HTTP endpoint (token + origin guard) a daemon
//!   serves; [`http_token`]: its settings, bearer token file and listener.
//! - [`client`]: the product as an MCP client of the servers in its
//!   `mcp.toml`.
//! - [`serve_stdio`]: the stdio transport, for a CLI's `mcp` command.

pub mod client;
pub mod http;
#[cfg(unix)]
pub mod http_token;
pub mod product;
pub mod server;
#[cfg(feature = "test-server")]
pub mod test_server;
pub mod tools;

pub use product::{CONFIG_FILE, McpProduct, config_env, config_path, config_path_with};
pub use server::{
    BackendProvider, Connect, DynBackend, McpServer, PerClientBackend, SharedBackend,
    UNKNOWN_CLIENT,
};
pub use tools::{GroupSet, HiddenActions, Text, ToolCatalog, ToolGroupDef};

use rmcp::ServiceExt;
use windlass_protocol::WireEvent;

/// Serves `server` on this process's stdin and stdout until the client
/// disconnects. Nothing else may write to stdout meanwhile.
pub async fn serve_stdio<E: WireEvent>(
    server: McpServer<E>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let running = server.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}
