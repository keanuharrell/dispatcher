//! `dispatch daemon run|start|stop|restart|status`.

use std::fmt;
use std::net::SocketAddr;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use anyhow::Context;
use clap::{Args, Subcommand};
use dispatcher_daemon::{DaemonConfig, LogTarget, McpHttpConfig, init_logging};
use dispatcher_protocol::DISPATCHER;
use tracing::level_filters::LevelFilter;
use windlass_protocol::build_info::freshness;
use windlass_protocol::{BuildInfo, DaemonStatus, Freshness, Outcome, prepare_socket_dir};

use crate::backend::{native_host_exe, outcome_message, secrets_from_env};
use crate::cli::GlobalArgs;
use crate::commands::block_on;
use crate::daemon_spawn::{SpawnOptions, connect, connect_or_start, local_build};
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
        DaemonCommand::Restart(start) => block_on(global, restart_daemon(global, &socket, start)),
        DaemonCommand::Status(status) => block_on(global, show_status(&socket, status)),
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
    config.exit_gate = test_exit_gate();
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

/// Debug builds only: `DISPATCHER_TEST_EXIT_GATE=<file>` simulates a daemon
/// that is slow to wind down: it keeps its lock while the file exists (tests
/// of the upgrade path; see `DaemonConfig::exit_gate`).
#[cfg(debug_assertions)]
fn test_exit_gate() -> Option<std::path::PathBuf> {
    std::env::var_os("DISPATCHER_TEST_EXIT_GATE")
        .filter(|path| !path.is_empty())
        .map(Into::into)
}

#[cfg(not(debug_assertions))]
fn test_exit_gate() -> Option<std::path::PathBuf> {
    None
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
    if let Some(message) =
        outcome_message(&connected.outcome, &connected.init, &local_build(), false)
    {
        eprintln!("{message}");
    }
    if connected.spawned.is_some() || matches!(connected.outcome, Outcome::Restarted { .. }) {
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
    while socket.exists() || dispatcher_daemon::lock_holder(socket).is_some() {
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

/// `daemon stop` (if it runs), then `daemon start`.
async fn restart_daemon(
    global: &GlobalArgs,
    socket: &Path,
    args: &StartArgs,
) -> anyhow::Result<Code> {
    let stopped = stop_daemon(socket).await?;
    if stopped != Code::OK && stopped != Code::NOT_RUNNING {
        return Ok(stopped);
    }
    start_daemon(global, socket, args).await
}

async fn show_status(socket: &Path, args: &StatusArgs) -> anyhow::Result<Code> {
    let local = local_build();
    let paths = serde_json::json!({
        "socket": socket,
        "log": DaemonConfig::for_identity(DISPATCHER, socket).log_path(),
    });
    let Some((client, _)) = connect(socket).await? else {
        if args.json {
            let mut doc = paths;
            doc["running"] = false.into();
            doc["cli"] = serde_json::json!({
                "version": local.version,
                "build_id": local.build_id,
                "exe": local.exe,
            });
            println!("{}", serde_json::to_string_pretty(&doc)?);
        } else {
            println!("not running");
        }
        return Ok(Code::NOT_RUNNING);
    };
    let status = client.status().await?;
    let fresh = freshness(&local, &status.server);
    if args.json {
        let mut doc = serde_json::to_value(&status)?;
        doc["running"] = true.into();
        doc["socket"] = paths["socket"].clone();
        doc["log"] = paths["log"].clone();
        doc["cli"] = serde_json::json!({
            "version": local.version,
            "build_id": local.build_id,
            "exe": local.exe,
            "freshness": freshness_name(fresh),
        });
        println!("{}", serde_json::to_string_pretty(&doc)?);
    } else {
        print!("{}", human_status(socket, &status, &local, fresh));
    }
    Ok(Code::OK)
}

/// `dispatch build-id`.
pub fn print_build_id() -> anyhow::Result<Code> {
    println!("{}", serde_json::to_string(&local_build())?);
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

fn human_status(
    socket: &Path,
    status: &DaemonStatus,
    local: &BuildInfo,
    fresh: Freshness,
) -> String {
    let workspaces = status
        .open_workspaces
        .map_or_else(|| "unknown".to_owned(), |n| n.to_string());
    let server = &status.server;
    let build = server.build_id.as_deref().unwrap_or("unknown");
    let exe = server
        .exe
        .as_ref()
        .map_or_else(|| "unknown".to_owned(), |p| p.display().to_string());
    let mut out = format!(
        "running\n  pid         {}\n  version     {}\n  build       {build}\n  exe         {exe}\n  uptime      {}\n  socket      {}\n  clients     {} (including this one)\n  workspaces  {}\n  jobs        {} running\n",
        server.pid,
        server.version,
        uptime(Duration::from_millis(status.uptime_ms)),
        socket.display(),
        status.clients,
        workspaces,
        status.jobs_running,
    );
    let mismatch = match fresh {
        Freshness::Current => None,
        Freshness::Outdated => {
            Some("the daemon is outdated; the next command restarts it once it is idle")
        }
        Freshness::Newer => {
            Some("the daemon is newer than this dispatch; check which dispatch is on PATH")
        }
        Freshness::Unordered => {
            Some("the daemon runs another build; `dispatch daemon stop` to switch to this one")
        }
    };
    if let Some(mismatch) = mismatch {
        let ours = local
            .exe
            .as_ref()
            .map_or_else(|| "unknown".to_owned(), |p| p.display().to_string());
        out.push_str(&format!(
            "  mismatch    this dispatch is {} ({ours}): {mismatch}\n",
            local.label()
        ));
    }
    out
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
