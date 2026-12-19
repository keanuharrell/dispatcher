//! `quarry daemon run|start|stop|restart|status`: Quarry's per-user daemon
//! (`quarry_daemon`, on `windlass-daemon`). It holds the approvals agents
//! wait for, so `quarry approvals` can answer them. `run` is Quarry's (it
//! builds the registry); the rest is the kernel's (`windlass_cli::daemon`).

use std::net::SocketAddr;
use std::path::Path;

use anyhow::Context;
use clap::{Args, Subcommand};
use quarry_core::QuarryEvent;
use quarry_daemon::{DaemonConfig, DaemonOptions, LogTarget, McpHttpConfig, QUARRY, init_logging};
use tracing::level_filters::LevelFilter;
use windlass_cli::Code;
use windlass_cli::daemon::{IdleTimeout, test_exit_gate};
use windlass_cli::spawn::SpawnOptions;
use windlass_protocol::prepare_socket_dir;

use crate::backend::{app, audit_sink};
use crate::cli::GlobalArgs;
use crate::secrets;

#[derive(Debug, Args)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub command: DaemonCommand,
}

#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Run the daemon in the foreground (`-v` for more logging).
    Run(RunArgs),
    /// Start the daemon in the background (does nothing if it runs).
    #[command(
        after_help = "Examples:\n  quarry daemon start\n  quarry daemon start --idle-timeout never"
    )]
    Start(StartArgs),
    /// Ask the daemon to exit and wait until it has.
    Stop,
    /// Stop the daemon (if it runs), then start it.
    Restart(StartArgs),
    /// Whether the daemon runs, and what it is doing. Exits 3 if it isn't
    /// running.
    Status(StatusArgs),
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Exit after this many seconds without clients or running work, or
    /// `never`. Default: 1800.
    #[arg(long, value_name = "SECS|never")]
    pub idle_timeout: Option<IdleTimeout>,
    /// Log to the log file next to the socket instead of stderr (used by
    /// `daemon start`).
    #[arg(long, hide = true)]
    pub detached: bool,
    /// Also serve MCP over streamable HTTP on this loopback address, with
    /// the bearer token in `mcp-token` next to the socket and an origin
    /// guard (`quarry mcp config --http` writes a client's config). Turns
    /// the idle timeout off unless --idle-timeout is given.
    #[arg(
        long,
        value_name = "ADDR",
        num_args = 0..=1,
        default_missing_value = "127.0.0.1:7378"
    )]
    pub mcp_http: Option<SocketAddr>,
}

#[derive(Debug, Args)]
pub struct StartArgs {
    /// Exit after this many seconds without clients or running work, or
    /// `never`. Default: 1800.
    #[arg(long, value_name = "SECS|never")]
    pub idle_timeout: Option<IdleTimeout>,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Print the `daemon.status` result as JSON, plus `running`, `socket`,
    /// `log` and this quarry's build (`cli`). Not running: `{ running:
    /// false, socket, log, cli }`, exit 3.
    #[arg(long)]
    pub json: bool,
}

pub fn run(global: &GlobalArgs, args: &DaemonArgs) -> anyhow::Result<Code> {
    let socket = global.socket_path()?;
    if let DaemonCommand::Run(run) = &args.command {
        return run_foreground(global, &socket, run);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        match &args.command {
            DaemonCommand::Start(start) => {
                windlass_cli::daemon::start::<QuarryEvent>(
                    app(),
                    &socket,
                    &spawn_options(global, start),
                )
                .await
            }
            DaemonCommand::Restart(start) => {
                windlass_cli::daemon::restart::<QuarryEvent>(
                    app(),
                    &socket,
                    &spawn_options(global, start),
                )
                .await
            }
            DaemonCommand::Stop => windlass_cli::daemon::stop::<QuarryEvent>(app(), &socket).await,
            DaemonCommand::Status(status) => {
                windlass_cli::daemon::status::<QuarryEvent>(
                    app(),
                    &socket,
                    status.json || global.json,
                )
                .await
            }
            DaemonCommand::Run(_) => unreachable!("handled above"),
        }
    })
}

/// The log level for `-v` counts: info, debug, trace.
pub fn log_level(verbose: u8, base: LevelFilter) -> LevelFilter {
    match verbose {
        0 => base,
        1 => LevelFilter::DEBUG,
        _ => LevelFilter::TRACE,
    }
}

fn spawn_options(global: &GlobalArgs, args: &StartArgs) -> SpawnOptions {
    SpawnOptions {
        idle_timeout: args.idle_timeout.map(|t| t.to_string()),
        verbose: global.verbose,
        ..SpawnOptions::default()
    }
}

fn run_foreground(global: &GlobalArgs, socket: &Path, args: &RunArgs) -> anyhow::Result<Code> {
    let mut config = DaemonConfig::new(QUARRY, socket);
    let mcp_http = args.mcp_http.map(|bind| McpHttpConfig::new(bind, socket));
    if mcp_http.is_some() {
        // HTTP clients don't hold a connection, so the idle timer can't see
        // them: keep serving.
        config.idle_timeout = None;
    }
    if let Some(idle) = args.idle_timeout {
        config.idle_timeout = idle.0;
    }
    // Only a daemon started on demand with default settings may be replaced
    // by a client of another build: its replacement has the same settings.
    config.replaceable = args.detached && mcp_http.is_none() && args.idle_timeout.is_none();
    config.exit_gate = test_exit_gate(app());
    let level = log_level(global.verbose, LevelFilter::INFO);
    if args.detached {
        prepare_socket_dir(socket)
            .with_context(|| format!("cannot create the directory for {}", socket.display()))?;
        init_logging(level, LogTarget::File(&config.log_path()))
            .with_context(|| format!("cannot open {}", config.log_path().display()))?;
    } else {
        init_logging(level, LogTarget::Stderr)?;
    }
    // `QUARRY_SECRETS` (`memory`, `env`) and `QUARRY_AUDIT_LOG` apply here
    // too: test and CI daemons never touch the keychain.
    let options = DaemonOptions {
        secrets: secrets::secret_store(),
        known: quarry_daemon::known_workspaces(),
        policy_file: quarry_daemon::policy_path(),
        audit: audit_sink(),
        mcp_http,
    };
    quarry_daemon::run_blocking(config, options)?;
    Ok(Code::OK)
}
