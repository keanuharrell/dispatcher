//! The MCP test server over stdio, for the client tests (feature
//! `test-server`). See `dispatcher_mcp::test_server`.

use dispatcher_mcp::test_server::TestServer;
use rmcp::ServiceExt;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let running = match TestServer::new().serve(rmcp::transport::stdio()).await {
        Ok(running) => running,
        Err(e) => {
            eprintln!("test server: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("test server ready (pid {})", std::process::id());
    let _ = running.waiting().await;
}
