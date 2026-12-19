//! The MCP client in Dispatcher's host: off unless asked for. The client
//! itself is tested in `windlass-mcp` (`tests/client.rs`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use dispatcher_core::action::InteractivePolicy;
use dispatcher_host::Host;

#[test]
fn embedded_hosts_have_no_mcp_clients_by_default() {
    let host = Host::builder()
        .memory_secrets()
        .policy(InteractivePolicy::new())
        .agent(false)
        .build()
        .unwrap();
    assert!(host.registry().spec("mcp.servers").is_none());
}
