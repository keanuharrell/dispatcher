//! `dispatch daemon run|start|stop|status`.

use std::fmt;
use std::net::SocketAddr;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use anyhow::Context;
use clap::{Args, Subcommand};
use dispatcher_daemon::{DaemonConfig, LogTarget, McpHttpConfig, init_logging, run_blocking};
use dispatcher_host::{ApprovalMode, FileAudit, Host, SecretStoreChoice};
use dispatcher_protocol::{DaemonStatus, prepare_socket_dir};
use tracing::level_filters::LevelFilter;

use crate::backend::secrets_from_env;
use crate::cli::GlobalArgs;
use crate::commands::block_on;
use crate::daemon_spawn::{SpawnOptions, connect, connect_or_start};
use crate::exit::Code;

/// How long `daemon stop` waits for the socket to disappear.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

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
    /// Print the raw `daemon.status` result as JSON.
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
    match &args.command {
        DaemonCommand::Run(run) => run_foreground(global, &socket, run),
        DaemonCommand::Start(start) => block_on(global, start_daemon(global, &socket, start)),
        DaemonCommand::Stop => block_on(global, stop_daemon(&socket)),
        DaemonCommand::Status(status) => block_on(global, show_status(&socket, status)),
    }
}

fn run_foreground(global: &GlobalArgs, socket: &Path, args: &RunArgs) -> anyhow::Result<Code> {
    let mut config = DaemonConfig::new(socket);
    if let Some(bind) = args.mcp_http {
        config.mcp_http = Some(McpHttpConfig::new(bind, socket));
        // HTTP clients don't hold a connection, so the idle timer can't see
        // them: keep serving.
        config.idle_timeout = None;
    }
    if let Some(idle) = args.idle_timeout {
        config.idle_timeout = idle.0;
    }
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
    match secrets_from_env()? {
        None => run_blocking(config)?,
        Some(secrets) => run_with_secrets(config, secrets)?,
    }
    Ok(Code::OK)
}

/// `run_blocking` with another secret store (`DISPATCHER_SECRETS=env` or
/// `memory`), so tests and CI daemons never touch the keychain. Otherwise
/// the same host: interactive approvals and the default audit log.
fn run_with_secrets(config: DaemonConfig, secrets: SecretStoreChoice) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("dispatcher-daemon")
        .build()
        .context("cannot start the tokio runtime")?;
    let mut builder = Host::builder()
        .with_handle(runtime.handle().clone())
        .approvals(ApprovalMode::Interactive)
        .secrets(secrets);
    match FileAudit::open_default() {
        Ok(audit) => builder = builder.audit(audit),
        Err(e) => tracing::warn!(error = %e, "cannot open the audit log; auditing is off"),
    }
    let host = builder.build()?;
    let result = runtime.block_on(dispatcher_daemon::run(config, host));
    runtime.shutdown_timeout(Duration::from_secs(1));
    Ok(result?)
}

async fn start_daemon(
    global: &GlobalArgs,
    socket: &Path,
    args: &StartArgs,
) -> anyhow::Result<Code> {
    let options = SpawnOptions {
        idle_timeout: args.idle_timeout.map(|t| t.to_string()),
        verbose: global.verbose,
        ..SpawnOptions::default()
    };
    let connected = connect_or_start(socket, &options).await?;
    let pid = connected.init.server.pid;
    if connected.spawned.is_some() {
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
    while socket.exists() {
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow::anyhow!(
                "the daemon (pid {pid}) did not stop within {}s",
                STOP_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    println!("stopped daemon (pid {pid})");
    Ok(Code::OK)
}

async fn show_status(socket: &Path, args: &StatusArgs) -> anyhow::Result<Code> {
    let Some((client, _)) = connect(socket).await? else {
        println!("not running");
        return Ok(Code::NOT_RUNNING);
    };
    let status = client.status().await?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        print!("{}", human_status(socket, &status));
    }
    Ok(Code::OK)
}

fn human_status(socket: &Path, status: &DaemonStatus) -> String {
    let workspaces = status
        .open_workspaces
        .map_or_else(|| "unknown".to_owned(), |n| n.to_string());
    format!(
        "running\n  pid         {}\n  version     {}\n  uptime      {}\n  socket      {}\n  clients     {} (including this one)\n  workspaces  {}\n  jobs        {} running\n",
        status.server.pid,
        status.server.version,
        uptime(Duration::from_millis(status.uptime_ms)),
        socket.display(),
        status.clients,
        workspaces,
        status.jobs_running,
    )
}

/// `1h 2m 3s`, `4m 5s`, `6s`.
fn uptime(d: Duration) -> String {
    let secs = d.as_secs();
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    match (h, m) {
        (0, 0) => format!("{s}s"),
        (0, _) => format!("{m}m {s}s"),
        _ => format!("{h}h {m}m {s}s"),
    }
}

#[cfg(test)]
mod tests {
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
