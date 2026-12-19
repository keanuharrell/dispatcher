//! `<program> daemon start|stop|restart|status`: the client side; and
//! [`run_foreground`], a standard `daemon run` for an app whose daemon
//! serves its registry (a product with a host of its own runs
//! `windlass_daemon::run` itself).

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tracing::level_filters::LevelFilter;
use windlass_core::Product;
use windlass_core::action::Registry;
use windlass_daemon::{DaemonConfig, LogTarget, RegistryApp, init_logging};
use windlass_protocol::prepare_socket_dir;

use windlass_protocol::build_info::freshness;
use windlass_protocol::{BuildInfo, DaemonStatus, Freshness, Outcome, WireEvent};

use crate::backend::outcome_message;
use crate::spawn::{SpawnOptions, connect, connect_or_start, local_build};
use crate::{CliApp, Code};

/// How long `daemon stop` waits for the socket to disappear.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Debug builds only: `<PREFIX>_TEST_EXIT_GATE=<file>` simulates a daemon
/// that is slow to wind down: it keeps its lock while the file exists
/// (tests of the upgrade path; `windlass_daemon::DaemonConfig::exit_gate`).
pub fn test_exit_gate(app: &CliApp) -> Option<PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var_os(app.identity.env_var("TEST_EXIT_GATE"))
        .filter(|path| !path.is_empty())
        .map(Into::into)
}

/// The log level for `-v` counts: `base`, then debug, then trace.
pub fn log_level(verbose: u8, base: LevelFilter) -> LevelFilter {
    match verbose {
        0 => base,
        1 => LevelFilter::DEBUG,
        _ => LevelFilter::TRACE,
    }
}

/// How [`run_foreground`] runs the daemon: `daemon run`'s flags.
#[derive(Default)]
#[non_exhaustive]
pub struct RunOptions {
    /// `--idle-timeout`; `None` keeps the default (30 minutes, or never
    /// with MCP over HTTP).
    pub idle_timeout: Option<IdleTimeout>,
    /// `--detached` (set by `daemon start`): log to the file next to the
    /// socket instead of stderr, and let a client of another build replace
    /// this daemon when it is idle (unless other options are set).
    pub detached: bool,
    /// `-v` count: info, debug, trace.
    pub verbose: u8,
    /// Also serve MCP over HTTP (`--mcp-http`): the product's tools on this
    /// loopback address, the token in `mcp-token` next to the socket.
    #[cfg(feature = "mcp")]
    pub mcp_http: Option<(Arc<windlass_mcp::McpProduct>, std::net::SocketAddr)>,
}

impl fmt::Debug for RunOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("RunOptions");
        s.field("idle_timeout", &self.idle_timeout)
            .field("detached", &self.detached)
            .field("verbose", &self.verbose);
        #[cfg(feature = "mcp")]
        s.field("mcp_http", &self.mcp_http.as_ref().map(|(_, addr)| addr));
        s.finish()
    }
}

impl RunOptions {
    /// `daemon run`'s flags.
    pub fn new(idle_timeout: Option<IdleTimeout>, detached: bool, verbose: u8) -> Self {
        Self {
            idle_timeout,
            detached,
            verbose,
            #[cfg(feature = "mcp")]
            mcp_http: None,
        }
    }

    /// Also serve `product` over MCP HTTP on `addr`.
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn mcp_http(
        mut self,
        product: Arc<windlass_mcp::McpProduct>,
        addr: std::net::SocketAddr,
    ) -> Self {
        self.mcp_http = Some((product, addr));
        self
    }

    fn serves_http(&self) -> bool {
        #[cfg(feature = "mcp")]
        return self.mcp_http.is_some();
        #[cfg(not(feature = "mcp"))]
        false
    }
}

/// `daemon run`: the app's daemon on `socket`, serving the registry
/// `registry` builds (called on the daemon's runtime, so its jobs spawn
/// there), until a signal, `daemon stop` or the idle timeout. The kernel's
/// lifecycle (`windlass_daemon::run` over a [`RegistryApp`]) with the
/// standard settings:
///
/// - only a daemon started on demand (`--detached`) with no other options
///   may be replaced by a client of another build;
/// - MCP over HTTP turns the idle timeout off (HTTP clients hold no
///   connection) unless `--idle-timeout` is given;
/// - logs go to stderr, or to the log file next to the socket when
///   detached;
/// - `<PREFIX>_TEST_EXIT_GATE` ([`test_exit_gate`]) in debug builds.
///
/// A failure is logged before it is returned, so a detached daemon's log
/// says why it stopped (and `connect_or_start` shows it).
pub fn run_foreground<P>(
    app: &CliApp,
    socket: &Path,
    options: RunOptions,
    registry: impl FnOnce() -> anyhow::Result<Arc<Registry<P>>>,
) -> anyhow::Result<Code>
where
    P: Product,
    P::Event: windlass_protocol::WireEvent,
{
    let mut config = DaemonConfig::new(app.identity, socket);
    if options.serves_http() {
        // HTTP clients don't hold a connection, so the idle timer can't see
        // them: keep serving.
        config.idle_timeout = None;
    }
    if let Some(idle) = options.idle_timeout {
        config.idle_timeout = idle.0;
    }
    // Only a daemon started on demand with default settings may be replaced
    // by a client of another build: its replacement has the same settings.
    config.replaceable =
        options.detached && !options.serves_http() && options.idle_timeout.is_none();
    config.exit_gate = test_exit_gate(app);
    let level = log_level(options.verbose, LevelFilter::INFO);
    if options.detached {
        prepare_socket_dir(socket)
            .with_context(|| format!("cannot create the directory for {}", socket.display()))?;
        init_logging(level, LogTarget::File(&config.log_path()))
            .with_context(|| format!("cannot open {}", config.log_path().display()))?;
    } else {
        init_logging(level, LogTarget::Stderr)?;
    }
    let runtime =
        windlass_daemon::runtime(&app.identity).context("cannot start the tokio runtime")?;
    let result = runtime.block_on(async {
        let registry = registry()?;
        let daemon = RegistryApp::new(registry)?;
        #[cfg(feature = "mcp")]
        let daemon = match options.mcp_http {
            Some((product, addr)) => daemon.with_mcp_http(
                product,
                windlass_mcp::http_token::McpHttpConfig::new(addr, socket),
            ),
            None => daemon,
        };
        windlass_daemon::run(config, daemon).await?;
        anyhow::Ok(())
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    if let Err(error) = &result {
        tracing::error!("the daemon failed: {error:#}");
    }
    result.map(|()| Code::OK)
}

/// `daemon start`: connects to the daemon on `socket`, starting it (or
/// replacing an outdated, idle one) if needed.
pub async fn start<E: WireEvent>(
    app: &CliApp,
    socket: &Path,
    options: &SpawnOptions,
) -> anyhow::Result<Code> {
    let connected = connect_or_start::<E>(app, socket, options).await?;
    let pid = connected.init.server.pid;
    if let Some(message) = outcome_message(
        app,
        &connected.outcome,
        &connected.init,
        &local_build(app),
        false,
    ) {
        eprintln!("{message}");
    }
    if connected.spawned.is_some() || matches!(connected.outcome, Outcome::Restarted { .. }) {
        println!("started daemon (pid {pid}) on {}", socket.display());
    } else {
        println!("daemon already running (pid {pid}) on {}", socket.display());
    }
    Ok(Code::OK)
}

/// `daemon stop`: asks the daemon to exit and waits until it has (up to
/// [`STOP_TIMEOUT`]). Exits 3 when none runs.
pub async fn stop<E: WireEvent>(app: &CliApp, socket: &Path) -> anyhow::Result<Code> {
    let Some((client, init)) = connect::<E>(app, socket).await? else {
        println!("not running");
        return Ok(Code::NOT_RUNNING);
    };
    let pid = init.server.pid;
    // The daemon may close the connection before the reply arrives.
    let _ = client.shutdown().await;
    drop(client);
    let deadline = tokio::time::Instant::now() + STOP_TIMEOUT;
    // The socket goes first; the lock once the daemon has wound down.
    while socket.exists() || windlass_daemon::lock_holder(socket).is_some() {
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

/// `daemon restart`: [`stop`] (if it runs), then [`start`].
pub async fn restart<E: WireEvent>(
    app: &CliApp,
    socket: &Path,
    options: &SpawnOptions,
) -> anyhow::Result<Code> {
    let stopped = stop::<E>(app, socket).await?;
    if stopped != Code::OK && stopped != Code::NOT_RUNNING {
        return Ok(stopped);
    }
    start::<E>(app, socket, options).await
}

/// `daemon status [--json]`: whether the daemon runs and what it is doing.
/// Exits 3 when it isn't running.
pub async fn status<E: WireEvent>(app: &CliApp, socket: &Path, json: bool) -> anyhow::Result<Code> {
    let local = local_build(app);
    let paths = serde_json::json!({
        "socket": socket,
        "log": windlass_daemon::log_path(socket),
    });
    let Some((client, _)) = connect::<E>(app, socket).await? else {
        if json {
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
    if json {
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
        print!("{}", human_status(app, socket, &status, &local, fresh));
    }
    Ok(Code::OK)
}

/// `current`, `outdated`, `newer` or `unordered`.
pub fn freshness_name(f: Freshness) -> &'static str {
    match f {
        Freshness::Current => "current",
        Freshness::Outdated => "outdated",
        Freshness::Newer => "newer",
        Freshness::Unordered => "unordered",
    }
}

/// The text of `daemon status`.
pub fn human_status(
    app: &CliApp,
    socket: &Path,
    status: &DaemonStatus,
    local: &BuildInfo,
    fresh: Freshness,
) -> String {
    let program = app.program;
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
            Some("the daemon is outdated; the next command restarts it once it is idle".to_owned())
        }
        Freshness::Newer => Some(format!(
            "the daemon is newer than this {program}; check which {program} is on PATH"
        )),
        Freshness::Unordered => Some(format!(
            "the daemon runs another build; `{program} daemon stop` to switch to this one"
        )),
    };
    if let Some(mismatch) = mismatch {
        let ours = local
            .exe
            .as_ref()
            .map_or_else(|| "unknown".to_owned(), |p| p.display().to_string());
        out.push_str(&format!(
            "  mismatch    this {program} is {} ({ours}): {mismatch}\n",
            local.label()
        ));
    }
    out
}

/// `1h 2m 3s`, `4m 5s`, `6s`.
pub fn uptime(d: Duration) -> String {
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
