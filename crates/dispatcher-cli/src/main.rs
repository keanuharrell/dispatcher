//! `dispatch`: headless Dispatcher runner. Everything lives in the library
//! (`dispatcher_cli`); this only parses arguments and exits.

use std::process::ExitCode;

use clap::Parser;
use dispatcher_cli::cli::Cli;

fn main() -> ExitCode {
    dispatcher_cli::run(Cli::parse())
}
