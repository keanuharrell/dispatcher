//! Subcommands. Each one invokes actions through a backend (the daemon, or
//! a registry in this process: [`crate::backend`]); none reimplements
//! behavior. The standard ones (`daemon`, `approvals`, `mcp`, `actions`,
//! `call`, `setup`, `completions`) are the kernel's.

pub mod connection;
pub mod init;
pub mod policy;
pub mod query;
pub mod schema;
pub mod workspace;

use std::path::{Path, PathBuf};

use quarry_core::QuarryEvent;
use quarry_core::workspace::find_root;
use serde_json::Value;
use windlass_cli::backend::DynBackend;
use windlass_cli::{Code, Detection};
use windlass_core::action::{ActionError, Caller, Invocation};

use crate::backend::{QuarryApp, app};
use crate::cli::{Cli, Command, GlobalArgs};

pub fn run(cli: &Cli) -> anyhow::Result<Code> {
    let root = workspace_root(&cli.global);
    if let Command::Standard(command) = &cli.command {
        return windlass_cli::commands::run::<_, Cli>(
            &QuarryApp,
            &cli.global.common,
            root,
            command,
        );
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let ctx = Ctx::open(&cli.global, root).await?;
        match &cli.command {
            Command::Init(args) => init::run(&ctx, args).await,
            Command::Connection(args) => connection::run(&ctx, args).await,
            Command::Schema(args) => schema::run(&ctx, args).await,
            Command::Query(args) => query::run(&ctx, args).await,
            Command::Workspace(args) => workspace::run(&ctx, args).await,
            Command::Policy(args) => policy::run(&ctx, args).await,
            Command::Standard(_) => unreachable!("handled above"),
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
    async fn open(global: &GlobalArgs, root: Option<PathBuf>) -> anyhow::Result<Self> {
        let opened =
            windlass_cli::commands::open(&QuarryApp, &global.common, root.as_deref()).await?;
        Ok(Self {
            json: global.common.json,
            detection: app().detected(),
            caller: app().caller(),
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
    /// for an approval says so on stderr, and one nobody can answer says
    /// what to tell the user (`AgentCliBackend`).
    pub async fn invoke(&self, action: &str, input: Value) -> Result<Value, ActionError> {
        self.backend
            .invoke(Invocation::new(action, input, self.caller.clone()))
            .await
    }

    /// Prints `value` as JSON when `--json`, else `text(value)`.
    pub fn print<T: serde::de::DeserializeOwned>(
        &self,
        value: &Value,
        text: impl FnOnce(&T) -> String,
    ) -> anyhow::Result<Code> {
        if self.json {
            println!("{}", windlass_cli::output::json(value)?);
        } else {
            let typed: T = serde_json::from_value(value.clone())?;
            println!("{}", text(&typed));
        }
        Ok(Code::OK)
    }

    /// Reports an action error (JSON on stderr with `--json`, `quarry:
    /// <code>: <message>` otherwise) and returns its exit code: 3 for an
    /// approval nobody could answer.
    pub fn fail(&self, error: ActionError) -> anyhow::Result<Code> {
        windlass_cli::commands::fail(app(), self.json, &error)
    }

    /// Refuses a command only the user may run when an agent runs it.
    pub fn user_only(&self, command: &str) -> anyhow::Result<()> {
        windlass_cli::user_only(self.detection, "quarry", command)?;
        Ok(())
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
