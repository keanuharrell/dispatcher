//! Finding, starting and connecting to the daemon: the kernel's
//! ([`windlass_cli::spawn`]) for `dispatch` ([`app`]). `dispatch daemon
//! start` uses this, and so does any command that auto-starts the daemon
//! ([`connect_or_start`]). [`check_build`] replaces a daemon started by
//! another (older) build when it is idle (ARCHITECTURE.md §2b, "Upgrades").
//!
//! The daemon is this same binary: `dispatch daemon run --detached`, in its
//! own process group (so a Ctrl-C in the terminal doesn't reach it), with
//! stdin/stdout on `/dev/null` and stderr appended to `daemon.log` next to
//! the socket (panics land there; `tracing` output goes to the same file).

use std::io;
use std::path::Path;
use std::sync::LazyLock;

use dispatcher_core::events::Event;
use dispatcher_protocol::Client;
use windlass_cli::CliApp;
pub use windlass_cli::spawn::{RESTART_TIMEOUT, START_TIMEOUT, SpawnOptions, SpawnedDaemon};
use windlass_protocol::{BuildInfo, ClientInfo, InitializeResult};

/// `dispatch`, as the kernel's CLI helpers see it: Dispatcher's identity,
/// its binary, and the words its messages have always used.
pub fn app() -> &'static CliApp {
    static APP: LazyLock<CliApp> = LazyLock::new(|| {
        CliApp::new(
            dispatcher_protocol::DISPATCHER,
            "dispatch",
            env!("CARGO_PKG_VERSION"),
        )
        .with_client_name("dispatch-cli")
        .with_stable_exe(crate::stable_exe::stabilize)
        .with_approvals_not_running(
            "not running (approvals live in the daemon; start it with `dispatch daemon start`, \
             or run the agent, which starts it)",
        )
        .with_unanswerable(
            "but no Dispatcher daemon is running to ask them (this call ran in-process). Ask the \
             user to open the Dispatcher app, or to run `dispatch daemon start` and `dispatch \
             approvals watch` in a terminal of their own, then retry",
            "but nobody answered: no Dispatcher window or `dispatch approvals watch` is \
             connected. Ask the user to open the Dispatcher app or run `dispatch approvals \
             watch` in a terminal of their own, then retry",
        )
        .with_waiting_notice(
            "waiting for the user's approval in Dispatcher or `dispatch approvals watch`",
        )
    });
    &APP
}

/// A connection from [`connect_or_start`].
pub type Connected = windlass_cli::spawn::Connected<Event>;

/// The identity the CLI uses in `initialize`: `cli`, or `agent_cli` with
/// the harness as its name when a coding agent runs this `dispatch`
/// ([`crate::agent_caller`]), so the daemon applies the approval rules.
pub fn cli_client_info() -> ClientInfo {
    app().client_info()
}

/// This build, as the daemon it would start sees itself.
pub fn local_build() -> BuildInfo {
    windlass_cli::spawn::local_build(app())
}

/// Starts `dispatch daemon run --detached --socket <socket>` in the
/// background and returns at once (it does not wait for the socket).
pub fn spawn_daemon(socket: &Path, options: &SpawnOptions) -> io::Result<SpawnedDaemon> {
    windlass_cli::spawn::spawn_daemon(app(), socket, options)
}

/// Connects to a running daemon and initializes the connection. `None` if
/// nothing is listening on `socket`.
pub async fn connect(socket: &Path) -> anyhow::Result<Option<(Client, InitializeResult)>> {
    windlass_cli::spawn::connect(app(), socket).await
}

/// Connects to the daemon on `socket`, starting it first if nothing answers,
/// and initializes the connection. Waits up to [`START_TIMEOUT`] for a new
/// daemon. This is the auto-spawn path for every remote command.
pub async fn connect_or_start(socket: &Path, options: &SpawnOptions) -> anyhow::Result<Connected> {
    windlass_cli::spawn::connect_or_start(app(), socket, options).await
}

/// [`connect_or_start`], initializing the connection as `client` instead of
/// the CLI. `dispatch mcp` connects as `mcp` with the MCP client's name, so
/// the daemon's policy and audit see that client.
pub async fn connect_or_start_as(
    socket: &Path,
    options: &SpawnOptions,
    client: ClientInfo,
) -> anyhow::Result<Connected> {
    windlass_cli::spawn::connect_or_start_as(app(), socket, options, client).await
}

/// Replaces the daemon behind `client` if it is an older build and idle,
/// starting this build in its place; otherwise keeps the connection.
/// Reporting the outcome is the caller's job.
pub async fn check_build(
    client: Client,
    init: InitializeResult,
    socket: &Path,
    options: &SpawnOptions,
    info: ClientInfo,
) -> anyhow::Result<Connected> {
    windlass_cli::spawn::check_build(app(), client, init, socket, options, info).await
}
