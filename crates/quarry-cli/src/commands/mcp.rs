//! `quarry mcp`: Quarry's actions as MCP tools over stdio, on
//! `windlass-mcp` with Quarry's preset (`quarry_daemon::mcp`).
//! `quarry mcp config`: a client's config, printed or merged into the
//! client's config file (`--apply`), the kernel's
//! (`windlass_cli::mcp_config`).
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
//!   `--workspace`), since an MCP client starts `quarry mcp` in its
//!   project: it is the client root of the daemon connection.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context;
use clap::{Args, Subcommand, ValueEnum};
use futures::FutureExt;
use quarry_core::QuarryEvent;
use quarry_daemon::mcp::{parse_tools, product};
use quarry_daemon::{
    DEFAULT_MCP_HTTP_ADDR, LogTarget, QuarryBackend, init_logging, mcp_token_path, read_token,
};
use tracing::level_filters::LevelFilter;
use windlass_cli::backend::ForwardSecretEnv;
use windlass_cli::edit::{Confirm, execute};
use windlass_cli::harness::HarnessEnv;
use windlass_cli::mcp_config::{self, Transport};
use windlass_cli::spawn::{SpawnOptions, connect_or_start_as, local_build};
use windlass_cli::{Code, Exit};
use windlass_core::action::ActionError;
use windlass_mcp::{Connect, GroupSet, McpServer, PerClientBackend};
use windlass_protocol::{ClientInfo, ClientKind, RegistryBackend};

use crate::backend::{app, embedded_registry, report};
use crate::cli::GlobalArgs;
use crate::commands::daemon::log_level;
use crate::commands::workspace_root;

#[derive(Debug, Args)]
#[command(after_help = "Examples:
  quarry mcp
  quarry mcp --tools all
  quarry mcp --no-daemon
  quarry mcp config --client claude-code --apply")]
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
    /// Print an MCP client's config for Quarry, or merge it into the
    /// client's config file (`--apply`).
    Config(ConfigArgs),
}

#[derive(Debug, Args)]
#[command(after_help = "Examples:
  quarry mcp config --client claude-code
  quarry mcp config --client codex --apply
  quarry mcp config --client cursor --apply --project --yes
  quarry mcp config --client claude-code --tools all --apply
  quarry mcp config --client vscode --http")]
pub struct ConfigArgs {
    /// The MCP client.
    #[arg(long, value_enum, default_value_t = McpClient::Generic)]
    pub client: McpClient,
    /// Tool groups the client gets (written as `mcp --tools ...`, or
    /// `?tools=...` on the URL with --http).
    #[arg(long, value_name = "GROUPS", value_parser = parse_tools)]
    pub tools: Option<GroupSet>,
    /// Use the daemon's streamable HTTP endpoint (start it with `quarry
    /// daemon run --mcp-http`) instead of stdio. Over HTTP the tools take
    /// the workspace's path.
    #[arg(long)]
    pub http: bool,
    /// The daemon's MCP HTTP address, with --http.
    #[arg(long, value_name = "ADDR", default_value_t = DEFAULT_MCP_HTTP_ADDR, requires = "http")]
    pub addr: SocketAddr,
    /// Write the config into the client's config file (shows a diff and
    /// asks first). For Claude Code, runs `claude mcp add` when the
    /// `claude` CLI is installed.
    #[arg(long)]
    pub apply: bool,
    /// With --apply: configure the project (the git root around the
    /// current directory) instead of every project for this user.
    #[arg(long, requires = "apply")]
    pub project: bool,
    /// With --apply: don't ask. Without a terminal, --apply only prints
    /// unless --yes is given.
    #[arg(short, long, requires = "apply")]
    pub yes: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum McpClient {
    ClaudeCode,
    Codex,
    Grok,
    Cursor,
    Vscode,
    ClaudeDesktop,
    Generic,
}

impl From<McpClient> for mcp_config::McpClient {
    fn from(client: McpClient) -> Self {
        match client {
            McpClient::ClaudeCode => Self::ClaudeCode,
            McpClient::Codex => Self::Codex,
            McpClient::Grok => Self::Grok,
            McpClient::Cursor => Self::Cursor,
            McpClient::Vscode => Self::Vscode,
            McpClient::ClaudeDesktop => Self::ClaudeDesktop,
            McpClient::Generic => Self::Generic,
        }
    }
}

pub fn run(global: &GlobalArgs, args: &McpArgs) -> anyhow::Result<Code> {
    if let Some(McpCommand::Config(config)) = &args.command {
        return config_command(global, config);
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
    let _ = local_build(app());
    let root = workspace_root(global);
    let server = if global.no_daemon {
        tracing::info!("MCP over stdio, actions in this process (--no-daemon)");
        let registry = embedded_registry(root.as_deref())?;
        let backend: Arc<QuarryBackend> = Arc::new(RegistryBackend::tokio(registry));
        McpServer::in_process(product(), backend)
    } else {
        let socket = global.socket_path()?;
        let spawn = SpawnOptions {
            verbose: global.verbose,
            ..SpawnOptions::default()
        };
        tracing::info!(socket = %socket.display(), "MCP over stdio, actions in the daemon");
        let connect: Connect<QuarryEvent> = Arc::new(move |name: String| {
            let socket = socket.clone();
            let spawn = spawn.clone();
            let root = root.clone();
            async move {
                // Reconnects: an idle proxy doesn't keep an outdated daemon
                // alive, and calls that never ran are retried. The
                // workspace is the connection's client root.
                let info = ClientInfo::new(name, ClientKind::Mcp, env!("CARGO_PKG_VERSION"))
                    .with_reconnects(true)
                    .with_root(root);
                let connected = connect_or_start_as(app(), &socket, &spawn, info)
                    .await
                    .map_err(|e| ActionError::transport(format!("daemon: {e:#}")))?;
                // stderr: stdout is the MCP channel.
                report(&connected, false);
                tracing::info!(pid = connected.init.server.pid, "connected to the daemon");
                let backend = ForwardSecretEnv::new(
                    connected.client,
                    &quarry_daemon::QUARRY.secret_env_prefix(),
                );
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

fn config_command(global: &GlobalArgs, args: &ConfigArgs) -> anyhow::Result<Code> {
    let tools = args.tools.map(|t| product().tools.format(t));
    let transport = if args.http {
        let token_file = mcp_token_path(&global.socket_path()?);
        let token = read_token(&token_file)
            .with_context(|| format!("cannot read {}", token_file.display()))?
            .ok_or_else(|| {
                Exit::usage(format!(
                    "no MCP token at {}: start the daemon with `quarry daemon run --mcp-http` \
                     once to create it",
                    token_file.display()
                ))
            })?;
        Transport::http_with(windlass_mcp::http::url(args.addr), token, tools)
    } else {
        Transport::stdio_with(stdio_command(), tools)
    };
    if args.apply {
        return apply(args.client, &transport, args.project, args.yes);
    }
    let snippet = mcp_config::snippet(app(), args.client.into(), &transport);
    if let Some(hint) = snippet.hint {
        eprintln!("{hint}");
    }
    print!("{}", snippet.text);
    Ok(Code::OK)
}

/// `--apply`: the diff (or the `claude mcp add` command), then the write.
pub fn apply(
    client: McpClient,
    transport: &Transport,
    project: bool,
    yes: bool,
) -> anyhow::Result<Code> {
    let env = HarnessEnv::from_process()?;
    let plan = mcp_config::plan_apply(app(), client.into(), transport, project, &env)?;
    execute(&plan, if yes { Confirm::Yes } else { Confirm::Ask })
}

/// The command a client runs: this `quarry` (by name when it is the one on
/// `$PATH`, else by absolute path).
pub fn stdio_command() -> String {
    let exe = std::env::current_exe().ok();
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("quarry"))
            .find(|p| p.is_file())
    });
    let same = |a: &std::path::Path, b: &std::path::Path| {
        std::fs::canonicalize(a).ok() == std::fs::canonicalize(b).ok()
    };
    match (&exe, &on_path) {
        (Some(exe), Some(found)) if same(exe, found) => "quarry".to_owned(),
        (Some(exe), _) => exe.display().to_string(),
        (None, _) => "quarry".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn snippet(client: McpClient, tools: Option<&str>) -> String {
        let tools = tools.map(|t| product().tools.format(parse_tools(t).unwrap()));
        let transport = Transport::stdio_with("quarry".to_owned(), tools);
        mcp_config::snippet(app(), client.into(), &transport).text
    }

    #[test]
    fn snippets() {
        let claude = snippet(McpClient::ClaudeCode, None);
        assert!(claude.contains("claude mcp add"), "{claude}");
        assert!(claude.contains("quarry -- quarry mcp"), "{claude}");
        let codex = snippet(McpClient::Codex, Some("all"));
        assert!(codex.contains("[mcp_servers.quarry]"), "{codex}");
        assert!(
            codex.contains("args = [\"mcp\", \"--tools\", \"all\"]"),
            "{codex}"
        );
        let generic: serde_json::Value =
            serde_json::from_str(&snippet(McpClient::Generic, None)).unwrap();
        assert_eq!(generic["mcpServers"]["quarry"]["args"][0], "mcp");
        let vscode = snippet(McpClient::Vscode, None);
        assert!(vscode.contains("\"type\": \"stdio\""), "{vscode}");
    }
}
