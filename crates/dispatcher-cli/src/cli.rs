//! Command-line definitions (clap derive). Add a subcommand by adding a
//! variant to [`Command`] and a module under `commands/`.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use dispatcher_protocol::{SOCKET_PATH_ENV, default_socket_path};
use tracing::level_filters::LevelFilter;

use crate::commands::daemon::DaemonArgs;

/// Dispatcher from the command line.
#[derive(Debug, Parser)]
#[command(name = "dispatch", version, about, propagate_version = true)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    #[command(subcommand)]
    pub command: Command,
}

/// Flags every subcommand accepts.
#[derive(Debug, Clone, Args)]
pub struct GlobalArgs {
    /// The daemon socket. Defaults to the per-user socket.
    #[arg(long, global = true, env = SOCKET_PATH_ENV, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// More logging on stderr (-v debug, -vv trace). RUST_LOG overrides it.
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
}

impl GlobalArgs {
    /// `--socket`, `$DISPATCHER_SOCKET`, or the per-user default.
    pub fn socket_path(&self) -> anyhow::Result<PathBuf> {
        match &self.socket {
            Some(path) => Ok(path.clone()),
            None => Ok(default_socket_path()?),
        }
    }

    /// The log level: `base` raised one step per `-v`.
    pub fn log_level(&self, base: LevelFilter) -> LevelFilter {
        let levels = [
            LevelFilter::ERROR,
            LevelFilter::WARN,
            LevelFilter::INFO,
            LevelFilter::DEBUG,
            LevelFilter::TRACE,
        ];
        let start = levels.iter().position(|l| *l == base).unwrap_or(1);
        levels[(start + usize::from(self.verbose)).min(levels.len() - 1)]
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Manage the background daemon.
    Daemon(DaemonArgs),
}
