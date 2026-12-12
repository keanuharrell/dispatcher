//! `dispatch`: headless Dispatcher runner. Everything lives in the library
//! (`dispatcher_cli`); this only parses arguments and exits.

use std::process::ExitCode;

fn main() -> ExitCode {
    dispatcher_cli::run(dispatcher_cli::cli::parse())
}
