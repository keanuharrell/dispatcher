//! `dispatch mcp servers | reload | add`: the external MCP servers whose
//! tools Dispatcher imports as `mcp.<server>.<tool>` actions
//! (ARCHITECTURE.md §8b, "Client").
//!
//! The servers are connected by the daemon. `servers` and `reload` call the
//! `mcp.servers` / `mcp.reload` actions there; without a daemon, `servers`
//! lists the configured servers as not running. `add` edits `mcp.toml`
//! directly (through `toml_edit`, keeping comments).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

use anyhow::Context;
use clap::Args;
use dispatcher_core::action::ErrorCode;
use dispatcher_mcp::client::{McpConfig, ServerConfig, add_server};
use dispatcher_mcp::dispatcher::default_config_path;
use serde_json::{Value, json};

use crate::cli::GlobalArgs;
use crate::commands::{block_on, code_for, invoke, open_daemon_state, stdout_is_tty, to_json};
use crate::exit::{Code, Exit};

#[derive(Debug, Args)]
pub struct ServersArgs {
    /// Print JSON instead of a table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ReloadArgs {
    /// How long to wait for the servers to connect, in milliseconds.
    #[arg(long, value_name = "MS", default_value_t = 10_000)]
    pub wait_ms: u64,
    /// Print JSON instead of a table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
#[command(group = clap::ArgGroup::new("transport").required(true).args(["url", "command"]))]
pub struct AddArgs {
    /// The server's name, used in action ids (`mcp.<name>.<tool>`).
    pub name: String,
    /// A streamable HTTP server's URL.
    #[arg(long)]
    pub url: Option<String>,
    /// An HTTP header, `NAME=VALUE` (repeatable). Use `{{secret:NAME}}` for
    /// keys, e.g. `Authorization=Bearer {{secret:docs}}`.
    #[arg(long = "header", value_name = "NAME=VALUE", requires = "url")]
    pub headers: Vec<String>,
    /// An environment variable for a stdio server, `NAME=VALUE`
    /// (repeatable); `{{secret:NAME}}` works here too.
    #[arg(long = "env", value_name = "NAME=VALUE", requires = "command")]
    pub env: Vec<String>,
    /// Add it disabled (`enabled = false`).
    #[arg(long)]
    pub disabled: bool,
    /// The config file (default: `$DISPATCHER_MCP_CONFIG`, else
    /// `<config dir>/dispatcher/mcp.toml`).
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// A stdio server's command and arguments, after `--`.
    #[arg(last = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

pub fn servers(global: &GlobalArgs, args: &ServersArgs) -> anyhow::Result<Code> {
    block_on(global, async {
        let opened = open_daemon_state(global).await?;
        let output = match invoke(&*opened.backend, "mcp.servers", json!({})).await {
            Ok(output) => output,
            // An embedded host has no MCP clients: show the config.
            Err(e) if e.code == ErrorCode::NotFound => configured_only()?,
            Err(e) => return Err(Exit::new(code_for(e.code), e.to_string()).into()),
        };
        print_servers(&output, args.json)?;
        Ok(Code::OK)
    })
}

pub fn reload(global: &GlobalArgs, args: &ReloadArgs) -> anyhow::Result<Code> {
    block_on(global, async {
        let opened = open_daemon_state(global).await?;
        let output = invoke(
            &*opened.backend,
            "mcp.reload",
            json!({ "wait_ms": args.wait_ms }),
        )
        .await
        .map_err(|e| match e.code {
            ErrorCode::NotFound => Exit::new(
                Code::NOT_RUNNING,
                "MCP servers are connected by the daemon, which isn't running; start it with \
                     `dispatch daemon start`",
            ),
            code => Exit::new(code_for(code), e.to_string()),
        })?;
        print_servers(&output, args.json)?;
        Ok(Code::OK)
    })
}

pub fn add(_global: &GlobalArgs, args: &AddArgs) -> anyhow::Result<Code> {
    let path = match &args.config {
        Some(path) => path.clone(),
        None => default_config_path()
            .ok_or_else(|| Exit::usage("no config directory; pass --config PATH"))?,
    };
    let mut server = match (&args.url, args.command.split_first()) {
        (Some(url), _) => {
            let mut server = ServerConfig::http(url.clone());
            server.headers = pairs("--header", &args.headers)?;
            server
        }
        (None, Some((command, rest))) => {
            let mut server = ServerConfig::stdio(command.clone(), rest.to_vec());
            server.env = pairs("--env", &args.env)?;
            server
        }
        (None, None) => return Err(Exit::usage("give --url URL or `-- COMMAND [ARGS...]`").into()),
    };
    server.enabled = !args.disabled;
    add_server(&path, &args.name, &server).map_err(|e| Exit::usage(e.to_string()))?;
    eprintln!(
        "added MCP server `{}` to {}; run `dispatch mcp reload` if the daemon is running",
        args.name,
        path.display()
    );
    Ok(Code::OK)
}

fn pairs(flag: &str, items: &[String]) -> anyhow::Result<BTreeMap<String, String>> {
    items
        .iter()
        .map(|item| {
            item.split_once('=')
                .filter(|(k, _)| !k.trim().is_empty())
                .map(|(k, v)| (k.trim().to_owned(), v.to_owned()))
                .ok_or_else(|| {
                    Exit::usage(format!("{flag} expects NAME=VALUE, got {item:?}")).into()
                })
        })
        .collect()
}

/// `mcp.servers`-shaped output from the config file alone.
fn configured_only() -> anyhow::Result<Value> {
    let path = default_config_path();
    let config = match &path {
        Some(path) => {
            McpConfig::load(path).with_context(|| format!("cannot read {}", path.display()))?
        }
        None => McpConfig::default(),
    };
    let servers: Vec<Value> = config
        .servers
        .iter()
        .map(|(name, entry)| {
            let (kind, status, error) = match entry {
                Ok(server) if !server.enabled => (json!(server.kind()), "disabled", Value::Null),
                Ok(server) => (
                    json!(server.kind()),
                    "not_running",
                    json!("the daemon isn't running"),
                ),
                Err(error) => (
                    Value::Null,
                    "failed",
                    json!(format!("invalid config: {error}")),
                ),
            };
            json!({ "name": name, "kind": kind, "status": status, "error": error, "tool_count": 0 })
        })
        .collect();
    Ok(json!({
        "config_path": path.map(|p| p.display().to_string()),
        "servers": servers,
    }))
}

fn print_servers(output: &Value, json: bool) -> anyhow::Result<()> {
    let mut out = std::io::stdout().lock();
    if json {
        writeln!(out, "{}", to_json(output, stdout_is_tty())?)?;
        return Ok(());
    }
    let servers = output["servers"].as_array().cloned().unwrap_or_default();
    if servers.is_empty() {
        let path = output["config_path"].as_str().unwrap_or("mcp.toml");
        writeln!(
            out,
            "no MCP servers configured in {path}; add one with `dispatch mcp add`"
        )?;
        return Ok(());
    }
    let text = |v: &Value| match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let rows: Vec<[String; 5]> = servers
        .iter()
        .map(|s| {
            [
                text(&s["name"]),
                text(&s["kind"]),
                text(&s["status"]),
                text(&s["tool_count"]),
                text(&s["error"]),
            ]
        })
        .collect();
    let header = ["NAME", "KIND", "STATUS", "TOOLS", "ERROR"];
    let widths: Vec<usize> = (0..4)
        .map(|i| {
            rows.iter()
                .map(|r| r[i].len())
                .max()
                .unwrap_or(0)
                .max(header[i].len())
        })
        .collect();
    let line = |cells: [&str; 5]| {
        format!(
            "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {}",
            cells[0],
            cells[1],
            cells[2],
            cells[3],
            cells[4],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
        )
        .trim_end()
        .to_owned()
    };
    writeln!(out, "{}", line(header))?;
    for r in &rows {
        writeln!(out, "{}", line([&r[0], &r[1], &r[2], &r[3], &r[4]]))?;
    }
    Ok(())
}
