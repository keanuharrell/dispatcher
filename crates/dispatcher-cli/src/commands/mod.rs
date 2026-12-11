//! One module per subcommand. Each exposes its clap `Args` and a `run`.

pub mod daemon;

use std::future::Future;

use anyhow::Context;
use dispatcher_daemon::{LogTarget, init_logging};
use tracing::level_filters::LevelFilter;

use crate::cli::GlobalArgs;
use crate::exit::Code;

/// Runs an async command on a fresh tokio runtime, with warnings (more with
/// `-v`) logged to stderr. For commands that talk to the daemon.
pub fn block_on(
    global: &GlobalArgs,
    command: impl Future<Output = anyhow::Result<Code>>,
) -> anyhow::Result<Code> {
    let _ = init_logging(global.log_level(LevelFilter::WARN), LogTarget::Stderr);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the tokio runtime")?;
    runtime.block_on(command)
}
