//! `<program> mcp`: the product's actions as MCP tools over stdio
//! (feature `mcp`), on `windlass-mcp`.
//!
//! stdout is the MCP channel: log to stderr only.
//!
//! - [`StdioBackend::Daemon`] (the default): the tools run in the daemon,
//!   started if needed, since only it can wait for an approval. One
//!   connection per MCP client name ([`connect`]), opened on the first
//!   request after the MCP `initialize` (the daemon fixes a connection's
//!   caller at its own handshake), as kind `mcp`, reconnecting by itself (an
//!   idle proxy doesn't keep an outdated daemon alive, and calls that never
//!   ran are retried), naming the workspace as its client root and
//!   forwarding this shell's secret variables.
//! - [`StdioBackend::Embedded`] (`--no-daemon`): in this process.

use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt;
use windlass_core::action::ActionError;
use windlass_mcp::{Connect, DynBackend, GroupSet, McpProduct, McpServer, PerClientBackend};
use windlass_protocol::{ClientInfo, ClientKind, WireEvent};

use crate::backend::{ForwardSecretEnv, outcome_message};
use crate::spawn::{SpawnOptions, connect_or_start_as, local_build};
use crate::{CliApp, Code};

/// Where `<program> mcp` runs the tools.
pub enum StdioBackend<E> {
    /// In this process (`--no-daemon`).
    Embedded(Arc<DynBackend<E>>),
    /// In the daemon on `socket`, started with `spawn` if needed; `root` is
    /// the client root of every connection.
    Daemon {
        socket: PathBuf,
        spawn: SpawnOptions,
        root: Option<PathBuf>,
    },
}

impl<E> std::fmt::Debug for StdioBackend<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Embedded(_) => f.write_str("Embedded"),
            Self::Daemon { socket, root, .. } => f
                .debug_struct("Daemon")
                .field("socket", socket)
                .field("root", root)
                .finish_non_exhaustive(),
        }
    }
}

/// Opens one daemon connection per MCP client name (see the module docs).
/// A connection that can't be opened fails the MCP request with a
/// `transport` error (`daemon: ...`); what [`check_build`](crate::spawn::check_build)
/// found is printed on stderr.
pub fn connect<E: WireEvent>(
    app: &CliApp,
    socket: PathBuf,
    spawn: SpawnOptions,
    root: Option<PathBuf>,
) -> Connect<E> {
    let app = app.clone();
    Arc::new(move |name: String| {
        let (app, socket, spawn, root) = (app.clone(), socket.clone(), spawn.clone(), root.clone());
        async move {
            let info = ClientInfo::new(name, ClientKind::Mcp, app.version)
                .with_reconnects(true)
                .with_root(root);
            let connected = connect_or_start_as::<E>(&app, &socket, &spawn, info)
                .await
                .map_err(|e| ActionError::transport(format!("daemon: {e:#}")))?;
            if let Some(message) = outcome_message(
                &app,
                &connected.outcome,
                &connected.init,
                &local_build(&app),
                false,
            ) {
                // stderr: stdout is the MCP channel.
                eprintln!("{message}");
            }
            tracing::info!(
                pid = connected.init.server.pid,
                caller = ?connected.init.caller,
                "connected to the daemon"
            );
            let backend =
                ForwardSecretEnv::new(connected.client, &app.identity.secret_env_prefix());
            Ok(Arc::new(backend) as Arc<DynBackend<E>>)
        }
        .boxed()
    })
}

/// Serves `product`'s tools in `groups` on stdin and stdout until the MCP
/// client disconnects. Call it inside a tokio runtime, after logging to
/// stderr is set up.
pub async fn serve_stdio<E: WireEvent>(
    app: &CliApp,
    product: Arc<McpProduct>,
    groups: GroupSet,
    backend: StdioBackend<E>,
) -> anyhow::Result<Code> {
    // Fix this process's build identity now: if an upgrade replaces the
    // binary while the proxy runs, it must still know it is the old build.
    let _ = local_build(app);
    let server = match backend {
        StdioBackend::Embedded(backend) => {
            tracing::info!("MCP over stdio, actions in this process (--no-daemon)");
            McpServer::in_process(product, backend)
        }
        StdioBackend::Daemon {
            socket,
            spawn,
            root,
        } => {
            tracing::info!(socket = %socket.display(), "MCP over stdio, actions in the daemon");
            McpServer::new(
                product,
                PerClientBackend::new(connect(app, socket, spawn, root)),
            )
        }
    };
    windlass_mcp::serve_stdio(server.tools(groups))
        .await
        .map_err(|e| anyhow::anyhow!("the MCP stdio server failed: {e}"))?;
    Ok(Code::OK)
}
