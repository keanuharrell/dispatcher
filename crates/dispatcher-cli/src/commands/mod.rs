//! One module per subcommand. Each exposes its clap `Args` and a `run`.
//! Shared helpers for commands that invoke actions live here.

pub mod actions;
pub mod agent;
pub mod approval_rules;
pub mod approvals;
pub mod browser;
pub mod browser_capture;
pub mod browser_host;
pub mod browser_page;
pub mod browser_session;
pub mod call;
pub mod completions;
pub mod console;
pub mod daemon;
pub mod docs;
pub mod doctor;
pub mod edit;
pub mod export;
pub mod harness;
pub mod help;
pub mod import;
pub mod init;
pub mod jobs;
pub mod ls;
pub mod mcp;
pub mod mcp_config;
pub mod mcp_servers;
pub mod oneoff;
pub mod open;
pub mod run;
pub mod secret;
pub mod setup;
pub mod skill;
pub mod status;

use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::Context;
use dispatcher_core::action::{ActionError, Caller, ErrorCode, Invocation};
use dispatcher_core::actions::OpenWorkspaceOutput;
use dispatcher_core::find_root;
use dispatcher_daemon::{LogTarget, init_logging};
use dispatcher_protocol::Backend;
use serde_json::{Value, json};
use tracing::level_filters::LevelFilter;

use crate::backend::{BusyDaemon, OpenedBackend, open_backend, open_backend_full};
use crate::cli::GlobalArgs;
use crate::daemon_spawn::SpawnOptions;
use crate::exit::{Code, Exit};

/// Runs an async command on a fresh tokio runtime, with warnings (more with
/// `-v`) logged to stderr. For commands that talk to the daemon.
pub fn block_on(
    global: &GlobalArgs,
    command: impl Future<Output = anyhow::Result<Code>>,
) -> anyhow::Result<Code> {
    let _ = init_logging(global.log_level(LevelFilter::WARN), LogTarget::Stderr);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the tokio runtime")?;
    runtime.block_on(command)
}

/// The backend chosen by the global flags (`--daemon`, `--no-daemon`).
pub async fn open(global: &GlobalArgs) -> anyhow::Result<OpenedBackend> {
    let socket = global.socket_path()?;
    let spawn = SpawnOptions {
        verbose: global.verbose,
        ..SpawnOptions::default()
    };
    open_backend(global.backend_mode(), &socket, &spawn).await
}

/// [`open`] for commands that read state living in the daemon (jobs,
/// browser, MCP servers): an outdated daemon that is busy is kept, with a
/// warning, instead of being bypassed.
pub async fn open_daemon_state(global: &GlobalArgs) -> anyhow::Result<OpenedBackend> {
    let socket = global.socket_path()?;
    let spawn = SpawnOptions {
        verbose: global.verbose,
        ..SpawnOptions::default()
    };
    open_backend_full(
        global.backend_mode(),
        &socket,
        &spawn,
        dispatcher_host::ApprovalMode::default(),
        BusyDaemon::Keep,
    )
    .await
}

/// The caller for in-process invocations: the CLI, or the coding agent
/// running it ([`crate::agent_caller`]). Over the socket the daemon uses
/// the connection's caller whatever this says.
pub fn caller() -> Caller {
    match crate::agent_caller::detected() {
        Some(agent) => agent.caller(),
        None => Caller::Cli {
            client: format!("dispatch-cli/{}", std::process::id()),
        },
    }
}

/// Invokes `action` with `input` as the CLI.
pub async fn invoke(
    backend: &dyn Backend,
    action: &str,
    input: Value,
) -> Result<Value, ActionError> {
    backend
        .invoke(Invocation::new(action, input, caller()))
        .await
}

/// The exit code for an action error: 2 for errors in what the user asked
/// (`invalid_input`, `not_found`), 1 for everything else.
pub fn code_for(code: ErrorCode) -> Code {
    match code {
        ErrorCode::InvalidInput | ErrorCode::NotFound => Code::USAGE,
        _ => Code::FAILED,
    }
}

/// The workspace root: the workspace containing `explicit` if given, else
/// the one containing `cwd`. A usage error if there is none.
pub fn workspace_root(explicit: Option<&Path>, cwd: &Path) -> anyhow::Result<PathBuf> {
    let Some(dir) = explicit else {
        return find_root(cwd).ok_or_else(|| {
            Exit::usage(format!(
                "no Dispatcher workspace here: no dispatcher.toml in {} or any parent. \
                 Pass --workspace DIR, or create one with `dispatch init` \
                 (one-off requests need none: `dispatch get localhost:3000/health`)",
                cwd.display()
            ))
            .into()
        });
    };
    let dir = cwd.join(dir);
    if !dir.exists() {
        return Err(Exit::usage(format!("{} does not exist", dir.display())).into());
    }
    find_root(&dir).ok_or_else(|| {
        Exit::usage(format!(
            "{} is not inside a Dispatcher workspace (no dispatcher.toml); \
             create one with `dispatch init`",
            dir.display()
        ))
        .into()
    })
}

/// `workspace.open` on `root`. Failures are workspace errors (exit 2).
pub async fn open_workspace(
    backend: &dyn Backend,
    root: &Path,
) -> anyhow::Result<OpenWorkspaceOutput> {
    let output = invoke(backend, "workspace.open", json!({ "path": root }))
        .await
        .map_err(|e| {
            Exit::usage(format!(
                "cannot open the workspace at {}: {e}",
                root.display()
            ))
        })?;
    serde_json::from_value(output).context("unexpected workspace.open output")
}

/// Whether stdout is a terminal (pretty JSON, colors).
pub fn stdout_is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal()
}

/// `value` as JSON: indented when `pretty`, one line otherwise.
pub fn to_json(value: &impl serde::Serialize, pretty: bool) -> anyhow::Result<String> {
    Ok(if pretty {
        serde_json::to_string_pretty(value)?
    } else {
        serde_json::to_string(value)?
    })
}
