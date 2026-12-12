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
    dispatch(cli).into()
}

/// [`run`], returning our [`exit::Code`] (`dispatch setup` runs steps
/// through it).
pub fn dispatch(cli: Cli) -> exit::Code {
    let global = &cli.global;
    let result = match &cli.command {
        None => commands::status::run(global, &commands::status::StatusArgs { json: cli.json }),
        Some(command) => match command {
            Command::Get(args) => commands::oneoff::run(global, "GET", args),
            Command::Post(args) => commands::oneoff::run(global, "POST", args),
            Command::Put(args) => commands::oneoff::run(global, "PUT", args),
            Command::Patch(args) => commands::oneoff::run(global, "PATCH", args),
            Command::Delete(args) => commands::oneoff::run(global, "DELETE", args),
            Command::Head(args) => commands::oneoff::run(global, "HEAD", args),
            Command::Send(args) => commands::oneoff::run_send(global, args),
            Command::Run(args) => commands::run::run(global, args),
            Command::Ls(args) => commands::ls::run(global, args),
            Command::Init(args) => commands::init::run(global, args),
            Command::Actions(args) => commands::actions::run(global, args),
            Command::Call(args) => commands::call::run(global, args),
            Command::Import(args) => commands::import::run(global, args),
            Command::Export(args) => commands::export::run(global, args),
            Command::Secret(args) => commands::secret::run(global, args),
            Command::Jobs(args) => commands::jobs::run(global, args),
            Command::Daemon(args) => commands::daemon::run(global, args),
            Command::Mcp(args) => commands::mcp::run(global, args),
            Command::Skill(args) => commands::skill::run(args),
            Command::Agent(args) => commands::agent::run(global, args),
            Command::Approvals(args) => commands::approvals::run(global, args),
            Command::Browser(args) => commands::browser::run(global, args),
            Command::Status(args) => commands::status::run(global, args),
            Command::Doctor(args) => commands::doctor::run(global, args),
            Command::Setup(args) => commands::setup::run(global, args),
            Command::Open(args) => commands::open::run(args),
            Command::Help(args) => commands::help::run(args),
            Command::Completions(args) => commands::completions::run(args),
            Command::Docs(args) => commands::docs::run(args),
            Command::BuildId => commands::daemon::print_build_id(),
        },
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            let code = exit::code_of(&error);
            eprintln!("error: {error:#}");
            code
        }
    }
}
