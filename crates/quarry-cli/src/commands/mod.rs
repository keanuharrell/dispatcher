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
pub mod setup;
pub mod workspace;

use std::path::{Path, PathBuf};

use quarry_core::QuarryEvent;
use quarry_core::workspace::find_root;
use serde_json::Value;
use windlass_cli::agent::approval_was_unanswerable;
use windlass_cli::backend::DynBackend;
use windlass_cli::{Code, Detection, code_for};
use windlass_core::action::{ActionError, Caller, ErrorCode, Invocation};

use crate::backend::{self, app};
use crate::cli::{Cli, Command, GlobalArgs};
use crate::output;

pub fn run(cli: &Cli) -> anyhow::Result<Code> {
    match &cli.command {
        Command::Daemon(args) => return daemon::run(&cli.global, args),
        Command::Mcp(args) => return mcp::run(&cli.global, args),
        Command::Setup(args) => return setup::run(args),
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
            Command::Daemon(_) | Command::Mcp(_) | Command::Setup(_) | Command::Approvals(_) => {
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
    pub detection: Option<&'static Detection>,
    pub caller: Caller,
    pub root: Option<PathBuf>,
    pub backend: DynBackend<QuarryEvent>,
}

impl Ctx {
    async fn open(global: &GlobalArgs) -> anyhow::Result<Self> {
        let app = app();
        let root = workspace_root(global);
        let socket = global.socket_path()?;
        let opened = backend::open(global.mode(), &socket, root.as_deref(), global.verbose).await?;
        Ok(Self {
            json: global.json,
            detection: app.detected(),
            caller: app.caller(),
            root,
            backend: opened.backend,
        })
    }

    /// The workspace root, if one was found.
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Invokes `action` as this process's caller (in the daemon, the
    /// connection's caller, which is the same). An agent's call that waits
    /// for an approval says so on stderr (`AgentCliBackend`).
    pub async fn invoke(&self, action: &str, input: Value) -> Result<Value, ActionError> {
        self.backend
            .invoke(Invocation::new(action, input, self.caller.clone()))
            .await
    }

    /// `error` with what an agent should tell the user, when an approval
    /// was needed and this process had nobody to ask (it ran in-process).
    /// The daemon's "nobody answered" comes rewritten from
    /// `AgentCliBackend`.
    pub fn explain(&self, mut error: ActionError) -> ActionError {
        if error.code == ErrorCode::ApprovalRequired && self.detection.is_some() {
            error.message = format!(
                "{}\nThe user must approve this, {}.",
                error.message,
                app().unanswerable_embedded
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
        windlass_cli::user_only(self.detection, "quarry", command)?;
        Ok(())
    }
}

/// The exit code of an action error: 3 for an approval nobody could
/// answer (in-process there is no one to ask; through the daemon nobody
/// was watching), else the kernel's mapping (2 for `invalid_input` and
/// `not_found`, 1 for the rest).
pub fn code_for_error(error: &ActionError) -> Code {
    if error.code == ErrorCode::ApprovalRequired || approval_was_unanswerable() {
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
