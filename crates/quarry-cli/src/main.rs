//! `quarry`: the command line of Quarry (codename), a database client built
//! on the action kernel. A spike (docs/plans/windlass.md): actions run in
//! the daemon when one runs, else in this process.

use std::process::ExitCode;

use clap::Parser;

mod agent_caller;
mod backend;
mod cli;
mod commands;
mod exit;
mod keychain;
mod output;

fn main() -> ExitCode {
    let cli = cli::Cli::parse();
    match commands::run(&cli) {
        Ok(code) => code.into(),
        Err(error) => {
            eprintln!("quarry: {error:#}");
            exit::code_of(&error).into()
        }
    }
}
