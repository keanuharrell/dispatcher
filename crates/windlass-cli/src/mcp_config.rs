//! MCP client configs (`<program> mcp config [--client C] [--http]
//! [--apply [--project] [--yes]]`): print an MCP client's config for the
//! product's server, or merge it into the client's own config file
//! (formats and paths: [`crate::harness`]).
//!
//! Without `--apply` nothing is written: the snippet goes to stdout and
//! where to paste it to stderr. `--apply` ([`plan_apply`], then
//! [`execute`](crate::edit::execute)) prints a diff (or, for Claude Code
//! with the `claude` CLI on `$PATH`, the `claude mcp add` command it will
//! run), asks on a terminal, and writes. Without a terminal it needs
//! `--yes` and otherwise only prints.
//!
//! The server's name is the identity's
//! [`mcp_server_name`](windlass_protocol::AppIdentity::mcp_server_name);
//! the command line is `<command> mcp [--tools GROUPS]`.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::edit::{
    Change, JsonEdit, Plan, Transform, json_get, json_upsert, read_optional, shell_quote,
    toml_upsert,
};
use crate::harness::HarnessEnv;
use crate::{CliApp, Exit};

/// An MCP client the config can be written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpClient {
    ClaudeCode,
    Codex,
    Grok,
    Cursor,
    Vscode,
    ClaudeDesktop,
    Generic,
}

/// How the client reaches the product.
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

    /// `<command> mcp`, plus `--tools <tools>` when given (leave it out for
    /// the default groups).
    pub fn stdio_with(command: String, tools: Option<String>) -> Self {
        let mut args = vec!["mcp".to_owned()];
        if let Some(tools) = tools {
            args.extend(["--tools".to_owned(), tools]);
        }
        Self::Stdio { command, args }
    }

    /// The endpoint at `url`, plus `?tools=<tools>` when given.
    pub fn http_with(mut url: String, token: String, tools: Option<String>) -> Self {
        if let Some(tools) = tools {
            url.push_str("?tools=");
            url.push_str(&tools);
        }
        Self::Http { url, token }
    }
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

/// The TOML keys of `[mcp_servers.<server>]` for Codex and Grok Build, and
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

fn mcp_servers_json(server: &str, entry: Value) -> String {
    let config = json!({ "mcpServers": { server: entry } });
    // Serializing a `Value` can't fail.
    let mut text = serde_json::to_string_pretty(&config).unwrap_or_default();
    text.push('\n');
    text
}

/// The printed snippet for `client`.
pub fn snippet(app: &CliApp, client: McpClient, transport: &Transport) -> Snippet {
    let server = app.identity.mcp_server_name;
    let program = app.program;
    let http = matches!(transport, Transport::Http { .. });
    let token_warning = if http {
        " (it contains the token: don't commit it)"
    } else {
        ""
    };
    let (entry, _) = json_entry(client, transport);
    match client {
        McpClient::ClaudeCode => {
            let command = claude_add_args(server, transport, "user");
            let command: Vec<String> = std::iter::once("claude".to_owned())
                .chain(command)
                .map(|a| shell_quote(&a))
                .collect();
            Snippet {
                hint: Some(format!(
                    "# Run this (or `--apply`), or put the JSON in .mcp.json at the project \
                     root{token_warning}:"
                )),
                text: format!(
                    "{}\n\n{}",
                    command.join(" "),
                    mcp_servers_json(server, entry)
                ),
            }
        }
        McpClient::Codex | McpClient::Grok => {
            let (keys, _) = toml_entry(client, transport);
            let text = toml_upsert("", "mcp_servers", server, &keys, &[]).unwrap_or_default();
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
            text: mcp_servers_json(server, entry),
        },
        McpClient::Vscode => {
            let config = json!({ "servers": { server: entry } });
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
            hint: Some(format!(
                "# Claude Desktop's config file only launches stdio servers; use \
                 `{program} mcp config --client claude-desktop` (stdio, through the same daemon). \
                 For reference, the HTTP endpoint:"
            )),
            text: mcp_servers_json(server, entry),
        },
        McpClient::ClaudeDesktop => Snippet {
            hint: Some(
                "# Add to claude_desktop_config.json (Settings > Developer > Edit Config), \
                 then restart Claude Desktop:"
                    .to_owned(),
            ),
            text: mcp_servers_json(server, entry),
        },
        McpClient::Generic => Snippet {
            hint: None,
            text: mcp_servers_json(server, entry),
        },
    }
}

/// `claude` arguments that add `server` in `scope`.
fn claude_add_args(server: &str, transport: &Transport, scope: &str) -> Vec<String> {
    let mut args: Vec<String> = ["mcp", "add", "--scope", scope]
        .into_iter()
        .map(str::to_owned)
        .collect();
    match transport {
        Transport::Stdio {
            command,
            args: mcp_args,
        } => {
            args.extend([server.to_owned(), "--".to_owned(), command.clone()]);
            args.extend(mcp_args.iter().cloned());
        }
        Transport::Http { url, token } => {
            args.extend([
                "--transport".to_owned(),
                "http".to_owned(),
                server.to_owned(),
                url.clone(),
                "--header".to_owned(),
                format!("Authorization: {}", Transport::auth(token)),
            ]);
        }
    }
    args
}

/// Whether `existing` has every key of `wanted` with the same value.
pub fn entry_matches(existing: &Value, wanted: &Value) -> bool {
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
    app: &CliApp,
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
    let server = app.identity.mcp_server_name;
    let (path, format) = config_file(client, project, env)?;
    let mut plan = Plan::default();
    if matches!(transport, Transport::Http { .. }) {
        plan.notes.push(format!(
            "note: the daemon must serve MCP over HTTP (`{} daemon run --mcp-http`), \
             and the config holds its token",
            app.program
        ));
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
        plan_claude_cli(&mut plan, server, &claude, transport, project, env, &path)?;
        return Ok(plan);
    }

    let private = matches!(transport, Transport::Http { .. });
    let shown = path.display().to_string();
    let transform: Transform = match format {
        Format::Json(outer) => {
            let (entry, drop) = json_entry(client, transport);
            Box::new(move |before: Option<&str>| {
                let text = before.unwrap_or("");
                match json_upsert(text, outer, server, &entry, drop)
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
                Ok(
                    toml_upsert(before.unwrap_or(""), "mcp_servers", server, &keys, &drop)
                        .map_err(|e| Exit::usage(format!("cannot edit {shown}: {e:#}")))?,
                )
            })
        }
    };
    let up_to_date = format!(
        "{} already has the {server} server ({})",
        label(client),
        path.display()
    );
    plan.write(path, private, up_to_date, transform)?;
    Ok(plan)
}

/// Claude Code with its CLI: `claude mcp add`, after `claude mcp remove`
/// when a different entry of the same name exists.
fn plan_claude_cli(
    plan: &mut Plan,
    server: &str,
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
        .and_then(|text| json_get(text, "mcpServers", server));
    if existing.as_ref().is_some_and(|e| entry_matches(e, &wanted)) {
        plan.up_to_date.push(format!(
            "Claude Code already has the {server} server ({scope} scope, {})",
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
            args: ["mcp", "remove", "--scope", scope, server]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            cwd: cwd.clone(),
            failure_hint: None,
        });
        failure_hint = Some(format!(
            "the previous {server} entry was already removed; restore it with: \
             claude mcp add-json --scope {scope} {server} {}",
            shell_quote(&old.to_string())
        ));
    }
    plan.changes.push(Change::Run {
        program: claude.to_path_buf(),
        args: claude_add_args(server, transport, scope),
        cwd,
        failure_hint,
    });
    plan.after
        .push("Claude Code picks it up in new sessions (`/mcp` shows it).".to_owned());
    Ok(())
}

/// The client's name in messages.
pub fn label(client: McpClient) -> &'static str {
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

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use windlass_protocol::AppIdentity;

    use super::*;

    fn app() -> CliApp {
        CliApp::new(
            AppIdentity::new("notes", "Notes", "NOTES", "0.1.0"),
            "notes",
            "0.1.0",
        )
    }

    #[test]
    fn snippets_use_the_identitys_server_name() {
        let stdio = Transport::stdio_with("/bin/notes".into(), Some("all".into()));
        let s = snippet(&app(), McpClient::ClaudeCode, &stdio);
        assert!(
            s.text
                .starts_with("claude mcp add --scope user notes -- /bin/notes mcp --tools all\n"),
            "{}",
            s.text
        );
        let codex = snippet(&app(), McpClient::Codex, &stdio);
        assert!(
            codex.text.starts_with("[mcp_servers.notes]\n"),
            "{}",
            codex.text
        );
        let http = Transport::http_with("http://127.0.0.1:1/mcp".into(), "t".into(), None);
        let desktop = snippet(&app(), McpClient::ClaudeDesktop, &http);
        assert!(
            desktop
                .hint
                .unwrap()
                .contains("`notes mcp config --client claude-desktop`")
        );
    }

    #[test]
    fn apply_merges_into_a_temp_home() {
        let dir = tempfile::tempdir().unwrap();
        let env = HarnessEnv {
            home: dir.path().join("home"),
            // No `claude` on PATH: the file is written directly.
            path: Some(dir.path().join("bin").into_os_string()),
            claude_config_dir: None,
            codex_home: None,
            grok_home: None,
            project: dir.path().join("project"),
        };
        let stdio = Transport::stdio_with("/bin/notes".into(), None);
        let plan = plan_apply(&app(), McpClient::Cursor, &stdio, false, &env).unwrap();
        assert_eq!(plan.changes.len(), 1);
        assert!(plan_apply(&app(), McpClient::Vscode, &stdio, false, &env).is_err());
    }
}
