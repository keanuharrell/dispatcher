//! Subcommands. Each one invokes actions through a backend (the daemon, or
//! a registry in this process: [`crate::backend`]); none reimplements
//! behavior.

pub mod actions;
pub mod approvals;
pub mod call;
pub mod connection;
pub mod daemon;
pub mod init;
pub mod mcp;
pub mod policy;
pub mod query;
pub mod schema;
pub mod workspace;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use quarry_core::Quarry;
use quarry_core::workspace::find_root;
use quarry_daemon::QuarryBackend;
use serde_json::Value;
use windlass_core::action::{ActionError, Caller, ErrorCode, Invocation};
use windlass_core::events::Event;
use windlass_protocol::{EventStream, kernel_event};

use windlass_cli::agent::is_unanswerable;
use windlass_cli::{Code, Detection, code_for};

use crate::backend;
use crate::cli::{Cli, Command, GlobalArgs};
use crate::output;

pub fn run(cli: &Cli) -> anyhow::Result<Code> {
    match &cli.command {
        Command::Daemon(args) => return daemon::run(&cli.global, args),
        Command::Mcp(args) => return mcp::run(&cli.global, args),
        _ => {}
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        if let Command::Approvals(args) = &cli.command {
            return approvals::run(&cli.global, args).await;
        }
        let ctx = Ctx::open(&cli.global).await?;
        match &cli.command {
            Command::Init(args) => init::run(&ctx, args).await,
            Command::Connection(args) => connection::run(&ctx, args).await,
            Command::Schema(args) => schema::run(&ctx, args).await,
            Command::Query(args) => query::run(&ctx, args).await,
            Command::Actions(args) => actions::run(&ctx, args).await,
            Command::Call(args) => call::run(&ctx, args).await,
            Command::Workspace(args) => workspace::run(&ctx, args).await,
            Command::Policy(args) => policy::run(&ctx, args).await,
            Command::Daemon(_) | Command::Mcp(_) | Command::Approvals(_) => {
                unreachable!("handled above")
            }
        }
    })
}

/// The workspace: `--workspace` (or `$QUARRY_WORKSPACE`), else the
/// directory with a quarry.toml around the current one. Absolute, so a
/// daemon (whose current directory means nothing here) opens the same one.
pub fn workspace_root(global: &GlobalArgs) -> Option<PathBuf> {
    let root = match &global.workspace {
        Some(dir) => Some(dir.clone()),
        None => std::env::current_dir().ok().and_then(|d| find_root(&d)),
    }?;
    Some(
        std::fs::canonicalize(&root)
            .or_else(|_| std::path::absolute(&root))
            .unwrap_or(root),
    )
}

/// What every command needs: the caller, the workspace and the backend.
pub struct Ctx {
    pub json: bool,
    pub detection: Option<Detection>,
    pub caller: Caller,
    pub root: Option<PathBuf>,
    pub backend: Arc<QuarryBackend>,
    /// The daemon's pid, or `None` when actions run in this process.
    pub daemon: Option<u32>,
}

impl Ctx {
    async fn open(global: &GlobalArgs) -> anyhow::Result<Self> {
        let detection = backend::detected_agent();
        let caller = detection.as_ref().map_or_else(
            || Caller::Cli {
                client: format!("quarry:{}", std::process::id()),
            },
            Detection::caller,
        );
        let root = workspace_root(global);
        let socket = global.socket_path()?;
        let opened = backend::open(global.mode(), &socket, root.as_deref(), global.verbose).await?;
        Ok(Self {
            json: global.json,
            detection,
            caller,
            root,
            backend: opened.backend,
            daemon: opened.daemon,
        })
    }

    /// The workspace root, if one was found.
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Invokes `action` as this process's caller (in the daemon, the
    /// connection's caller, which is the same). An agent's call that waits
    /// for an approval says so on stderr.
    pub async fn invoke(&self, action: &str, input: Value) -> Result<Value, ActionError> {
        let notice = if self.daemon.is_some() && self.detection.is_some() {
            match self.backend.subscribe().await {
                Ok(stream) => Some(tokio::spawn(print_waits(
                    stream,
                    self.caller.clone(),
                    action.to_owned(),
                ))),
                Err(_) => None,
            }
        } else {
            None
        };
        let result = self
            .backend
            .invoke(Invocation::new(action, input, self.caller.clone()))
            .await;
        if let Some(task) = notice {
            task.abort();
        }
        result
    }

    /// `error` with what an agent should tell the user, when an approval
    /// was needed and nobody could give it.
    pub fn explain(&self, mut error: ActionError) -> ActionError {
        if error.code == ErrorCode::ApprovalRequired && self.detection.is_some() {
            error.message = format!(
                "{}\nThe user must approve this, but no Quarry daemon is running to ask them \
                 (this call ran in-process). Ask the user to run `quarry daemon start` and \
                 `quarry approvals watch` in a terminal of their own, then retry.",
                error.message
            );
        }
        error
    }

    /// Prints `value` as JSON when `--json`, else `text(value)`.
    pub fn print<T: serde::de::DeserializeOwned>(
        &self,
        value: &Value,
        text: impl FnOnce(&T) -> String,
    ) -> anyhow::Result<Code> {
        if self.json {
            println!("{}", output::json(value)?);
        } else {
            let typed: T = serde_json::from_value(value.clone())?;
            println!("{}", text(&typed));
        }
        Ok(Code::OK)
    }

    /// Reports an action error: JSON on stderr with `--json`, a line
    /// otherwise; returns the exit code. An agent's call that needed an
    /// approval says what to tell the user.
    pub fn fail(&self, error: ActionError) -> anyhow::Result<Code> {
        let code = code_for_error(&error);
        let error = self.explain(error);
        if self.json {
            eprintln!("{}", output::json(&error)?);
        } else {
            eprintln!("quarry: {}: {}", error.code, error.message);
        }
        Ok(code)
    }

    /// Refuses a command only the user may run when an agent runs it.
    pub fn user_only(&self, command: &str) -> anyhow::Result<()> {
        windlass_cli::user_only(self.detection.as_ref(), "quarry", command)?;
        Ok(())
    }
}

/// The exit code of an action error: 3 for an approval nobody could
/// answer (in-process there is no one to ask; through the daemon nobody
/// was watching), else the kernel's mapping (2 for `invalid_input` and
/// `not_found`, 1 for the rest).
pub fn code_for_error(error: &ActionError) -> Code {
    if error.code == ErrorCode::ApprovalRequired || is_unanswerable::<Quarry>(error) {
        Code::APPROVAL_NEEDED
    } else {
        code_for(error.code)
    }
}

/// Runs an action and prints its output; errors become exit codes.
pub async fn invoke_and_print<T>(
    ctx: &Ctx,
    action: &str,
    input: Value,
    text: impl FnOnce(&T) -> String,
) -> anyhow::Result<Code>
where
    T: serde::de::DeserializeOwned,
{
    match ctx.invoke(action, input).await {
        Ok(value) => ctx.print(&value, text),
        Err(error) => ctx.fail(error),
    }
}

/// Prints `waiting for the user's approval ...` once per approval this
/// caller raises for `action`.
async fn print_waits(
    mut stream: EventStream<quarry_core::QuarryEvent>,
    caller: Caller,
    action: String,
) {
    let mut seen = std::collections::HashSet::new();
    while let Some(event) = stream.next().await {
        let Ok(event) = event else { continue };
        if let Some(Event::ApprovalRequested {
            approval_id,
            caller: who,
            action: what,
            ..
        }) = kernel_event(&event)
            && who == caller
            && what == action
            && seen.insert(approval_id.clone())
        {
            eprintln!(
                "waiting for the user's approval ({approval_id}) in `quarry approvals watch`..."
            );
        }
    }
}
