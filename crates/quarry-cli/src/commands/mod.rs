//! Subcommands. Each one invokes actions through the embedded registry
//! (`quarry_core::build`); none reimplements behavior.

pub mod actions;
pub mod call;
pub mod connection;
pub mod init;
pub mod query;
pub mod schema;

use std::path::PathBuf;
use std::sync::Arc;

use quarry_core::Registry;
use quarry_core::audit::JsonlAudit;
use quarry_core::workspace::find_root;
use quarry_core::{Options, WorkspaceHandle};
use serde_json::Value;
use windlass_core::action::{ActionError, Caller, ErrorCode, Invocation};

use crate::agent_caller::{self, Detection};
use crate::cli::{Cli, Command, GlobalArgs};
use crate::exit::{Code, Exit, code_for};
use crate::keychain;
use crate::output;

/// Where the audit log goes, instead of `<state dir>/quarry/audit.jsonl`.
pub const AUDIT_ENV: &str = "QUARRY_AUDIT_LOG";

pub fn run(cli: &Cli) -> anyhow::Result<Code> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let ctx = Ctx::new(&cli.global);
    runtime.block_on(async {
        match &cli.command {
            Command::Init(args) => init::run(&ctx, args).await,
            Command::Connection(args) => connection::run(&ctx, args).await,
            Command::Schema(args) => schema::run(&ctx, args).await,
            Command::Query(args) => query::run(&ctx, args).await,
            Command::Actions(args) => actions::run(&ctx, args),
            Command::Call(args) => call::run(&ctx, args).await,
        }
    })
}

/// What every command needs: the caller, the workspace and the registry.
pub struct Ctx {
    pub json: bool,
    pub detection: Option<Detection>,
    pub caller: Caller,
    pub root: Option<PathBuf>,
    pub registry: Arc<Registry>,
}

impl Ctx {
    fn new(global: &GlobalArgs) -> Self {
        let detection = agent_caller::detected();
        let caller = detection.as_ref().map_or_else(
            || Caller::Cli {
                client: format!("quarry:{}", std::process::id()),
            },
            Detection::caller,
        );
        let root = match &global.workspace {
            Some(dir) => Some(dir.clone()),
            None => std::env::current_dir().ok().and_then(|d| find_root(&d)),
        };
        let audit_path = std::env::var_os(AUDIT_ENV).map(PathBuf::from).or_else(|| {
            dirs::state_dir()
                .or_else(dirs::data_local_dir)
                .map(|d| d.join("quarry").join("audit.jsonl"))
        });
        let registry = quarry_core::build(Options {
            workspace: root
                .clone()
                .map_or_else(WorkspaceHandle::none, WorkspaceHandle::new),
            secrets: keychain::secret_store(),
            audit: audit_path.map(|p| Arc::new(JsonlAudit::new(p)) as _),
        });
        let registry = match registry {
            Ok(registry) => registry,
            // Registration fails only on a bad action definition: a bug.
            Err(e) => {
                eprintln!("quarry: internal error: {e}");
                std::process::exit(1);
            }
        };
        Self {
            json: global.json,
            detection,
            caller,
            root,
            registry,
        }
    }

    /// Invokes `action` as this process's caller.
    pub async fn invoke(&self, action: &str, input: Value) -> Result<Value, ActionError> {
        self.registry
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
    pub fn fail(&self, mut error: ActionError) -> anyhow::Result<Code> {
        if error.code == ErrorCode::ApprovalRequired && self.detection.is_some() {
            error.message = format!(
                "{}\nThe user must approve this, but Quarry can't ask them yet (no daemon or \
                 app). Ask the user to run the same command in their own terminal.",
                error.message
            );
        }
        if self.json {
            eprintln!("{}", output::json(&error)?);
        } else {
            eprintln!("quarry: {}: {}", error.code, error.message);
        }
        Ok(code_for(error.code))
    }

    /// Refuses a command only the user may run when an agent runs it.
    pub fn user_only(&self, command: &str) -> anyhow::Result<()> {
        if let Some(d) = &self.detection {
            return Err(Exit::new(
                Code::FAILED,
                format!(
                    "`{command}` is for the user only, and this looks like {} running quarry \
                     (${} is set). Ask the user to run it in their own terminal; never ask them \
                     to paste a password into this conversation.",
                    d.name(),
                    d.variable
                ),
            )
            .into());
        }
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
