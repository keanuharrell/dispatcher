//! Command-line definitions (clap derive). One module per subcommand under
//! `commands/`.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::commands::actions::ActionsArgs;
use crate::commands::approvals::ApprovalsArgs;
use crate::commands::call::CallArgs;
use crate::commands::connection::ConnectionArgs;
use crate::commands::daemon::DaemonArgs;
use crate::commands::init::InitArgs;
use crate::commands::mcp::McpArgs;
use crate::commands::policy::PolicyArgs;
use crate::commands::query::QueryArgs;
use crate::commands::schema::SchemaArgs;
use crate::commands::setup::SetupArgs;
use crate::commands::workspace::WorkspaceArgs;

const TOP_EXAMPLES: &str = "Examples:
  quarry init my-db --sqlite app.db
  quarry connection list
  quarry connection add app --engine postgres --host db --database app --user ro --tag prod
  quarry schema describe local
  quarry query run local 'SELECT * FROM users LIMIT 10'
  quarry query run local --file queries/report.sql --json
  quarry query explain local 'SELECT * FROM users WHERE email = $1'
  quarry query save reports/top 'SELECT * FROM users ORDER BY score DESC'
  quarry query list
  quarry call query.run --input '{\"connection\": \"local\", \"sql\": \"SELECT 1\"}'
  quarry daemon start && quarry approvals watch
  quarry policy test query.run '{\"connection\": \"local\", \"sql\": \"DELETE FROM t\"}'
  quarry mcp config --client claude-code --apply
  quarry setup

Agents may read; writes, DDL and SQL Quarry can't classify need the user's
approval, and so does anything on a connection tagged prod (`quarry policy
rules`; add your own rules in policy.toml). Agents may only
use workspaces you created (`quarry init`) or approved (`quarry workspace
add`), at the place you approved them. With the daemon
running (`quarry daemon start`), an agent's call waits for the answer in
`quarry approvals watch`; without it, it exits 3. Passwords come from the OS
keychain (`quarry connection password NAME`) or, in CI, from
QUARRY_SECRET_<CONNECTION>. Exit codes: 0 ok, 1 failed, 2 usage/workspace/not
found, 3 approval needed but nobody can answer, or the daemon is not running.";

/// Quarry (codename): a database client your coding agent can use safely.
#[derive(Debug, Parser)]
#[command(name = "quarry", version, propagate_version = true, after_help = TOP_EXAMPLES)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Args)]
pub struct GlobalArgs {
    /// The workspace directory. Default: found by walking up from the
    /// current directory to a quarry.toml.
    #[arg(
        long,
        short = 'w',
        global = true,
        env = "QUARRY_WORKSPACE",
        value_name = "DIR"
    )]
    pub workspace: Option<PathBuf>,
    /// Print the action's JSON output instead of text.
    #[arg(long, global = true)]
    pub json: bool,
    /// Run actions in the daemon, starting it if needed. Default: the
    /// daemon if one is running, else in this process.
    #[arg(long, global = true, conflicts_with = "no_daemon")]
    pub daemon: bool,
    /// Run actions in this process, even if a daemon is running.
    #[arg(long, global = true)]
    pub no_daemon: bool,
    /// The daemon's socket. Default: $QUARRY_SOCKET, else
    /// ~/Library/Application Support/quarry/quarry.sock on macOS and
    /// $XDG_RUNTIME_DIR/quarry/quarry.sock elsewhere.
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// More logging on stderr (repeat for more).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
}

impl GlobalArgs {
    /// `--socket`, else Quarry's per-user socket.
    pub fn socket_path(&self) -> anyhow::Result<PathBuf> {
        match &self.socket {
            Some(path) => Ok(path.clone()),
            None => Ok(quarry_daemon::QUARRY.default_socket_path()?),
        }
    }

    pub fn mode(&self) -> windlass_cli::backend::BackendMode {
        windlass_cli::backend::BackendMode::from_flags(self.daemon, self.no_daemon)
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a workspace: quarry.toml, connections/, queries/.
    Init(InitArgs),
    /// Approve a workspace for agents (`workspace add`).
    Workspace(WorkspaceArgs),
    /// List, add and test connections; set their passwords.
    Connection(ConnectionArgs),
    /// Describe tables, columns, indexes and foreign keys.
    Schema(SchemaArgs),
    /// Run, explain, save and list SQL.
    Query(QueryArgs),
    /// List every action (`quarry call` invokes one).
    Actions(ActionsArgs),
    /// Invoke any action with JSON input and print its JSON output.
    Call(CallArgs),
    /// Start, stop and inspect the background daemon, where agents' calls
    /// wait for your approval.
    Daemon(DaemonArgs),
    /// Answer the approvals agents and MCP clients wait for (needs the
    /// daemon).
    Approvals(ApprovalsArgs),
    /// List and explain the approval rules agents are held to; add your own
    /// in policy.toml.
    Policy(PolicyArgs),
    /// Serve Quarry to an MCP client over stdio; `mcp config` prints or
    /// writes a client's config.
    Mcp(McpArgs),
    /// Connect the coding agents on this machine to Quarry (MCP configs).
    Setup(SetupArgs),
}
