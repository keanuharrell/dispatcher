//! `dispatch mcp config [--client C] [--http] [--apply [--project] [--yes]]`:
//! print an MCP client's config for Dispatcher, or merge it into the
//! client's own config file (formats and paths: [`super::harness`]).
//!
//! Without `--apply` nothing is written: the snippet goes to stdout and
//! where to paste it to stderr. `--apply` prints a diff (or, for Claude Code
//! with the `claude` CLI on `$PATH`, the `claude mcp add` command it will
//! run), asks on a terminal, and writes. Without a terminal it needs `--yes`
//! and otherwise only prints.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Args, ValueEnum};
use dispatcher_daemon::mcp_http::read_token;
use dispatcher_daemon::{DEFAULT_MCP_HTTP_ADDR, mcp_token_path};
use dispatcher_mcp::dispatcher::ToolGroups;
use dispatcher_mcp::http::url;
use serde_json::{Value, json};

use crate::cli::GlobalArgs;
use crate::commands::edit::{
    Change, Confirm, JsonEdit, Plan, Transform, execute, json_get, json_upsert, read_optional,
    shell_quote, toml_upsert,
};
use crate::commands::harness::HarnessEnv;
use crate::exit::{Code, Exit};

/// The server name used in config snippets.
pub const SERVER_NAME: &str = "dispatcher";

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

/// How the client reaches Dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    /// Launch `<command> <args>` (`mcp`, maybe with `--tools`).
    Stdio { command: String, args: Vec<String> },
    /// The daemon's endpoint, with its bearer token.
    Http { url: String, token: String },
}

impl Transport {
    fn auth(token: &str) -> String {
        format!("Bearer {token}")
    }

    /// `<command> mcp`, plus `--tools` unless `tools` is the default.
    pub fn stdio(command: String, tools: Option<ToolGroups>) -> Self {
        let mut args = vec!["mcp".to_owned()];
        if let Some(tools) = tools.filter(|t| *t != ToolGroups::default()) {
            args.extend(["--tools".to_owned(), tools.to_string()]);
        }
        Self::Stdio { command, args }
    }

    /// The endpoint at `addr`, plus `?tools=` unless `tools` is the default.
    pub fn http(addr: SocketAddr, token: String, tools: Option<ToolGroups>) -> Self {
        let mut url = url(addr);
        if let Some(tools) = tools.filter(|t| *t != ToolGroups::default()) {
            url.push_str("?tools=");
            url.push_str(&tools.to_string());
        }
        Self::Http { url, token }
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

/// What to paste (stdout) and where (stderr, so stdout stays pasteable).
#[derive(Debug, PartialEq, Eq)]
pub struct Snippet {
    pub hint: Option<String>,
    pub text: String,
}

/// Keys of one transport that must go when switching to the other.
const STDIO_KEYS: &[&str] = &["command", "args", "env", "cwd"];
const JSON_HTTP_KEYS: &[&str] = &["url", "headers"];

/// The JSON entry for clients with a JSON config (`mcpServers`/`servers`),
/// and the keys an existing entry must lose.
fn json_entry(client: McpClient, transport: &Transport) -> (Value, &'static [&'static str]) {
    let typed = matches!(client, McpClient::ClaudeCode | McpClient::Vscode);
    match transport {
        Transport::Stdio { command, args } => {
            let mut entry = json!({ "command": command, "args": args });
            if typed {
                entry["type"] = json!("stdio");
            }
            (entry, JSON_HTTP_KEYS)
        }
        Transport::Http { url, token } => {
            let mut entry =
                json!({ "url": url, "headers": { "Authorization": Transport::auth(token) } });
            if typed || client == McpClient::Generic || client == McpClient::ClaudeDesktop {
                entry["type"] = json!("http");
            }
            (entry, STDIO_KEYS)
        }
    }
}

/// The TOML keys of `[mcp_servers.dispatcher]` for Codex and Grok Build, and
/// the keys an existing table must lose.
fn toml_entry(
    client: McpClient,
    transport: &Transport,
) -> (Vec<(&'static str, toml_edit::Value)>, Vec<&'static str>) {
    match transport {
        Transport::Stdio { command, args } => (
            vec![
                ("command", toml_edit::Value::from(command.as_str())),
                (
                    "args",
                    toml_edit::Value::Array(args.iter().map(String::as_str).collect()),
                ),
            ],
            vec!["url", "headers", "http_headers", "bearer_token_env_var"],
        ),
        Transport::Http { url, token } => {
            // Codex calls static headers `http_headers`, Grok `headers`.
            let headers_key = if client == McpClient::Codex {
                "http_headers"
            } else {
                "headers"
            };
            let mut headers = toml_edit::InlineTable::new();
            headers.insert("Authorization", Transport::auth(token).into());
            (
                vec![
                    ("url", toml_edit::Value::from(url.as_str())),
                    (headers_key, toml_edit::Value::InlineTable(headers)),
                ],
                STDIO_KEYS.to_vec(),
            )
        }
    }
}

fn mcp_servers_json(entry: Value) -> String {
    let config = json!({ "mcpServers": { SERVER_NAME: entry } });
    // Serializing a `Value` can't fail.
    let mut text = serde_json::to_string_pretty(&config).unwrap_or_default();
    text.push('\n');
    text
}

/// The printed snippet for `client`.
pub fn snippet(client: McpClient, transport: &Transport) -> Snippet {
    let http = matches!(transport, Transport::Http { .. });
    let token_warning = if http {
        " (it contains the token: don't commit it)"
    } else {
        ""
    };
    let (entry, _) = json_entry(client, transport);
    match client {
        McpClient::ClaudeCode => {
            let command = claude_add_args(transport, "user");
            let command: Vec<String> = std::iter::once("claude".to_owned())
                .chain(command)
                .map(|a| shell_quote(&a))
                .collect();
            Snippet {
                hint: Some(format!(
                    "# Run this (or `--apply`), or put the JSON in .mcp.json at the project \
                     root{token_warning}:"
                )),
                text: format!("{}\n\n{}", command.join(" "), mcp_servers_json(entry)),
            }
        }
        McpClient::Codex | McpClient::Grok => {
            let (keys, _) = toml_entry(client, transport);
            let text = toml_upsert("", "mcp_servers", SERVER_NAME, &keys, &[]).unwrap_or_default();
            let file = if client == McpClient::Codex {
                "~/.codex/config.toml (or .codex/config.toml in a trusted project)"
            } else {
                "~/.grok/config.toml (or .grok/config.toml in a project)"
            };
            Snippet {
                hint: Some(format!(
                    "# Add to {file}{token_warning}, or run this command with --apply:"
                )),
                text,
            }
        }
        McpClient::Cursor => Snippet {
            hint: Some(format!(
                "# Add to ~/.cursor/mcp.json (or .cursor/mcp.json in a project){token_warning}:"
            )),
            text: mcp_servers_json(entry),
        },
        McpClient::Vscode => {
            let config = json!({ "servers": { SERVER_NAME: entry } });
            let mut text = serde_json::to_string_pretty(&config).unwrap_or_default();
            text.push('\n');
            Snippet {
                hint: Some(format!(
                    "# Add to .vscode/mcp.json in the workspace{token_warning}:"
                )),
                text,
            }
        }
        McpClient::ClaudeDesktop if http => Snippet {
            hint: Some(
                "# Claude Desktop's config file only launches stdio servers; use \
                 `dispatch mcp config --client claude-desktop` (stdio, through the same daemon). \
                 For reference, the HTTP endpoint:"
                    .to_owned(),
            ),
            text: mcp_servers_json(entry),
        },
        McpClient::ClaudeDesktop => Snippet {
            hint: Some(
                "# Add to claude_desktop_config.json (Settings > Developer > Edit Config), \
                 then restart Claude Desktop:"
                    .to_owned(),
            ),
            text: mcp_servers_json(entry),
        },
        McpClient::Generic => Snippet {
            hint: None,
            text: mcp_servers_json(entry),
        },
    }
}

/// `claude` arguments that add the server in `scope`.
fn claude_add_args(transport: &Transport, scope: &str) -> Vec<String> {
    let mut args: Vec<String> = ["mcp", "add", "--scope", scope]
        .into_iter()
        .map(str::to_owned)
        .collect();
    match transport {
        Transport::Stdio {
            command,
            args: mcp_args,
        } => {
            args.extend([SERVER_NAME.to_owned(), "--".to_owned(), command.clone()]);
            args.extend(mcp_args.iter().cloned());
        }
        Transport::Http { url, token } => {
            args.extend([
                "--transport".to_owned(),
                "http".to_owned(),
                SERVER_NAME.to_owned(),
                url.clone(),
                "--header".to_owned(),
                format!("Authorization: {}", Transport::auth(token)),
            ]);
        }
    }
    args
}

/// Whether `existing` has every key of `wanted` with the same value.
fn entry_matches(existing: &Value, wanted: &Value) -> bool {
    match (existing, wanted) {
        (Value::Object(have), Value::Object(want)) => {
            want.iter().all(|(k, v)| have.get(k) == Some(v))
        }
        _ => false,
    }
}

/// The file `--apply` edits for a file-configured client.
fn config_file(
    client: McpClient,
    project: bool,
    env: &HarnessEnv,
) -> Result<(PathBuf, Format), Exit> {
    let p = &env.project;
    Ok(match (client, project) {
        (McpClient::ClaudeCode, true) => (p.join(".mcp.json"), Format::Json("mcpServers")),
        (McpClient::ClaudeCode, false) => (env.claude_json(), Format::Json("mcpServers")),
        (McpClient::Codex, true) => (p.join(".codex/config.toml"), Format::Toml),
        (McpClient::Codex, false) => (env.codex_dir().join("config.toml"), Format::Toml),
        (McpClient::Grok, true) => (p.join(".grok/config.toml"), Format::Toml),
        (McpClient::Grok, false) => (env.grok_dir().join("config.toml"), Format::Toml),
        (McpClient::Cursor, true) => (p.join(".cursor/mcp.json"), Format::Json("mcpServers")),
        (McpClient::Cursor, false) => (
            env.cursor_dir().join("mcp.json"),
            Format::Json("mcpServers"),
        ),
        (McpClient::Vscode, true) => (p.join(".vscode/mcp.json"), Format::Json("servers")),
        (McpClient::Vscode, false) => {
            return Err(Exit::usage(
                "VS Code reads MCP servers per workspace: add --project to write \
                 .vscode/mcp.json in this project",
            ));
        }
        (McpClient::ClaudeDesktop, false) => {
            (env.claude_desktop_config(), Format::Json("mcpServers"))
        }
        (McpClient::ClaudeDesktop, true) => {
            return Err(Exit::usage(
                "Claude Desktop has no project config: drop --project",
            ));
        }
        (McpClient::Generic, _) => {
            return Err(Exit::usage(
                "--apply needs a known client: --client claude-code|codex|grok|cursor|vscode|\
                 claude-desktop (generic only prints)",
            ));
        }
    })
}

#[derive(Debug, Clone, Copy)]
enum Format {
    /// JSON with servers under this key.
    Json(&'static str),
    /// TOML `[mcp_servers.<name>]`.
    Toml,
}

/// What `--apply` would do for `client`.
pub fn plan_apply(
    client: McpClient,
    transport: &Transport,
    project: bool,
    env: &HarnessEnv,
) -> anyhow::Result<Plan> {
    if client == McpClient::ClaudeDesktop && matches!(transport, Transport::Http { .. }) {
        return Err(Exit::usage(
            "Claude Desktop's config file only launches stdio servers: drop --http",
        )
        .into());
    }
    let (path, format) = config_file(client, project, env)?;
    let mut plan = Plan::default();
    if matches!(transport, Transport::Http { .. }) {
        plan.notes.push(
            "note: the daemon must serve MCP over HTTP (`dispatch daemon run --mcp-http`), \
             and the config holds its token"
                .to_owned(),
        );
        if project {
            plan.notes.push(format!(
                "note: don't commit {} (it has the token)",
                path.display()
            ));
        }
    }

    // The claude CLI takes headers on its command line, where other users
    // can see them (`ps`): with --http (a token) the file is written instead.
    if client == McpClient::ClaudeCode
        && let Transport::Stdio { .. } = transport
        && let Some(claude) = env.find_program("claude")
    {
        plan_claude_cli(&mut plan, &claude, transport, project, env, &path)?;
        return Ok(plan);
    }

    let private = matches!(transport, Transport::Http { .. });
    let shown = path.display().to_string();
    let transform: Transform = match format {
        Format::Json(outer) => {
            let (entry, drop) = json_entry(client, transport);
            Box::new(move |before: Option<&str>| {
                let text = before.unwrap_or("");
                match json_upsert(text, outer, SERVER_NAME, &entry, drop)
                    .map_err(|e| Exit::usage(format!("cannot edit {shown}: {e}")))?
                {
                    JsonEdit::Unchanged => Ok(text.to_owned()),
                    JsonEdit::Changed(after) => Ok(after),
                }
            })
        }
        Format::Toml => {
            let (keys, drop) = toml_entry(client, transport);
            Box::new(move |before: Option<&str>| {
                Ok(toml_upsert(
                    before.unwrap_or(""),
                    "mcp_servers",
                    SERVER_NAME,
                    &keys,
                    &drop,
                )
                .map_err(|e| Exit::usage(format!("cannot edit {shown}: {e:#}")))?)
            })
        }
    };
    let up_to_date = format!(
        "{} already has the {SERVER_NAME} server ({})",
        label(client),
        path.display()
    );
    plan.write(path, private, up_to_date, transform)?;
    Ok(plan)
}

/// Claude Code with its CLI: `claude mcp add`, after `claude mcp remove`
/// when a different `dispatcher` entry exists.
fn plan_claude_cli(
    plan: &mut Plan,
    claude: &Path,
    transport: &Transport,
    project: bool,
    env: &HarnessEnv,
    path: &Path,
) -> anyhow::Result<()> {
    let scope = if project { "project" } else { "user" };
    let (wanted, _) = json_entry(McpClient::ClaudeCode, transport);
    let existing = read_optional(path)?
        .as_deref()
        .and_then(|text| json_get(text, "mcpServers", SERVER_NAME));
    if existing.as_ref().is_some_and(|e| entry_matches(e, &wanted)) {
        plan.up_to_date.push(format!(
            "Claude Code already has the {SERVER_NAME} server ({scope} scope, {})",
            path.display()
        ));
        return Ok(());
    }
    // `claude mcp add --scope project` writes .mcp.json in its working
    // directory.
    let cwd = project.then(|| env.project.clone());
    let mut failure_hint = None;
    if let Some(old) = &existing {
        plan.changes.push(Change::Run {
            program: claude.to_path_buf(),
            args: ["mcp", "remove", "--scope", scope, SERVER_NAME]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            cwd: cwd.clone(),
            failure_hint: None,
        });
        failure_hint = Some(format!(
            "the previous {SERVER_NAME} entry was already removed; restore it with: \
             claude mcp add-json --scope {scope} {SERVER_NAME} {}",
            shell_quote(&old.to_string())
        ));
    }
    plan.changes.push(Change::Run {
        program: claude.to_path_buf(),
        args: claude_add_args(transport, scope),
        cwd,
        failure_hint,
    });
    plan.after
        .push("Claude Code picks it up in new sessions (`/mcp` shows it).".to_owned());
    Ok(())
}

fn label(client: McpClient) -> &'static str {
    match client {
        McpClient::ClaudeCode => "Claude Code",
        McpClient::Codex => "Codex",
        McpClient::Grok => "Grok Build",
        McpClient::Cursor => "Cursor",
        McpClient::Vscode => "VS Code",
        McpClient::ClaudeDesktop => "Claude Desktop",
        McpClient::Generic => "the client",
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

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
