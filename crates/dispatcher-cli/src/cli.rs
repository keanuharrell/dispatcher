//! Command-line definitions (clap derive). Add a subcommand by adding a
//! variant to [`Command`] and a module under `commands/`.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use dispatcher_protocol::{SOCKET_PATH_ENV, default_socket_path};
use tracing::level_filters::LevelFilter;

use crate::backend::BackendMode;
use crate::commands::actions::ActionsArgs;
use crate::commands::agent::AgentArgs;
use crate::commands::approvals::ApprovalsArgs;
use crate::commands::browser::BrowserArgs;
use crate::commands::call::CallArgs;
use crate::commands::containers::ContainersArgs;
use crate::commands::daemon::DaemonArgs;
use crate::commands::eval::EvalArgs;
use crate::commands::export::ExportArgs;
use crate::commands::images::ImagesArgs;
use crate::commands::import::ImportArgs;
use crate::commands::init::InitArgs;
use crate::commands::jobs::JobsArgs;
use crate::commands::mcp::McpArgs;
use crate::commands::prompt::PromptArgs;
use crate::commands::run::RunArgs;

/// Dispatcher from the command line.
#[derive(Debug, Parser)]
#[command(name = "dispatch", version, about, propagate_version = true)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    #[command(subcommand)]
    pub command: Command,
}

/// Flags every subcommand accepts.
#[derive(Debug, Clone, Args)]
pub struct GlobalArgs {
    /// The daemon socket. Defaults to the per-user socket.
    #[arg(long, global = true, env = SOCKET_PATH_ENV, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// More logging on stderr (-v debug, -vv trace). RUST_LOG overrides it.
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
    /// Run actions in the daemon, starting it if needed. Without this flag
    /// or --no-daemon, a running daemon is used if one answers (so the app
    /// sees CLI sends live), otherwise actions run in this process; with
    /// $CI set, they always run in this process.
    #[arg(long, global = true, conflicts_with = "no_daemon")]
    pub daemon: bool,
    /// Run actions in this process, even if a daemon is running.
    #[arg(long, global = true)]
    pub no_daemon: bool,
}

impl GlobalArgs {
    /// `--daemon`, `--no-daemon`, or auto.
    pub fn backend_mode(&self) -> BackendMode {
        BackendMode::from_flags(self.daemon, self.no_daemon)
    }

    /// `--socket`, `$DISPATCHER_SOCKET`, or the per-user default.
    pub fn socket_path(&self) -> anyhow::Result<PathBuf> {
        match &self.socket {
            Some(path) => Ok(path.clone()),
            None => Ok(default_socket_path()?),
        }
    }

    /// The log level: `base` raised one step per `-v`.
    pub fn log_level(&self, base: LevelFilter) -> LevelFilter {
        let levels = [
            LevelFilter::ERROR,
            LevelFilter::WARN,
            LevelFilter::INFO,
            LevelFilter::DEBUG,
            LevelFilter::TRACE,
        ];
        let start = levels.iter().position(|l| *l == base).unwrap_or(1);
        levels[(start + usize::from(self.verbose)).min(levels.len() - 1)]
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Send requests: by id, file or folder.
    Run(RunArgs),
    /// Create a workspace.
    Init(InitArgs),
    /// List the actions the registry offers.
    Actions(ActionsArgs),
    /// Invoke any action with JSON input.
    Call(CallArgs),
    /// Import requests from a cURL command or a HAR file.
    Import(ImportArgs),
    /// Export a request (as a cURL command).
    Export(ExportArgs),
    /// List, inspect or cancel background jobs (useful with the daemon).
    Jobs(JobsArgs),
    /// Manage the background daemon.
    Daemon(DaemonArgs),
    /// Serve Dispatcher's actions to MCP clients over stdio, or print
    /// client config (`mcp config`).
    Mcp(McpArgs),
    /// Ask the built-in agent (one prompt, stdin, or a REPL); manage its
    /// credentials and sessions.
    Agent(AgentArgs),
    /// Answer approvals agents and MCP clients are waiting for (needs the
    /// daemon).
    Approvals(ApprovalsArgs),
    /// The Chrome extension bridge: status, per-domain consent, capture,
    /// and installing the native-messaging host.
    Browser(BrowserArgs),
    /// Prompt files under prompts/: list, run (streamed), compare models.
    Prompt(PromptArgs),
    /// Eval files under evals/: list, run (exit 1 when an eval fails).
    Eval(EvalArgs),
    /// Docker and Podman containers: list, inspect, start/stop, logs,
    /// stats, exec, run.
    #[command(alias = "container")]
    Containers(ContainersArgs),
    /// Docker and Podman images: list, pull, remove.
    #[command(alias = "image")]
    Images(ImagesArgs),
}
