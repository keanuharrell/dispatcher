//! The daemon's MCP streamable HTTP endpoint (ARCHITECTURE.md §8b): its
//! settings and bearer token file, the kernel's
//! ([`windlass_mcp::http_token`]). The server itself is
//! `windlass_mcp::http`.

pub use dispatcher_mcp::dispatcher::HTTP_ADDR as DEFAULT_MCP_HTTP_ADDR;
pub use windlass_mcp::http_token::{
    MCP_TOKEN_FILE, McpHttpConfig, load_or_create_token, mcp_token_path, read_token,
};
