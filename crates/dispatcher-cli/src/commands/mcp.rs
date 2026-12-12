//! `dispatch mcp`: serve Dispatcher's actions to an MCP client over stdio.
//! `dispatch mcp config`: print a client config snippet.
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
//! - `--no-daemon`: an embedded host. Writes and sends need an approval
//!   nobody can give there, so they are refused with a tool error.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use clap::{Args, Subcommand, ValueEnum};
use dispatcher_core::action::ActionError;
use dispatcher_daemon::mcp_http::read_token;
use dispatcher_daemon::{DEFAULT_MCP_HTTP_ADDR, mcp_token_path};
use dispatcher_mcp::http::url;
use dispatcher_mcp::{Connect, DispatcherMcpServer, PerClientBackend};
use dispatcher_protocol::{Backend, ClientInfo, ClientKind};
use futures::FutureExt;
use serde_json::{Value, json};

use crate::backend::embedded_host;
use crate::cli::GlobalArgs;
use crate::commands::block_on;
use crate::commands::mcp_servers;
use crate::daemon_spawn::{SpawnOptions, connect_or_start_as};
use crate::exit::{Code, Exit};

/// The server name used in config snippets.
pub const SERVER_NAME: &str = "dispatcher";

#[derive(Debug, Args)]
pub struct McpArgs {
    #[command(subcommand)]
    pub command: Option<McpCommand>,
}

#[derive(Debug, Subcommand)]
pub enum McpCommand {
    /// Print a config snippet for an MCP client.
    Config(ConfigArgs),
    /// List the external MCP servers Dispatcher imports tools from.
    Servers(mcp_servers::ServersArgs),
    /// Re-read mcp.toml and reconnect the external MCP servers (daemon).
    Reload(mcp_servers::ReloadArgs),
    /// Add an external MCP server to mcp.toml: `add NAME -- CMD [ARGS...]`
    /// or `add NAME --url URL`.
    Add(mcp_servers::AddArgs),
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    /// The MCP client to configure.
    #[arg(long, value_enum, default_value_t = McpClient::Generic)]
    pub client: McpClient,
    /// Use the daemon's streamable HTTP endpoint (start it with
    /// `dispatch daemon run --mcp-http`) instead of stdio.
    #[arg(long)]
    pub http: bool,
    /// The daemon's MCP HTTP address, with --http.
    #[arg(long, value_name = "ADDR", default_value_t = DEFAULT_MCP_HTTP_ADDR, requires = "http")]
    pub addr: SocketAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum McpClient {
    ClaudeCode,
    ClaudeDesktop,
    Cursor,
    Generic,
}

pub fn run(global: &GlobalArgs, args: &McpArgs) -> anyhow::Result<Code> {
    match &args.command {
        None => block_on(global, serve(global)),
        Some(McpCommand::Config(config)) => print_config(global, config),
        Some(McpCommand::Servers(a)) => mcp_servers::servers(global, a),
        Some(McpCommand::Reload(a)) => mcp_servers::reload(global, a),
        Some(McpCommand::Add(a)) => mcp_servers::add(global, a),
    }
}

async fn serve(global: &GlobalArgs) -> anyhow::Result<Code> {
    // Fix this process's identity now: if an upgrade replaces the binary
    // while the proxy runs, it must still know it is the old build.
    let _ = crate::daemon_spawn::local_build();
    let server = if global.no_daemon {
        tracing::info!("MCP over stdio, actions in this process (--no-daemon)");
        DispatcherMcpServer::in_process(Arc::new(embedded_host()?))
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
                Ok(Arc::new(connected.client) as Arc<dyn Backend>)
            }
            .boxed()
        });
        DispatcherMcpServer::new(PerClientBackend::new(connect))
    };
    dispatcher_mcp::serve_stdio(server)
        .await
        .map_err(|e| anyhow::anyhow!("the MCP stdio server failed: {e}"))?;
    Ok(Code::OK)
}

fn print_config(global: &GlobalArgs, args: &ConfigArgs) -> anyhow::Result<Code> {
    let snippet = if args.http {
        let token_file = mcp_token_path(&global.socket_path()?);
        let token = read_token(&token_file)
            .with_context(|| format!("cannot read {}", token_file.display()))?
            .ok_or_else(|| {
                Exit::usage(format!(
                    "no MCP token at {}: start the daemon with `dispatch daemon run --mcp-http` \
                     once to create it",
                    token_file.display()
                ))
            })?;
        http_snippet(args.client, &url(args.addr), &token)
    } else {
        let exe = std::env::current_exe().context("cannot find the dispatch binary")?;
        let exe = crate::stable_exe::stabilize(&exe);
        stdio_snippet(args.client, &exe)
    };
    if let Some(hint) = snippet.hint {
        eprintln!("{hint}");
    }
    print!("{}", snippet.text);
    Ok(Code::OK)
}

/// What to paste (stdout) and where (stderr, so stdout stays pasteable).
#[derive(Debug, PartialEq, Eq)]
pub struct Snippet {
    pub hint: Option<String>,
    pub text: String,
}

fn servers(entry: Value) -> String {
    let config = json!({ "mcpServers": { SERVER_NAME: entry } });
    // Serializing a `Value` can't fail.
    let mut text = serde_json::to_string_pretty(&config).unwrap_or_default();
    text.push('\n');
    text
}

/// The stdio snippet: run `<exe> mcp`.
pub fn stdio_snippet(client: McpClient, exe: &Path) -> Snippet {
    let command = exe.display().to_string();
    let entry = json!({ "command": command, "args": ["mcp"] });
    match client {
        McpClient::ClaudeCode => Snippet {
            hint: Some("# Run this, or put the JSON in .mcp.json at the project root:".to_owned()),
            text: format!(
                "claude mcp add {SERVER_NAME} -- {} mcp\n\n{}",
                shell_quote(&command),
                servers(json!({ "type": "stdio", "command": command, "args": ["mcp"] }))
            ),
        },
        McpClient::ClaudeDesktop => Snippet {
            hint: Some(
                "# Add to claude_desktop_config.json (Settings > Developer > Edit Config), \
                 then restart Claude Desktop:"
                    .to_owned(),
            ),
            text: servers(entry),
        },
        McpClient::Cursor => Snippet {
            hint: Some(
                "# Add to ~/.cursor/mcp.json (or .cursor/mcp.json in a project):".to_owned(),
            ),
            text: servers(entry),
        },
        McpClient::Generic => Snippet {
            hint: None,
            text: servers(entry),
        },
    }
}

/// The HTTP snippet: the endpoint URL with the bearer token header.
pub fn http_snippet(client: McpClient, url: &str, token: &str) -> Snippet {
    let auth = format!("Bearer {token}");
    match client {
        McpClient::ClaudeCode => Snippet {
            hint: Some(
                "# Run this, or put the JSON in .mcp.json at the project root \
                 (it contains the token: don't commit it):"
                    .to_owned(),
            ),
            text: format!(
                "claude mcp add --transport http {SERVER_NAME} {url} --header {}\n\n{}",
                shell_quote(&format!("Authorization: {auth}")),
                servers(
                    json!({ "type": "http", "url": url, "headers": { "Authorization": auth } })
                )
            ),
        },
        McpClient::ClaudeDesktop => Snippet {
            hint: Some(
                "# Claude Desktop's config file only launches stdio servers; use \
                 `dispatch mcp config --client claude-desktop` (stdio, through the same daemon). \
                 For reference, the HTTP endpoint:"
                    .to_owned(),
            ),
            text: servers(
                json!({ "type": "http", "url": url, "headers": { "Authorization": auth } }),
            ),
        },
        McpClient::Cursor => Snippet {
            hint: Some(
                "# Add to ~/.cursor/mcp.json (or .cursor/mcp.json in a project):".to_owned(),
            ),
            text: servers(json!({ "url": url, "headers": { "Authorization": auth } })),
        },
        McpClient::Generic => Snippet {
            hint: None,
            text: servers(
                json!({ "type": "http", "url": url, "headers": { "Authorization": auth } }),
            ),
        },
    }
}

/// Single-quotes `s` for a POSIX shell when it needs quoting.
fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+:=@".contains(&b))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn stdio_snippets() {
        let exe = Path::new("/opt/dispatch/bin/dispatch");
        let generic = stdio_snippet(McpClient::Generic, exe);
        let value: Value = serde_json::from_str(&generic.text).unwrap();
        assert_eq!(
            value["mcpServers"]["dispatcher"],
            json!({ "command": "/opt/dispatch/bin/dispatch", "args": ["mcp"] })
        );

        let code = stdio_snippet(McpClient::ClaudeCode, exe);
        assert!(
            code.text
                .starts_with("claude mcp add dispatcher -- /opt/dispatch/bin/dispatch mcp\n"),
            "{}",
            code.text
        );

        let spaced = stdio_snippet(McpClient::ClaudeCode, Path::new("/Apps/My App/dispatch"));
        assert!(spaced.text.contains("-- '/Apps/My App/dispatch' mcp"));
    }

    #[test]
    fn http_snippets() {
        let s = http_snippet(McpClient::ClaudeCode, "http://127.0.0.1:7377/mcp", "abc");
        assert!(s.text.starts_with(
            "claude mcp add --transport http dispatcher http://127.0.0.1:7377/mcp \
             --header 'Authorization: Bearer abc'\n"
        ));
        let generic = http_snippet(McpClient::Generic, "http://127.0.0.1:7377/mcp", "abc");
        let value: Value = serde_json::from_str(&generic.text).unwrap();
        assert_eq!(
            value["mcpServers"]["dispatcher"]["headers"]["Authorization"],
            "Bearer abc"
        );
    }
}
