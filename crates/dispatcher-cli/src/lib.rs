//! The `dispatch` CLI (ARCHITECTURE.md §8), as a library so the binary stays
//! a one-liner and integration tests and other front ends can reuse the
//! helpers.
//!
//! - [`cli`]: the clap definitions (global flags, the command enum).
//! - [`commands`]: one module per subcommand.
//! - [`daemon_spawn`]: finding, starting and connecting to the daemon.
//! - [`backend`]: an `Arc<dyn Backend>` for commands, embedded or remote.
//! - [`exit`]: exit codes.
//! - [`stable_exe`]: an upgrade-proof path to `dispatch` for config files.

pub mod backend;
pub mod cli;
pub mod commands;
pub mod daemon_spawn;
pub mod exit;
pub mod stable_exe;

use std::process::ExitCode;

use crate::cli::{Cli, Command};

/// Runs a parsed command line and returns the process exit code. Errors are
/// printed to stderr.
pub fn run(cli: Cli) -> ExitCode {
    let result = match &cli.command {
        Command::Run(args) => commands::run::run(&cli.global, args),
        Command::Init(args) => commands::init::run(args),
        Command::Actions(args) => commands::actions::run(&cli.global, args),
        Command::Call(args) => commands::call::run(&cli.global, args),
        Command::Import(args) => commands::import::run(&cli.global, args),
        Command::Export(args) => commands::export::run(&cli.global, args),
        Command::Jobs(args) => commands::jobs::run(&cli.global, args),
        Command::Daemon(args) => commands::daemon::run(&cli.global, args),
        Command::Mcp(args) => commands::mcp::run(&cli.global, args),
        Command::Agent(args) => commands::agent::run(&cli.global, args),
        Command::Approvals(args) => commands::approvals::run(&cli.global, args),
        Command::Browser(args) => commands::browser::run(&cli.global, args),
        Command::Docs(args) => commands::docs::run(args),
    };
    match result {
        Ok(code) => code.into(),
        Err(error) => {
            let code = exit::code_of(&error);
            eprintln!("error: {error:#}");
            code.into()
        }
    }
}
