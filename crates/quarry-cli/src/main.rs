//! `quarry`: the command line of Quarry, a database client built
//! on the action kernel. A spike (docs/plans/windlass.md): actions run in
//! the daemon when one runs, else in this process.

use std::process::ExitCode;

mod backend;
mod cli;
mod commands;
mod output;
mod secrets;

fn main() -> ExitCode {
    let cli: cli::Cli = windlass_cli::commands::parse(&backend::QuarryApp);
    windlass_cli::run_main(backend::app(), || commands::run(&cli))
}
