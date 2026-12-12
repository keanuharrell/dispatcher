//! `dispatch browser capture start|stop|list|save|clear`: record the
//! requests the browser makes and turn them into workspace requests
//! (`browser.capture.*`, `browser.captures`). Needs the daemon.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::cli::GlobalArgs;
use crate::commands::browser::{call, call_print};
use crate::commands::{
    block_on, invoke, open_daemon_state, open_workspace, stdout_is_tty, to_json, workspace_root,
};
use crate::exit::{Code, Exit};

#[derive(Debug, Subcommand)]
pub enum CaptureCommand {
    /// Start recording (XHR and fetch requests).
    Start(StartArgs),
    /// Stop recording; captures are kept.
    Stop,
    /// List captures: status, method, host and path (credentials are masked;
    /// `--json` has full URLs, headers and bodies).
    List(ListArgs),
    /// Save a capture as a workspace request.
    Save(SaveArgs),
    /// Forget every capture.
    Clear,
}

#[derive(Debug, Args)]
pub struct StartArgs {
    /// Only this domain and its subdomains (repeatable); default every site.
    #[arg(long = "domain", value_name = "DOMAIN")]
    pub domains: Vec<String>,
    /// How many captures to keep (default 500).
    #[arg(long)]
    pub max: Option<usize>,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// At most this many (the newest).
    #[arg(long, default_value_t = 50)]
    pub limit: usize,
    /// Only this domain and its subdomains.
    #[arg(long)]
    pub domain: Option<String>,
    /// Print JSON (with headers and bodies).
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct SaveArgs {
    /// The capture id from `capture list`, e.g. c12.
    pub id: String,
    /// Folder under requests/.
    #[arg(long)]
    pub folder: Option<String>,
    /// Display name (default "<METHOD> <path>").
    #[arg(long)]
    pub name: Option<String>,
    /// The workspace (default: the one around the current directory).
    #[arg(long, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
}

pub fn run(global: &GlobalArgs, command: &CaptureCommand) -> anyhow::Result<Code> {
    match command {
        CaptureCommand::Start(a) => {
            let mut input = json!({ "domains": a.domains });
            if let Some(max) = a.max {
                input["max"] = json!(max);
            }
            block_on(
                global,
                call_print(global, "browser.capture.start", input, false, print_state),
            )
        }
        CaptureCommand::Stop => block_on(
            global,
            call_print(
                global,
                "browser.capture.stop",
                json!({}),
                false,
                print_state,
            ),
        ),
        CaptureCommand::Clear => block_on(global, async {
            let out = call(global, "browser.capture.clear", json!({})).await?;
            println!("cleared {} captures", out["cleared"]);
            Ok(Code::OK)
        }),
        CaptureCommand::List(a) => block_on(global, async {
            let mut input = json!({ "limit": a.limit.clamp(1, 500) });
            if let Some(d) = &a.domain {
                input["domain"] = json!(d);
            }
            let out = call(global, "browser.captures", input).await?;
            if a.json {
                println!("{}", to_json(&out, stdout_is_tty())?);
            } else {
                print_list(&out);
            }
            Ok(Code::OK)
        }),
        CaptureCommand::Save(a) => block_on(global, save(global, a)),
    }
}

async fn save(global: &GlobalArgs, args: &SaveArgs) -> anyhow::Result<Code> {
    let cwd = std::env::current_dir()?;
    let root = workspace_root(args.workspace.as_deref(), &cwd)?;
    let opened = open_daemon_state(global).await?;
    open_workspace(&*opened.backend, &root).await?;
    let mut input = json!({ "capture_id": args.id, "workspace": root });
    if let Some(folder) = &args.folder {
        input["folder"] = json!(folder);
    }
    if let Some(name) = &args.name {
        input["name"] = json!(name);
    }
    let out = invoke(&*opened.backend, "browser.capture.save", input)
        .await
        .map_err(|e| Exit::new(crate::commands::code_for(e.code), e.message))?;
    println!(
        "saved {} as {} ({} {})",
        args.id,
        out["id"].as_str().unwrap_or("?"),
        out["request"]["method"].as_str().unwrap_or("?"),
        out["request"]["url"].as_str().unwrap_or("?"),
    );
    if let Some(coding) = out["body_decoded_from"].as_str() {
        println!("the body was sent {coding}-compressed; it was saved decoded");
    }
    println!("credentials were left out; add them as {{{{variables}}}} if the request needs them");
    for warning in out["warnings"].as_array().into_iter().flatten() {
        if let Some(warning) = warning.as_str() {
            eprintln!("warning: {warning}");
        }
    }
    Ok(Code::OK)
}

fn print_state(out: &Value) {
    let filter: Vec<&str> = out["domains"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let filter = if filter.is_empty() {
        "every site".to_owned()
    } else {
        filter.join(", ")
    };
    if out["active"] == true {
        println!("capturing {filter} in {} browser profile(s)", out["peers"]);
        println!(
            "list with `dispatch browser capture list`, stop with `dispatch browser capture stop`"
        );
    } else {
        println!("capture stopped; {} captured", out["count"]);
    }
}

fn print_list(out: &Value) {
    let captures = out["captures"].as_array().cloned().unwrap_or_default();
    if captures.is_empty() {
        let state = if out["active"] == true { "on" } else { "off" };
        println!("no captures (capture is {state})");
        return;
    }
    let width = stdout_is_tty().then(terminal_width);
    for c in &captures {
        println!("{}", list_line(c, width));
    }
    let total = out["total"].as_u64().unwrap_or(0);
    if total as usize > captures.len() {
        println!("({} of {total}; --limit for more)", captures.len());
    }
    println!("save one with `dispatch browser capture save <id>`");
}

/// The terminal's width: its size, else `$COLUMNS`, else 100.
fn terminal_width() -> usize {
    terminal_size::terminal_size()
        .map(|(w, _)| usize::from(w.0))
        .or_else(|| std::env::var("COLUMNS").ok()?.parse().ok())
        .filter(|w| *w > 0)
        .unwrap_or(100)
}

/// `https://host:8080/a/b?q=1#x` as `host:8080/a/b?…`: the query (often
/// long analytics parameters) and fragment are elided.
fn short_url(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let mut out = rest[..end].to_owned();
    if rest[end..].starts_with('?') && rest.len() > end + 1 {
        out.push_str("?…");
    }
    out
}

/// One line of `capture list`, cut to `width` characters when given.
fn list_line(c: &Value, width: Option<usize>) -> String {
    let status = match (c["status"].as_u64(), c["error"].as_str()) {
        (Some(s), _) => s.to_string(),
        (None, Some(_)) => "ERR".into(),
        (None, None) => "-".into(),
    };
    let line = format!(
        "{:<6} {:<3} {:<6} {}",
        c["id"].as_str().unwrap_or("?"),
        status,
        c["method"].as_str().unwrap_or("?"),
        short_url(c["url"].as_str().unwrap_or("?")),
    );
    match width {
        Some(w) if line.chars().count() > w => {
            let mut cut: String = line.chars().take(w.saturating_sub(1)).collect();
            cut.push('…');
            cut
        }
        _ => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_shortened_to_host_and_path() {
        assert_eq!(
            short_url("https://www.youtube.com/youtubei/v1/next?prettyPrint=false"),
            "www.youtube.com/youtubei/v1/next?…"
        );
        assert_eq!(
            short_url("https://api.example.com:8443/v1/users"),
            "api.example.com:8443/v1/users"
        );
        assert_eq!(short_url("https://example.com/a?"), "example.com/a");
        assert_eq!(short_url("https://example.com/a#frag"), "example.com/a");
        assert_eq!(short_url("https://example.com"), "example.com");
    }

    #[test]
    fn list_lines_elide_queries_and_fit_the_terminal() {
        let c = json!({
            "id": "c11",
            "method": "POST",
            "status": 204,
            "url": format!("https://play.google.com/log?format=json&{}", "x=1&".repeat(500)),
        });
        assert_eq!(
            list_line(&c, None),
            "c11    204 POST   play.google.com/log?…"
        );
        let cut = list_line(&c, Some(24));
        assert_eq!(cut.chars().count(), 24);
        assert_eq!(cut, "c11    204 POST   play.…");

        let failed = json!({"id": "c2", "method": "GET", "error": "net::ERR_FAILED",
                            "url": "https://example.com/x"});
        assert_eq!(
            list_line(&failed, Some(80)),
            "c2     ERR GET    example.com/x"
        );
    }
}
