//! Command-line definitions (clap derive). One module per domain
//! subcommand under `commands/`; the standard ones are the kernel's.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use windlass_cli::commands::StandardCommand;

use crate::commands::connection::ConnectionArgs;
use crate::commands::init::InitArgs;
use crate::commands::policy::PolicyArgs;
use crate::commands::query::QueryArgs;
use crate::commands::schema::SchemaArgs;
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

/// Quarry: a database client your coding agent can use safely.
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
    /// `--json`, `--daemon`, `--no-daemon`, `--socket`, `-v`: the kernel's.
    #[command(flatten)]
    pub common: windlass_cli::commands::GlobalArgs,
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
    /// List and explain the approval rules agents are held to; add your own
    /// in policy.toml.
    Policy(PolicyArgs),
    /// `actions`, `call`, `daemon`, `approvals`, `mcp`, `setup`,
    /// `completions`: the kernel's (`windlass_cli::commands`).
    #[command(flatten)]
    Standard(StandardCommand),
}
