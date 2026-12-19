//! `quarry daemon run|start|stop|status`: Quarry's per-user daemon
//! (`quarry_daemon`, on `windlass-daemon`). It holds the approvals agents
//! wait for, so `quarry approvals` can answer them.

use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use anyhow::Context;
use clap::{Args, Subcommand};
use quarry_daemon::{DaemonConfig, DaemonOptions, LogTarget, QUARRY, init_logging};
use tracing::level_filters::LevelFilter;
use windlass_protocol::build_info::freshness;
use windlass_protocol::{Freshness, Outcome, prepare_socket_dir};

use crate::backend::{
    SpawnOptions, audit_sink, client_info, connect, connect_or_start, local_build, report,
};
use crate::cli::GlobalArgs;
use crate::secrets;
use windlass_cli::Code;

/// How long `daemon stop` waits for the daemon to let go.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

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

/// `--idle-timeout`: seconds, or `never`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleTimeout(pub Option<Duration>);

impl FromStr for IdleTimeout {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("never") {
            return Ok(Self(None));
        }
        s.parse::<u64>()
            .map(|secs| Self(Some(Duration::from_secs(secs))))
            .map_err(|_| format!("expected a number of seconds or `never`, got {s:?}"))
    }
}

impl fmt::Display for IdleTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(d) => write!(f, "{}", d.as_secs()),
            None => f.write_str("never"),
        }
    }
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
            DaemonCommand::Start(start) => start_daemon(global, &socket, start).await,
            DaemonCommand::Stop => stop_daemon(&socket).await,
            DaemonCommand::Status(status) => show_status(global, &socket, status).await,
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

fn run_foreground(global: &GlobalArgs, socket: &Path, args: &RunArgs) -> anyhow::Result<Code> {
    let mut config = DaemonConfig::new(QUARRY, socket);
    if let Some(idle) = args.idle_timeout {
        config.idle_timeout = idle.0;
    }
    // Only a daemon started on demand with default settings may be replaced
    // by a client of another build: its replacement has the same settings.
    config.replaceable = args.detached && args.idle_timeout.is_none();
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
    };
    quarry_daemon::run_blocking(config, options)?;
    Ok(Code::OK)
}

async fn start_daemon(
    global: &GlobalArgs,
    socket: &Path,
    args: &StartArgs,
) -> anyhow::Result<Code> {
    let options = SpawnOptions {
        idle_timeout: args.idle_timeout.map(|t| t.to_string()),
        verbose: global.verbose,
    };
    let connected = connect_or_start(socket, &options, client_info()).await?;
    report(&connected);
    let pid = connected.init.server.pid;
    if connected.started || matches!(connected.outcome, Outcome::Restarted { .. }) {
        println!("started daemon (pid {pid}) on {}", socket.display());
    } else {
        println!("daemon already running (pid {pid}) on {}", socket.display());
    }
    Ok(Code::OK)
}

async fn stop_daemon(socket: &Path) -> anyhow::Result<Code> {
    let Some((client, init)) = connect(socket).await? else {
        println!("not running");
        return Ok(Code::NOT_RUNNING);
    };
    let pid = init.server.pid;
    // The daemon may close the connection before the reply arrives.
    let _ = client.shutdown().await;
    drop(client);
    let deadline = tokio::time::Instant::now() + STOP_TIMEOUT;
    // The socket goes first; the lock once the daemon has wound down.
    while socket.exists() || quarry_daemon::lock_holder(socket).is_some() {
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!(
                "the daemon (pid {pid}) did not stop within {}s",
                STOP_TIMEOUT.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    println!("stopped daemon (pid {pid})");
    Ok(Code::OK)
}

fn freshness_name(f: Freshness) -> &'static str {
    match f {
        Freshness::Current => "current",
        Freshness::Outdated => "outdated",
        Freshness::Newer => "newer",
        Freshness::Unordered => "unordered",
    }
}

async fn show_status(
    global: &GlobalArgs,
    socket: &Path,
    args: &StatusArgs,
) -> anyhow::Result<Code> {
    let local = local_build();
    let log = quarry_daemon::log_path(socket);
    let cli = serde_json::json!({
        "version": local.version,
        "build_id": local.build_id,
        "exe": local.exe,
    });
    let Some((client, _)) = connect(socket).await? else {
        if args.json || global.json {
            let doc = serde_json::json!({
                "running": false, "socket": socket, "log": log, "cli": cli,
            });
            println!("{}", serde_json::to_string_pretty(&doc)?);
        } else {
            println!("not running");
        }
        return Ok(Code::NOT_RUNNING);
    };
    let status = client.status().await?;
    let fresh = freshness(&local, &status.server);
    if args.json || global.json {
        let mut doc = serde_json::to_value(&status)?;
        doc["running"] = true.into();
        doc["socket"] = serde_json::json!(socket);
        doc["log"] = serde_json::json!(log);
        doc["cli"] = cli;
        doc["cli"]["freshness"] = freshness_name(fresh).into();
        println!("{}", serde_json::to_string_pretty(&doc)?);
        return Ok(Code::OK);
    }
    let server = &status.server;
    println!(
        "running\n  pid       {}\n  version   {}\n  build     {}\n  uptime    {}s\n  socket    {}\n  log       {}\n  clients   {} (including this one)\n  jobs      {} running",
        server.pid,
        server.version,
        server.build_id.as_deref().unwrap_or("unknown"),
        status.uptime_ms / 1000,
        socket.display(),
        log.display(),
        status.clients,
        status.jobs_running,
    );
    if fresh != Freshness::Current {
        println!(
            "  mismatch  this quarry is {} ({}): `quarry daemon stop` to switch",
            local.label(),
            freshness_name(fresh)
        );
    }
    Ok(Code::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_idle_timeout() {
        assert_eq!("never".parse(), Ok(IdleTimeout(None)));
        assert_eq!("90".parse(), Ok(IdleTimeout(Some(Duration::from_secs(90)))));
        assert!("soon".parse::<IdleTimeout>().is_err());
    }
}
