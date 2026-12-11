//! `dispatch mcp inspect <SERVER>` (ARCHITECTURE.md §8d): what an external
//! MCP server offers (tools with their schemas, resources, prompts), and
//! `--call TOOL [--args JSON]` to call one tool and see the raw exchange.
//!
//! It uses the daemon when one runs (its servers are already connected).
//! Otherwise it starts the servers in this process, waits for the one asked
//! for (`--wait-ms`) and stops them on exit.
//!
//! Exit codes: 0 ok; 1 the server isn't connected or the tool call failed
//! (`isError`); 2 an unknown server or bad `--args`.

use std::sync::Arc;

use clap::Args;
use dispatcher_protocol::Backend;
use serde_json::{Value, json};

use crate::backend::embedded_host_with_mcp_clients;
use crate::cli::GlobalArgs;
use crate::commands::prompt::action_exit;
use crate::commands::{block_on, invoke, open, stdout_is_tty, to_json};
use crate::exit::{Code, Exit};

#[derive(Debug, Args)]
pub struct InspectArgs {
    /// The server's name in mcp.toml.
    pub server: String,
    /// Call this tool (its name on the server) and print the JSON-RPC
    /// request and raw result.
    #[arg(long, value_name = "TOOL")]
    pub call: Option<String>,
    /// The tool's arguments, a JSON object (with --call).
    #[arg(long = "args", value_name = "JSON", requires = "call")]
    pub arguments: Option<String>,
    /// How long to wait for the server to connect, in milliseconds.
    #[arg(long, value_name = "MS", default_value_t = 20_000)]
    pub wait_ms: u64,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn run(global: &GlobalArgs, args: &InspectArgs) -> anyhow::Result<Code> {
    block_on(global, inspect(global, args))
}

async fn inspect(global: &GlobalArgs, args: &InspectArgs) -> anyhow::Result<Code> {
    let arguments: Option<Value> = match &args.arguments {
        Some(text) => {
            let value: Value = serde_json::from_str(text)
                .map_err(|e| Exit::usage(format!("--args is not JSON: {e}")))?;
            if !value.is_object() {
                return Err(Exit::usage("--args must be a JSON object").into());
            }
            Some(value)
        }
        None => None,
    };
    let opened = open(global).await?;
    let backend: Arc<dyn Backend> = if opened.kind.is_daemon() {
        opened.backend
    } else {
        tracing::info!("no daemon: connecting to the MCP servers in this process");
        Arc::new(embedded_host_with_mcp_clients()?)
    };
    let out = invoke(
        &*backend,
        "mcp.inspect",
        json!({ "server": args.server, "wait_ms": args.wait_ms }),
    )
    .await
    .map_err(|e| action_exit(&e))?;

    if let Some(tool) = &args.call {
        let mut input = json!({ "server": args.server, "tool": tool });
        if let Some(arguments) = arguments {
            input["arguments"] = arguments;
        }
        let exchange = invoke(&*backend, "mcp.call", input)
            .await
            .map_err(|e| action_exit(&e))?;
        let code = if exchange["is_error"] == true {
            Code::FAILED
        } else {
            Code::OK
        };
        if args.json {
            println!("{}", to_json(&exchange, stdout_is_tty())?);
        } else {
            println!("→ request\n{}", to_json(&exchange["request"], true)?);
            println!(
                "← result ({} ms{})\n{}",
                exchange["duration_ms"].as_u64().unwrap_or(0),
                if code == Code::OK { "" } else { ", isError" },
                to_json(&exchange["response"], true)?
            );
        }
        return Ok(code);
    }

    if args.json {
        println!("{}", to_json(&out, stdout_is_tty())?);
    } else {
        print_inspection(&out);
    }
    Ok(Code::OK)
}

fn print_inspection(out: &Value) {
    let server = &out["server"];
    println!(
        "{}  {}  {}  {} {}  protocol {}",
        server["name"].as_str().unwrap_or("?"),
        server["status"].as_str().unwrap_or("?"),
        server["kind"].as_str().unwrap_or("?"),
        out["server_info"]["name"].as_str().unwrap_or("?"),
        out["server_info"]["version"].as_str().unwrap_or(""),
        out["protocol_version"].as_str().unwrap_or("?"),
    );
    if let Some(instructions) = out["instructions"].as_str() {
        println!("instructions: {instructions}");
    }
    let tools = out["tools"].as_array().cloned().unwrap_or_default();
    println!("\nTools ({})", tools.len());
    for t in &tools {
        let def = &t["definition"];
        let action = match t["action"].as_str() {
            Some(a) => format!("{a} ({})", t["side_effect"].as_str().unwrap_or("?")),
            None => "not registered".into(),
        };
        println!(
            "  {}  → {action}\n      {}\n      input: {}",
            def["name"].as_str().unwrap_or("?"),
            def["description"].as_str().unwrap_or("").trim(),
            schema_summary(&def["inputSchema"])
        );
    }
    let resources = out["resources"].as_array().cloned().unwrap_or_default();
    println!("\nResources ({})", resources.len());
    for r in &resources {
        println!(
            "  {}  {}  {}",
            r["uri"].as_str().unwrap_or("?"),
            r["name"].as_str().unwrap_or(""),
            r["description"].as_str().unwrap_or("")
        );
    }
    let templates = out["resource_templates"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !templates.is_empty() {
        println!("\nResource templates ({})", templates.len());
        for r in &templates {
            println!(
                "  {}  {}",
                r["uriTemplate"].as_str().unwrap_or("?"),
                r["name"].as_str().unwrap_or("")
            );
        }
    }
    let prompts = out["prompts"].as_array().cloned().unwrap_or_default();
    println!("\nPrompts ({})", prompts.len());
    for p in &prompts {
        let args: Vec<String> = p["arguments"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| {
                format!(
                    "{}{}",
                    a["name"].as_str().unwrap_or("?"),
                    if a["required"] == true { "*" } else { "" }
                )
            })
            .collect();
        println!(
            "  {}({})  {}",
            p["name"].as_str().unwrap_or("?"),
            args.join(", "),
            p["description"].as_str().unwrap_or("")
        );
    }
    for e in out["errors"].as_array().into_iter().flatten() {
        eprintln!("warning: {}", e.as_str().unwrap_or_default());
    }
}

/// `{a: string*, b: number}` from an object schema (`*` = required).
fn schema_summary(schema: &Value) -> String {
    let required: Vec<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let Some(props) = schema["properties"].as_object() else {
        return "{}".into();
    };
    let fields: Vec<String> = props
        .iter()
        .map(|(name, p)| {
            format!(
                "{name}: {}{}",
                p["type"].as_str().unwrap_or("any"),
                if required.contains(&name.as_str()) {
                    "*"
                } else {
                    ""
                }
            )
        })
        .collect();
    format!("{{{}}}", fields.join(", "))
}
