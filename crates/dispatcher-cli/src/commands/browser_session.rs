//! `dispatch browser session start|stop|list`: Dispatcher-controlled Chrome
//! sessions for agent browsing (`browser.session.*`, ARCHITECTURE.md §8d).
//!
//! A session lives in the process that hosts the registry, so these
//! commands (and the page commands in [`super::browser_page`]) use the
//! daemon and start it if needed, like `dispatch agent`. With `--no-daemon`
//! the session ends when the command exits.

use clap::{Args, Subcommand};
use dispatcher_core::action::{ActionError, ErrorCode};
use serde_json::{Value, json};

use crate::backend::{BackendMode, OpenedBackend, open_backend};
use crate::cli::GlobalArgs;
use crate::commands::{block_on, code_for, invoke, stdout_is_tty, to_json};
use crate::daemon_spawn::SpawnOptions;
use crate::exit::{Code, Exit};

#[derive(Debug, Subcommand)]
pub enum SessionCommand {
    /// Launch a Dispatcher-controlled Chrome with its own profile.
    Start(StartArgs),
    /// Close a session's browser (its profile is kept).
    Stop(StopArgs),
    /// The running sessions.
    #[command(alias = "ls")]
    List(JsonFlag),
}

#[derive(Debug, Args)]
pub struct StartArgs {
    /// The profile: its cookies and logins are kept between sessions.
    #[arg(long, default_value = "default")]
    pub profile: String,
    /// No window.
    #[arg(long)]
    pub headless: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct StopArgs {
    /// The session (e.g. s1); optional when one runs.
    pub session: Option<String>,
}

#[derive(Debug, Args)]
pub struct JsonFlag {
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn run(global: &GlobalArgs, command: &SessionCommand) -> anyhow::Result<Code> {
    match command {
        SessionCommand::Start(a) => block_on(global, start(global, a)),
        SessionCommand::Stop(a) => block_on(global, async {
            let input = match &a.session {
                Some(s) => json!({ "session": s }),
                None => json!({}),
            };
            let out = call(global, "browser.session.stop", input).await?;
            println!("stopped {}", out["session"].as_str().unwrap_or("?"));
            Ok(Code::OK)
        }),
        SessionCommand::List(a) => block_on(global, async {
            let out = call(global, "browser.session.list", json!({})).await?;
            if a.json {
                println!("{}", to_json(&out, stdout_is_tty())?);
                return Ok(Code::OK);
            }
            let sessions = out["sessions"].as_array().cloned().unwrap_or_default();
            if sessions.is_empty() {
                println!("no browser session (start one with `dispatch browser session start`)");
            }
            for s in &sessions {
                print_session(s);
            }
            Ok(Code::OK)
        }),
    }
}

/// The daemon (started if needed), unless `--no-daemon`.
pub(crate) async fn open_for_sessions(global: &GlobalArgs) -> anyhow::Result<OpenedBackend> {
    let mode = if global.no_daemon {
        BackendMode::Embedded
    } else {
        BackendMode::Daemon
    };
    let spawn = SpawnOptions {
        verbose: global.verbose,
        ..SpawnOptions::default()
    };
    let opened = open_backend(mode, &global.socket_path()?, &spawn).await?;
    if let crate::backend::BackendKind::Daemon { pid, started: true } = opened.kind {
        eprintln!("started the daemon (pid {pid})");
    }
    Ok(opened)
}

/// Invokes `action` where browser sessions live; an action error becomes
/// the matching exit code.
pub(crate) async fn call(global: &GlobalArgs, action: &str, input: Value) -> anyhow::Result<Value> {
    let opened = open_for_sessions(global).await?;
    invoke(&*opened.backend, action, input)
        .await
        .map_err(|e| browse_error(e).into())
}

/// An action error as an exit; a missing agent browsing action (it is
/// parked, ARCHITECTURE.md §14) says how to turn it on.
pub(crate) fn browse_error(e: ActionError) -> Exit {
    if e.code == ErrorCode::NotFound && e.message.starts_with("no action named") {
        return Exit::new(
            Code::USAGE,
            dispatcher_browser::AGENT_BROWSING_OFF.to_owned(),
        );
    }
    Exit::new(code_for(e.code), e.message)
}

async fn start(global: &GlobalArgs, args: &StartArgs) -> anyhow::Result<Code> {
    let opened = open_for_sessions(global).await?;
    let input = json!({ "profile": args.profile, "headless": args.headless });
    let out = invoke(&*opened.backend, "browser.session.start", input)
        .await
        .map_err(browse_error)?;
    if args.json {
        println!("{}", to_json(&out, stdout_is_tty())?);
    } else {
        print_session(&out);
    }
    if !opened.kind.is_daemon() {
        eprintln!(
            "note: --no-daemon: this browser closes when the command exits; drop --no-daemon to \
             keep it in the daemon"
        );
    }
    Ok(Code::OK)
}

fn print_session(s: &Value) {
    let mode = if s["headless"] == true {
        "headless"
    } else {
        "window"
    };
    println!(
        "{}  {} ({mode}, profile {})  {}",
        s["session"].as_str().unwrap_or("?"),
        s["browser_version"].as_str().unwrap_or("?"),
        s["profile"].as_str().unwrap_or("?"),
        s["url"].as_str().unwrap_or(""),
    );
    let hosts: Vec<&str> = s["approved_hosts"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !hosts.is_empty() {
        println!("    agents approved for: {}", hosts.join(", "));
    }
}
