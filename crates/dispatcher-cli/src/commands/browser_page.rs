//! `dispatch browser navigate|snapshot|click|type|screenshot|wait|eval`:
//! drive the page of a Dispatcher browser session (ARCHITECTURE.md §8d).
//! The same actions Claude Code uses through `dispatch mcp`.

use std::path::PathBuf;

use clap::{Args, ValueEnum};
use serde_json::{Value, json};

use crate::cli::GlobalArgs;
use crate::commands::browser_session::call;
use crate::commands::{block_on, stdout_is_tty, to_json};
use crate::exit::{Code, Exit};

#[derive(Debug, Args)]
pub struct SessionArg {
    /// The browser session (e.g. s1); optional when one runs.
    #[arg(long, short = 's')]
    pub session: Option<String>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Wait {
    Load,
    Domcontentloaded,
    None,
}

#[derive(Debug, Args)]
pub struct NavigateArgs {
    /// An http(s) URL.
    pub url: String,
    /// When to return.
    #[arg(long, value_enum, default_value = "load")]
    pub wait: Wait,
    /// Milliseconds to wait at most.
    #[arg(long)]
    pub timeout: Option<u64>,
    #[command(flatten)]
    pub common: SessionArg,
}

#[derive(Debug, Args)]
pub struct SnapshotArgs {
    /// Longest snapshot in characters (default 12000).
    #[arg(long)]
    pub max_chars: Option<usize>,
    #[command(flatten)]
    pub common: SessionArg,
}

#[derive(Debug, Args)]
pub struct ClickArgs {
    /// An element ref from `snapshot`, e.g. e42.
    #[arg(value_name = "REF")]
    pub element: String,
    #[command(flatten)]
    pub common: SessionArg,
}

#[derive(Debug, Args)]
pub struct TypeArgs {
    /// A text field's ref from `snapshot`, e.g. e57.
    #[arg(value_name = "REF")]
    pub element: String,
    /// The text (never a password: those fields are refused).
    pub text: String,
    /// Empty the field first.
    #[arg(long)]
    pub clear: bool,
    /// Press Enter afterwards.
    #[arg(long)]
    pub submit: bool,
    #[command(flatten)]
    pub common: SessionArg,
}

#[derive(Debug, Args)]
pub struct ScreenshotArgs {
    /// JPEG instead of PNG.
    #[arg(long)]
    pub jpeg: bool,
    /// The whole page, not only what is visible.
    #[arg(long)]
    pub full_page: bool,
    /// Also copy the image here.
    #[arg(long, short = 'o')]
    pub output: Option<PathBuf>,
    #[command(flatten)]
    pub common: SessionArg,
}

#[derive(Debug, Args)]
pub struct WaitArgs {
    /// Text that must appear.
    #[arg(long)]
    pub text: Option<String>,
    /// A CSS selector that must match.
    #[arg(long)]
    pub selector: Option<String>,
    /// A substring of the URL.
    #[arg(long)]
    pub url_contains: Option<String>,
    /// Milliseconds (default 10000).
    #[arg(long)]
    pub timeout: Option<u64>,
    #[command(flatten)]
    pub common: SessionArg,
}

#[derive(Debug, Args)]
pub struct EvalArgs {
    /// A JavaScript expression.
    pub expression: String,
    #[command(flatten)]
    pub common: SessionArg,
}

fn with_session(mut input: Value, common: &SessionArg) -> Value {
    if let Some(s) = &common.session {
        input["session"] = json!(s);
    }
    input
}

/// Calls `action` and prints its JSON, or `human`'s rendering.
fn run_action(
    global: &GlobalArgs,
    action: &'static str,
    input: Value,
    common: &SessionArg,
    human: impl FnOnce(&Value) -> anyhow::Result<()>,
) -> anyhow::Result<Code> {
    let input = with_session(input, common);
    let json = common.json;
    block_on(global, async move {
        let out = call(global, action, input).await?;
        if json {
            println!("{}", to_json(&out, stdout_is_tty())?);
        } else {
            human(&out)?;
        }
        Ok(Code::OK)
    })
}

fn page_line(out: &Value) {
    println!(
        "{}  {}",
        out["url"].as_str().unwrap_or(""),
        out["title"].as_str().unwrap_or("")
    );
}

pub fn navigate(global: &GlobalArgs, a: &NavigateArgs) -> anyhow::Result<Code> {
    let wait = match a.wait {
        Wait::Load => "load",
        Wait::Domcontentloaded => "domcontentloaded",
        Wait::None => "none",
    };
    let mut input = json!({ "url": a.url, "wait": wait });
    if let Some(t) = a.timeout {
        input["timeout_ms"] = json!(t);
    }
    run_action(global, "browser.navigate", input, &a.common, |out| {
        page_line(out);
        if let Some(status) = out["status"].as_u64() {
            println!("status {status}");
        }
        if let Some(hint) = out["hint"].as_str() {
            eprintln!("hint: {hint}");
        }
        Ok(())
    })
}

pub fn snapshot(global: &GlobalArgs, a: &SnapshotArgs) -> anyhow::Result<Code> {
    let mut input = json!({});
    if let Some(m) = a.max_chars {
        input["max_chars"] = json!(m);
    }
    run_action(global, "browser.snapshot", input, &a.common, |out| {
        page_line(out);
        print!("{}", out["snapshot"].as_str().unwrap_or(""));
        if out["truncated"] == true {
            eprintln!("(cut at --max-chars)");
        }
        Ok(())
    })
}

pub fn click(global: &GlobalArgs, a: &ClickArgs) -> anyhow::Result<Code> {
    run_action(
        global,
        "browser.click",
        json!({ "ref": a.element }),
        &a.common,
        |out| {
            page_line(out);
            if out["navigated"] == true {
                eprintln!("the page navigated: take a new snapshot");
            }
            Ok(())
        },
    )
}

pub fn type_text(global: &GlobalArgs, a: &TypeArgs) -> anyhow::Result<Code> {
    let input = json!({ "ref": a.element, "text": a.text, "clear": a.clear, "submit": a.submit });
    run_action(global, "browser.type", input, &a.common, |out| {
        page_line(out);
        Ok(())
    })
}

pub fn screenshot(global: &GlobalArgs, a: &ScreenshotArgs) -> anyhow::Result<Code> {
    let input = json!({
        "format": if a.jpeg { "jpeg" } else { "png" },
        "full_page": a.full_page,
    });
    let output = a.output.clone();
    run_action(global, "browser.screenshot", input, &a.common, move |out| {
        let path = out["path"].as_str().unwrap_or_default();
        match output {
            Some(dest) => {
                std::fs::copy(path, &dest).map_err(|e| {
                    Exit::new(
                        Code::FAILED,
                        format!("cannot copy {path} to {}: {e}", dest.display()),
                    )
                })?;
                println!("{}", dest.display());
            }
            None => println!("{path}"),
        }
        Ok(())
    })
}

pub fn wait(global: &GlobalArgs, a: &WaitArgs) -> anyhow::Result<Code> {
    let mut input = json!({});
    for (key, value) in [
        ("text", &a.text),
        ("selector", &a.selector),
        ("url_contains", &a.url_contains),
    ] {
        if let Some(v) = value {
            input[key] = json!(v);
        }
    }
    if let Some(t) = a.timeout {
        input["timeout_ms"] = json!(t);
    }
    run_action(global, "browser.wait_for", input, &a.common, |out| {
        page_line(out);
        Ok(())
    })
}

pub fn eval(global: &GlobalArgs, a: &EvalArgs) -> anyhow::Result<Code> {
    run_action(
        global,
        "browser.eval",
        json!({ "expression": a.expression }),
        &a.common,
        |out| {
            println!("{}", to_json(&out["value"], stdout_is_tty())?);
            if out["truncated"] == true {
                eprintln!("(cut at 64 KiB)");
            }
            Ok(())
        },
    )
}
