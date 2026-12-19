//! `dispatch mcp config [--client C] [--http] [--apply [--project] [--yes]]`:
//! print an MCP client's config for Dispatcher, or merge it into the
//! client's own config file (formats and paths: [`super::harness`]). The
//! snippets and the merge are the kernel's ([`windlass_cli::mcp_config`]).
//!
//! Without `--apply` nothing is written: the snippet goes to stdout and
//! where to paste it to stderr. `--apply` prints a diff (or, for Claude Code
//! with the `claude` CLI on `$PATH`, the `claude mcp add` command it will
//! run), asks on a terminal, and writes. Without a terminal it needs `--yes`
//! and otherwise only prints.

use std::net::SocketAddr;

use anyhow::Context;
use clap::{Args, ValueEnum};
use dispatcher_daemon::mcp_http::read_token;
use dispatcher_daemon::{DEFAULT_MCP_HTTP_ADDR, mcp_token_path};
use dispatcher_mcp::dispatcher::ToolGroups;
use windlass_mcp::http::url;

use crate::cli::GlobalArgs;
use crate::commands::edit::{Confirm, Plan, execute};
use crate::commands::harness::HarnessEnv;
use crate::daemon_spawn::app;
use crate::exit::{Code, Exit};

/// The server name used in config snippets (the identity's
/// `mcp_server_name`).
pub const SERVER_NAME: &str = dispatcher_protocol::DISPATCHER.mcp_server_name;

#[derive(Debug, Args)]
#[command(after_help = "Examples:\n  \
    dispatch mcp config --client claude-code\n  \
    dispatch mcp config --client codex --apply\n  \
    dispatch mcp config --client vscode --apply --project --yes\n  \
    dispatch mcp config --client cursor --http\n  \
    dispatch mcp config --client claude-code --tools core,browser --apply")]
pub struct ConfigArgs {
    /// The MCP client to configure.
    #[arg(long, value_enum, default_value_t = McpClient::Generic)]
    pub client: McpClient,
    /// Use the daemon's streamable HTTP endpoint (start it with
    /// `dispatch daemon run --mcp-http`) instead of stdio.
    #[arg(long)]
    pub http: bool,
    /// Tool groups the client gets: a comma-separated list of core (the
    /// default), extra, browser, mcp-servers, or all. Written as
    /// `mcp --tools ...` (stdio) or `?tools=...` on the URL (--http).
    #[arg(long, value_name = "GROUPS")]
    pub tools: Option<ToolGroups>,
    /// The daemon's MCP HTTP address, with --http.
    #[arg(long, value_name = "ADDR", default_value_t = DEFAULT_MCP_HTTP_ADDR, requires = "http")]
    pub addr: SocketAddr,
    /// Write the config into the client's config file (shows a diff and
    /// asks first). For Claude Code, runs `claude mcp add` when the `claude`
    /// CLI is installed.
    #[arg(long)]
    pub apply: bool,
    /// With --apply: configure the project (the git root around the current
    /// directory) instead of every project for this user.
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

impl From<McpClient> for windlass_cli::mcp_config::McpClient {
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

/// How the client reaches Dispatcher (the kernel's
/// [`Transport`](windlass_cli::mcp_config::Transport)).
pub use windlass_cli::mcp_config::{Snippet, Transport, entry_matches};

/// Dispatcher's constructors for [`Transport`]: tool groups as
/// [`ToolGroups`], left out when they are the default.
pub trait TransportExt {
    /// `<command> mcp`, plus `--tools` unless `tools` is the default.
    fn stdio(command: String, tools: Option<ToolGroups>) -> Self;
    /// The endpoint at `addr`, plus `?tools=` unless `tools` is the default.
    fn http(addr: SocketAddr, token: String, tools: Option<ToolGroups>) -> Self;
}

fn non_default(tools: Option<ToolGroups>) -> Option<String> {
    tools
        .filter(|t| *t != ToolGroups::default())
        .map(|t| t.to_string())
}

impl TransportExt for Transport {
    fn stdio(command: String, tools: Option<ToolGroups>) -> Self {
        Self::stdio_with(command, non_default(tools))
    }

    fn http(addr: SocketAddr, token: String, tools: Option<ToolGroups>) -> Self {
        Self::http_with(url(addr), token, non_default(tools))
    }
}

pub fn run(global: &GlobalArgs, args: &ConfigArgs) -> anyhow::Result<Code> {
    let transport = transport(global, args)?;
    if args.apply {
        let env = HarnessEnv::from_process()?;
        let plan = plan_apply(args.client, &transport, args.project, &env)?;
        let confirm = if args.yes { Confirm::Yes } else { Confirm::Ask };
        return execute(&plan, confirm);
    }
    let snippet = snippet(args.client, &transport);
    if let Some(hint) = snippet.hint {
        eprintln!("{hint}");
    }
    print!("{}", snippet.text);
    Ok(Code::OK)
}

fn transport(global: &GlobalArgs, args: &ConfigArgs) -> anyhow::Result<Transport> {
    if args.http {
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
        Ok(Transport::http(args.addr, token, args.tools))
    } else {
        Ok(Transport::stdio(stdio_command()?, args.tools))
    }
}

/// The `dispatch` path to put in config files: this binary, through the
/// Homebrew link when there is one (it survives upgrades).
pub fn stdio_command() -> anyhow::Result<String> {
    let exe = std::env::current_exe().context("cannot find the dispatch binary")?;
    Ok(crate::stable_exe::stabilize(&exe).display().to_string())
}

/// The printed snippet for `client`.
pub fn snippet(client: McpClient, transport: &Transport) -> Snippet {
    windlass_cli::mcp_config::snippet(app(), client.into(), transport)
}

/// What `--apply` would do for `client`.
pub fn plan_apply(
    client: McpClient,
    transport: &Transport,
    project: bool,
    env: &HarnessEnv,
) -> anyhow::Result<Plan> {
    windlass_cli::mcp_config::plan_apply(app(), client.into(), transport, project, env)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use serde_json::{Value, json};

    use super::*;

    fn stdio(command: &str) -> Transport {
        Transport::stdio(command.to_owned(), None)
    }

    fn http() -> Transport {
        Transport::Http {
            url: "http://127.0.0.1:7377/mcp".to_owned(),
            token: "abc".to_owned(),
        }
    }

    #[test]
    fn tool_groups_go_into_the_args_or_the_url() {
        let all = Some(ToolGroups::ALL);
        let some = Some("core,browser".parse().unwrap());
        let generic = snippet(McpClient::Generic, &Transport::stdio("/d".to_owned(), some));
        let value: Value = serde_json::from_str(&generic.text).unwrap();
        assert_eq!(
            value["mcpServers"]["dispatcher"]["args"],
            json!(["mcp", "--tools", "core,browser"])
        );
        let code = snippet(
            McpClient::ClaudeCode,
            &Transport::stdio("/d".to_owned(), all),
        );
        assert!(
            code.text
                .starts_with("claude mcp add --scope user dispatcher -- /d mcp --tools all\n"),
            "{}",
            code.text
        );
        let codex = snippet(McpClient::Codex, &Transport::stdio("/d".to_owned(), all));
        assert!(
            codex
                .text
                .contains("args = [\"mcp\", \"--tools\", \"all\"]"),
            "{}",
            codex.text
        );
        // The default writes nothing extra.
        assert_eq!(
            Transport::stdio("/d".to_owned(), Some(ToolGroups::CORE)),
            stdio("/d")
        );

        let addr = "127.0.0.1:7377".parse().unwrap();
        let Transport::Http { url, .. } = Transport::http(addr, "t".to_owned(), all) else {
            unreachable!()
        };
        assert_eq!(url, "http://127.0.0.1:7377/mcp?tools=all");
        let Transport::Http { url, .. } = Transport::http(addr, "t".to_owned(), None) else {
            unreachable!()
        };
        assert_eq!(url, "http://127.0.0.1:7377/mcp");
    }

    #[test]
    fn stdio_snippets() {
        let exe = "/opt/dispatch/bin/dispatch";
        let generic = snippet(McpClient::Generic, &stdio(exe));
        let value: Value = serde_json::from_str(&generic.text).unwrap();
        assert_eq!(
            value["mcpServers"]["dispatcher"],
            json!({ "command": "/opt/dispatch/bin/dispatch", "args": ["mcp"] })
        );

        let code = snippet(McpClient::ClaudeCode, &stdio(exe));
        assert!(
            code.text.starts_with(
                "claude mcp add --scope user dispatcher -- /opt/dispatch/bin/dispatch mcp\n"
            ),
            "{}",
            code.text
        );
        let spaced = snippet(McpClient::ClaudeCode, &stdio("/Apps/My App/dispatch"));
        assert!(spaced.text.contains("-- '/Apps/My App/dispatch' mcp"));

        let codex = snippet(McpClient::Codex, &stdio(exe));
        assert_eq!(
            codex.text,
            "[mcp_servers.dispatcher]\ncommand = \"/opt/dispatch/bin/dispatch\"\nargs = [\"mcp\"]\n"
        );
        assert!(codex.hint.unwrap().contains("~/.codex/config.toml"));
        let grok = snippet(McpClient::Grok, &stdio(exe));
        assert_eq!(grok.text, codex.text);

        let vscode = snippet(McpClient::Vscode, &stdio(exe));
        let value: Value = serde_json::from_str(&vscode.text).unwrap();
        assert_eq!(
            value["servers"]["dispatcher"],
            json!({ "type": "stdio", "command": exe, "args": ["mcp"] })
        );
    }

    #[test]
    fn http_snippets() {
        let s = snippet(McpClient::ClaudeCode, &http());
        assert!(
            s.text.starts_with(
                "claude mcp add --scope user --transport http dispatcher \
                 http://127.0.0.1:7377/mcp --header 'Authorization: Bearer abc'\n"
            ),
            "{}",
            s.text
        );
        let generic = snippet(McpClient::Generic, &http());
        let value: Value = serde_json::from_str(&generic.text).unwrap();
        assert_eq!(
            value["mcpServers"]["dispatcher"]["headers"]["Authorization"],
            "Bearer abc"
        );
        let codex = snippet(McpClient::Codex, &http());
        assert!(
            codex
                .text
                .contains("http_headers = { Authorization = \"Bearer abc\" }"),
            "{}",
            codex.text
        );
        let grok = snippet(McpClient::Grok, &http());
        assert!(
            grok.text
                .contains("headers = { Authorization = \"Bearer abc\" }")
                && !grok.text.contains("http_headers"),
            "{}",
            grok.text
        );
        let cursor = snippet(McpClient::Cursor, &http());
        let value: Value = serde_json::from_str(&cursor.text).unwrap();
        assert!(value["mcpServers"]["dispatcher"].get("type").is_none());
    }

    #[test]
    fn entries_match_on_wanted_keys_only() {
        let wanted = json!({ "type": "stdio", "command": "/d", "args": ["mcp"] });
        assert!(entry_matches(
            &json!({ "type": "stdio", "command": "/d", "args": ["mcp"], "env": {} }),
            &wanted
        ));
        assert!(!entry_matches(
            &json!({ "type": "stdio", "command": "/old", "args": ["mcp"] }),
            &wanted
        ));
    }
}
