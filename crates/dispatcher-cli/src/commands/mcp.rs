//! `dispatch mcp`: serve Dispatcher's actions to an MCP client over stdio.
//! `dispatch mcp config`: see [`super::mcp_config`].
//!
//! # stdio
//!
//! stdout is the MCP channel: nothing else may be printed there. Logs go to
//! stderr (`-v` for more).
//!
//! - By default the tools run in the daemon, which is started if needed:
//!   approvals need a long-lived process and a UI to answer them. The daemon
//!   connection is opened lazily, on the first request after the MCP
//!   `initialize`, and initialized as kind `mcp` with the MCP client's name,
//!   because the daemon fixes a connection's caller at its own handshake.
//!   One connection is kept per client name (normally one).
//! - `--tools GROUPS`: the tool groups offered (default `core`; see
//!   `dispatcher_mcp::dispatcher::ToolGroups`).
//! - `--no-daemon`: an embedded host. Writes and sends need an approval
//!   nobody can give there, so they are refused with a tool error.

use std::sync::Arc;

use clap::{Args, Subcommand};
use dispatcher_core::action::ActionError;
use dispatcher_mcp::dispatcher::{ToolGroups, product};
use dispatcher_mcp::{Connect, McpServer, PerClientBackend};
use dispatcher_protocol::{ClientInfo, ClientKind};
use futures::FutureExt;

use crate::backend::embedded_host;
use crate::cli::GlobalArgs;
use crate::commands::block_on;
use crate::commands::mcp_config::{self, ConfigArgs};
use crate::commands::mcp_servers;
use crate::daemon_spawn::{SpawnOptions, connect_or_start_as};
use crate::exit::Code;

#[derive(Debug, Args)]
pub struct McpArgs {
    /// Tool groups to offer: a comma-separated list of core (the default:
    /// workspaces, requests, send), extra (other workspace actions, imports
    /// and exports), browser (the browser bridge), mcp-servers, or all.
    #[arg(long, value_name = "GROUPS", default_value = "core")]
    pub tools: ToolGroups,
    #[command(subcommand)]
    pub command: Option<McpCommand>,
}

#[derive(Debug, Subcommand)]
pub enum McpCommand {
    /// Print an MCP client's config for Dispatcher, or write it (--apply).
    Config(ConfigArgs),
    /// List the external MCP servers Dispatcher imports tools from.
    Servers(mcp_servers::ServersArgs),
    /// Re-read mcp.toml and reconnect the external MCP servers (daemon).
    Reload(mcp_servers::ReloadArgs),
    /// Add an external MCP server to mcp.toml: `add NAME -- CMD [ARGS...]`
    /// or `add NAME --url URL`.
    Add(mcp_servers::AddArgs),
}

pub fn run(global: &GlobalArgs, args: &McpArgs) -> anyhow::Result<Code> {
    match &args.command {
        None => block_on(global, serve(global, args.tools)),
        Some(McpCommand::Config(config)) => mcp_config::run(global, config),
        Some(McpCommand::Servers(a)) => mcp_servers::servers(global, a),
        Some(McpCommand::Reload(a)) => mcp_servers::reload(global, a),
        Some(McpCommand::Add(a)) => mcp_servers::add(global, a),
    }
}

async fn serve(global: &GlobalArgs, tools: ToolGroups) -> anyhow::Result<Code> {
    // Fix this process's identity now: if an upgrade replaces the binary
    // while the proxy runs, it must still know it is the old build.
    let _ = crate::daemon_spawn::local_build();
    let server = if global.no_daemon {
        tracing::info!("MCP over stdio, actions in this process (--no-daemon)");
        McpServer::in_process(product(), Arc::new(embedded_host()?))
    } else {
        let socket = global.socket_path()?;
        let spawn = SpawnOptions {
            verbose: global.verbose,
            ..SpawnOptions::default()
        };
        tracing::info!(socket = %socket.display(), "MCP over stdio, actions in the daemon");
        let connect: Connect = Arc::new(move |name: String| {
            let socket = socket.clone();
            let spawn = spawn.clone();
            async move {
                // The MCP server reconnects (and retries calls that never ran)
                // by itself, so an idle proxy doesn't keep an outdated
                // daemon alive (ARCHITECTURE.md §2b, "Upgrades").
                let info = ClientInfo::new(name, ClientKind::Mcp, env!("CARGO_PKG_VERSION"))
                    .with_reconnects(true);
                let connected = connect_or_start_as(&socket, &spawn, info)
                    .await
                    .map_err(|e| ActionError::transport(format!("daemon: {e:#}")))?;
                if let Some(message) = crate::backend::outcome_message(
                    &connected.outcome,
                    &connected.init,
                    &crate::daemon_spawn::local_build(),
                    false,
                ) {
                    // stderr: stdout is the MCP channel.
                    eprintln!("{message}");
                }
                tracing::info!(
                    pid = connected.init.server.pid,
                    caller = ?connected.init.caller,
                    "connected to the daemon"
                );
                Ok(Arc::new(connected.client) as Arc<dispatcher_mcp::DynBackend>)
            }
            .boxed()
        });
        McpServer::new(product(), PerClientBackend::new(connect))
    };
    dispatcher_mcp::serve_stdio(server.tools(tools))
        .await
        .map_err(|e| anyhow::anyhow!("the MCP stdio server failed: {e}"))?;
    Ok(Code::OK)
}
