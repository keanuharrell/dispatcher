//! `dispatch daemon run|start|stop|restart|status`.

use std::net::SocketAddr;
use std::path::Path;

use anyhow::Context;
use clap::{Args, Subcommand};
use dispatcher_core::events::Event;
use dispatcher_daemon::{DaemonConfig, LogTarget, McpHttpConfig, init_logging};
use dispatcher_protocol::DISPATCHER;
use tracing::level_filters::LevelFilter;
pub use windlass_cli::daemon::IdleTimeout;
use windlass_protocol::prepare_socket_dir;

use crate::backend::{native_host_exe, secrets_from_env};
use crate::cli::GlobalArgs;
use crate::commands::block_on;
use crate::daemon_spawn::{SpawnOptions, app, local_build};
use crate::exit::Code;

#[derive(Debug, Args)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub command: DaemonCommand,
}

#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Run the daemon in the foreground.
    Run(RunArgs),
    /// Start the daemon in the background (does nothing if it is running).
    Start(StartArgs),
    /// Ask the daemon to exit and wait until it has.
    Stop,
    /// Stop the daemon (if it runs) and start this dispatch's build. Running
    /// jobs are cancelled. The app's Settings window uses this to finish an
    /// update.
    Restart(StartArgs),
    /// Show whether the daemon runs, and what it is doing. Exits 3 if it
    /// isn't running.
    Status(StatusArgs),
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Exit after this many seconds without clients or running jobs, or
    /// `never`. Default: 1800.
    #[arg(long, value_name = "SECS|never")]
    pub idle_timeout: Option<IdleTimeout>,
    /// Log to `daemon.log` next to the socket instead of stderr (used by
    /// `daemon start`).
    #[arg(long, hide = true)]
    pub detached: bool,
    /// Also serve MCP over streamable HTTP on this loopback address
    /// (default 127.0.0.1:7377; port 0 picks one, logged as `mcp http
    /// listening`). Clients need the bearer token in `mcp-token` next to the
    /// socket; `dispatch mcp config --http` prints it. Implies
    /// `--idle-timeout never` unless given.
    #[arg(
        long,
        value_name = "ADDR",
        num_args = 0..=1,
        default_missing_value = "127.0.0.1:7377"
    )]
    pub mcp_http: Option<SocketAddr>,
}

#[derive(Debug, Args)]
pub struct StartArgs {
    /// Exit after this many seconds without clients or running jobs, or
    /// `never`. Default: 1800.
    #[arg(long, value_name = "SECS|never")]
    pub idle_timeout: Option<IdleTimeout>,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Print the raw `daemon.status` result as JSON, plus `running`,
    /// `socket`, `log` (the detached daemon's log file) and a `cli` object:
    /// this dispatch's `version`, `build_id` and `exe`, and how the daemon
    /// compares (`freshness`: current, outdated, newer or unordered). When
    /// it isn't running: `{ running: false, socket, log, cli }`, exit 3.
    #[arg(long)]
    pub json: bool,
}

pub fn run(global: &GlobalArgs, args: &DaemonArgs) -> anyhow::Result<Code> {
    let socket = global.socket_path()?;
    match &args.command {
        DaemonCommand::Run(run) => run_foreground(global, &socket, run),
        DaemonCommand::Start(start) => block_on(
            global,
            windlass_cli::daemon::start::<Event>(app(), &socket, &spawn_options(global, start)),
        ),
        DaemonCommand::Stop => {
            block_on(global, windlass_cli::daemon::stop::<Event>(app(), &socket))
        }
        DaemonCommand::Restart(start) => block_on(
            global,
            windlass_cli::daemon::restart::<Event>(app(), &socket, &spawn_options(global, start)),
        ),
        DaemonCommand::Status(status) => block_on(
            global,
            windlass_cli::daemon::status::<Event>(app(), &socket, status.json),
        ),
    }
}

fn run_foreground(global: &GlobalArgs, socket: &Path, args: &RunArgs) -> anyhow::Result<Code> {
    let mut config = DaemonConfig::for_identity(DISPATCHER, socket);
    if let Some(bind) = args.mcp_http {
        config.mcp_http = Some(McpHttpConfig::new(bind, socket));
        // HTTP clients don't hold a connection, so the idle timer can't see
        // them: keep serving.
        config.idle_timeout = None;
    }
    if let Some(idle) = args.idle_timeout {
        config.idle_timeout = idle.0;
    }
    // Only a daemon started on demand with default settings may be replaced
    // by a client of another build: its replacement has the same settings.
    config.replaceable = args.detached && args.mcp_http.is_none() && args.idle_timeout.is_none();
    config.exit_gate = windlass_cli::daemon::test_exit_gate(app());
    let level = global.log_level(LevelFilter::INFO);
    if args.detached {
        prepare_socket_dir(socket)
            .with_context(|| format!("cannot create the directory for {}", socket.display()))?;
        init_logging(level, LogTarget::File(&config.log_path()))
            .with_context(|| format!("cannot open {}", config.log_path().display()))?;
    } else {
        init_logging(level, LogTarget::Stderr)?;
    }
    // Errors are printed by `crate::run`; a detached daemon's stderr is its
    // log file, so they land there too.
    let secrets = secrets_from_env()?;
    let native_host = native_host_exe().map(|exe| (exe, socket.to_owned()));
    dispatcher_daemon::run_blocking_with(config, |mut builder| {
        // `DISPATCHER_SECRETS=env` or `memory`: tests and CI daemons never
        // touch the keychain.
        if let Some(secrets) = secrets {
            builder = builder.secrets(secrets);
        }
        if let Some((exe, socket)) = native_host {
            builder = builder.native_host(exe, socket);
        }
        builder
    })?;
    Ok(Code::OK)
}

/// How `daemon start` spawns the daemon.
fn spawn_options(global: &GlobalArgs, args: &StartArgs) -> SpawnOptions {
    SpawnOptions {
        idle_timeout: args.idle_timeout.map(|t| t.to_string()),
        verbose: global.verbose,
        ..SpawnOptions::default()
    }
}

/// `dispatch build-id`.
pub fn print_build_id() -> anyhow::Result<Code> {
    println!("{}", serde_json::to_string(&local_build())?);
    Ok(Code::OK)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use windlass_cli::daemon::uptime;

    use super::*;

    #[test]
    fn parses_idle_timeout() {
        assert_eq!("never".parse(), Ok(IdleTimeout(None)));
        assert_eq!("90".parse(), Ok(IdleTimeout(Some(Duration::from_secs(90)))));
        assert!("soon".parse::<IdleTimeout>().is_err());
        assert_eq!(IdleTimeout(Some(Duration::from_secs(5))).to_string(), "5");
    }

    #[test]
    fn formats_uptime() {
        assert_eq!(uptime(Duration::from_secs(6)), "6s");
        assert_eq!(uptime(Duration::from_secs(245)), "4m 5s");
        assert_eq!(uptime(Duration::from_secs(3723)), "1h 2m 3s");
    }
}
