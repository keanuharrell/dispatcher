//! `quarry mcp`: Quarry's actions as MCP tools over stdio, on
//! `windlass-mcp` with Quarry's preset (`quarry_daemon::mcp`).
//! `quarry mcp config`: a client's config snippet.
//!
//! stdout is the MCP channel: logs go to stderr only (`-v` for more).
//!
//! - By default the tools run in the daemon, which is started if needed:
//!   only it can wait for an approval. The connection is opened on the
//!   first request after the MCP `initialize`, as kind `mcp` with the MCP
//!   client's name, because the daemon fixes a connection's caller at its
//!   own handshake.
//! - `--no-daemon`: in this process. Writes need an approval nobody can
//!   give there, so they fail with a tool error.
//! - Calls get the workspace around this process's current directory (or
//!   `--workspace`), since an MCP client starts `quarry mcp` in its project.

use std::sync::Arc;

use clap::{Args, Subcommand, ValueEnum};
use futures::FutureExt;
use quarry_daemon::mcp::{parse_tools, product};
use quarry_daemon::{CallDefaults, LogTarget, QuarryBackend, init_logging};
use serde_json::json;
use tracing::level_filters::LevelFilter;
use windlass_core::action::ActionError;
use windlass_mcp::{Connect, GroupSet, McpServer, PerClientBackend};
use windlass_protocol::{ClientInfo, ClientKind, RegistryBackend};

use crate::backend::{SpawnOptions, connect_or_start, embedded_registry, report};
use crate::cli::GlobalArgs;
use crate::commands::daemon::log_level;
use crate::commands::workspace_root;
use windlass_cli::Code;

/// The server name in config snippets.
pub const SERVER_NAME: &str = "quarry";

#[derive(Debug, Args)]
#[command(after_help = "Examples:
  quarry mcp
  quarry mcp --tools all
  quarry mcp --no-daemon
  quarry mcp config --client claude-code")]
pub struct McpArgs {
    /// Tool groups to offer: a comma-separated list of core (the default:
    /// connection.list, schema.describe, query.run, query.explain,
    /// query.list) and extra (connection.test, connection.add, query.save,
    /// workspace.init), or all.
    #[arg(long, value_name = "GROUPS", default_value = "core", value_parser = parse_tools)]
    pub tools: GroupSet,
    #[command(subcommand)]
    pub command: Option<McpCommand>,
}

#[derive(Debug, Subcommand)]
pub enum McpCommand {
    /// Print an MCP client's config for Quarry (stdio, `quarry mcp`).
    Config(ConfigArgs),
}

#[derive(Debug, Args)]
#[command(after_help = "Examples:
  quarry mcp config --client claude-code
  quarry mcp config --client codex --tools all

Nothing is written: paste the snippet into the client's config. (`dispatch mcp
config --apply` merges it for Dispatcher; that code isn't reusable yet.)")]
pub struct ConfigArgs {
    /// The MCP client.
    #[arg(long, value_enum, default_value_t = McpClient::Generic)]
    pub client: McpClient,
    /// Tool groups the client gets (written as `mcp --tools ...`).
    #[arg(long, value_name = "GROUPS", value_parser = parse_tools)]
    pub tools: Option<GroupSet>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum McpClient {
    ClaudeCode,
    Codex,
    Cursor,
    Vscode,
    Generic,
}

pub fn run(global: &GlobalArgs, args: &McpArgs) -> anyhow::Result<Code> {
    if let Some(McpCommand::Config(config)) = &args.command {
        print!("{}", snippet(config.client, &stdio_args(config.tools))?);
        return Ok(Code::OK);
    }
    init_logging(
        log_level(global.verbose, LevelFilter::WARN),
        LogTarget::Stderr,
    )?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(serve(global, args.tools))
}

async fn serve(global: &GlobalArgs, tools: GroupSet) -> anyhow::Result<Code> {
    // Fix this process's build identity now: if an upgrade replaces the
    // binary while the proxy runs, it must still know it is the old build.
    let _ = crate::backend::local_build();
    let root = workspace_root(global);
    let workspace = root.as_ref().map(|r| r.display().to_string());
    let server = if global.no_daemon {
        tracing::info!("MCP over stdio, actions in this process (--no-daemon)");
        let registry = embedded_registry(root.as_deref())?;
        let backend: Arc<QuarryBackend> = Arc::new(RegistryBackend::tokio(registry));
        McpServer::in_process(
            product(),
            Arc::new(CallDefaults::new(backend).workspace(workspace)),
        )
    } else {
        let socket = global.socket_path()?;
        let spawn = SpawnOptions {
            verbose: global.verbose,
            ..SpawnOptions::default()
        };
        tracing::info!(socket = %socket.display(), "MCP over stdio, actions in the daemon");
        let connect: Connect<quarry_core::QuarryEvent> = Arc::new(move |name: String| {
            let socket = socket.clone();
            let spawn = spawn.clone();
            let workspace = workspace.clone();
            async move {
                // Reconnects: an idle proxy doesn't keep an outdated daemon
                // alive, and calls that never ran are retried.
                let info = ClientInfo::new(name, ClientKind::Mcp, env!("CARGO_PKG_VERSION"))
                    .with_reconnects(true);
                let connected = connect_or_start(&socket, &spawn, info)
                    .await
                    .map_err(|e| ActionError::transport(format!("daemon: {e:#}")))?;
                // stderr: stdout is the MCP channel.
                report(&connected);
                tracing::info!(pid = connected.init.server.pid, "connected to the daemon");
                let backend = CallDefaults::new(Arc::new(connected.client))
                    .workspace(workspace)
                    .secret_env(Some(CallDefaults::process_secret_env()));
                Ok(Arc::new(backend) as Arc<QuarryBackend>)
            }
            .boxed()
        });
        McpServer::new(product(), PerClientBackend::new(connect))
    };
    windlass_mcp::serve_stdio(server.tools(tools))
        .await
        .map_err(|e| anyhow::anyhow!("the MCP stdio server failed: {e}"))?;
    Ok(Code::OK)
}

/// The command a client runs: this `quarry` (by name when it is the one on
/// `$PATH`, else by absolute path), then `mcp [--tools ...]`.
fn stdio_args(tools: Option<GroupSet>) -> Vec<String> {
    let exe = std::env::current_exe().ok();
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("quarry"))
            .find(|p| p.is_file())
    });
    let same = |a: &std::path::Path, b: &std::path::Path| {
        std::fs::canonicalize(a).ok() == std::fs::canonicalize(b).ok()
    };
    let command = match (&exe, &on_path) {
        (Some(exe), Some(found)) if same(exe, found) => "quarry".to_owned(),
        (Some(exe), _) => exe.display().to_string(),
        (None, _) => "quarry".to_owned(),
    };
    let mut args = vec![command, "mcp".to_owned()];
    if let Some(tools) = tools {
        args.extend(["--tools".to_owned(), product().tools.format(tools)]);
    }
    args
}

/// The config snippet for `client`, running `command` (program, then its
/// arguments).
pub fn snippet(client: McpClient, command: &[String]) -> anyhow::Result<String> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("empty command"))?;
    let entry = json!({ "command": program, "args": args });
    let mcp_servers = || -> anyhow::Result<String> {
        Ok(serde_json::to_string_pretty(&json!({ "mcpServers": { SERVER_NAME: entry } }))? + "\n")
    };
    Ok(match client {
        McpClient::ClaudeCode => format!(
            "# run:\nclaude mcp add {SERVER_NAME} -- {}\n\n# or add to .mcp.json:\n{}",
            command.join(" "),
            mcp_servers()?
        ),
        McpClient::Codex => {
            let args: Vec<String> = args.iter().map(|a| format!("{a:?}")).collect();
            format!(
                "# add to ~/.codex/config.toml:\n[mcp_servers.{SERVER_NAME}]\ncommand = {program:?}\nargs = [{}]\n",
                args.join(", ")
            )
        }
        McpClient::Cursor => format!("// add to .cursor/mcp.json:\n{}", mcp_servers()?),
        McpClient::Vscode => format!(
            "// add to .vscode/mcp.json:\n{}\n",
            serde_json::to_string_pretty(&json!({
                "servers": { SERVER_NAME: { "type": "stdio", "command": program, "args": args } }
            }))?
        ),
        McpClient::Generic => mcp_servers()?,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn snippets() {
        let command = vec!["quarry".to_owned(), "mcp".to_owned()];
        let claude = snippet(McpClient::ClaudeCode, &command).unwrap();
        assert!(
            claude.contains("claude mcp add quarry -- quarry mcp"),
            "{claude}"
        );
        let codex = snippet(McpClient::Codex, &command).unwrap();
        assert!(codex.contains("[mcp_servers.quarry]\ncommand = \"quarry\"\nargs = [\"mcp\"]"));
        let generic: serde_json::Value =
            serde_json::from_str(&snippet(McpClient::Generic, &command).unwrap()).unwrap();
        assert_eq!(generic["mcpServers"]["quarry"]["args"][0], "mcp");
        let vscode = snippet(McpClient::Vscode, &command).unwrap();
        assert!(vscode.contains("\"type\": \"stdio\""));
    }
}
