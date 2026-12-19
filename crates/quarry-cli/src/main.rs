//! `quarry`: the command line of Quarry (codename), a database client built
//! on the action kernel. A spike (docs/plans/windlass.md): actions run in
//! the daemon when one runs, else in this process.

use std::process::ExitCode;

use clap::Parser;

mod backend;
mod cli;
mod commands;
mod output;
mod secrets;

fn main() -> ExitCode {
    let cli = cli::Cli::parse();
    let result = commands::run(&cli);
    backend::flush_audit();
    match result {
        Ok(code) => code.into(),
        Err(error) => {
            eprintln!("quarry: {error:#}");
            windlass_cli::code_of(&error).into()
        }
    }
}
