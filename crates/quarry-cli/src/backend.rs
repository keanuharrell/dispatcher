//! Quarry for the kernel's CLI (`windlass-cli`): its [`CliApp`] and the
//! [`AppRuntime`] behind the standard commands (`daemon`, `approvals`,
//! `mcp`, `actions`, `call`, `setup`, `completions`) and every command's
//! backend ([`windlass_cli::commands::open`]):
//!
//! - Auto (default): embedded when `$CI` is set (and no agent runs us);
//!   else the daemon if one answers on the socket, else embedded. Never
//!   starts a daemon: a one-shot command must not leave a background
//!   process behind.
//! - `--daemon`: the daemon, started if needed.
//! - `--no-daemon`: embedded.
//!
//! A daemon of another build is replaced when it is outdated and idle;
//! outdated and busy, Auto runs embedded. The daemon connection names the
//! workspace as its client root and forwards `QUARRY_SECRET_*`; when a
//! coding agent runs `quarry`, the backend is an `AgentCliBackend` (the
//! "waiting for approval" notice, exit 3 when nobody can answer).

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use anyhow::Context;
use quarry_core::{Options, Quarry, Registry, WorkspaceHandle};
use quarry_daemon::{DEFAULT_MCP_HTTP_ADDR, DaemonOptions, QUARRY};
use windlass_cli::CliApp;
use windlass_cli::commands::AppRuntime;
use windlass_core::action::AuditSink;
use windlass_mcp::McpProduct;

use crate::secrets;

static APP: LazyLock<CliApp> = LazyLock::new(|| {
    CliApp::new(QUARRY, "quarry", env!("CARGO_PKG_VERSION")).with_error_prefix("quarry: ")
});

/// Quarry's CLI, as the kernel's CLI helpers see it.
pub fn app() -> &'static CliApp {
    &APP
}

/// The audit log (`$QUARRY_AUDIT_LOG`, else `<state dir>/quarry/audit.jsonl`)
/// both the CLI and the daemon use; `None` without a state directory, or
/// when the log can't be opened. `run_main` flushes it before exiting.
pub fn audit_sink() -> Option<Arc<dyn AuditSink>> {
    windlass_cli::audit::open(|| {
        let path = QUARRY.audit_log_path()?;
        quarry_core::audit::file_audit(&path)
            .inspect_err(|e| eprintln!("quarry: cannot open the audit log {}: {e}", path.display()))
            .ok()
    })
}

/// What the kernel's commands need from Quarry.
pub struct QuarryApp;

impl AppRuntime for QuarryApp {
    type Product = Quarry;

    fn cli(&self) -> &CliApp {
        app()
    }

    /// On the workspace `root` (if one was found). No approval broker: an
    /// `ask` fails with `approval_required`.
    fn embedded_registry(&self, root: Option<&Path>) -> anyhow::Result<Arc<Registry>> {
        quarry_core::build(Options {
            workspace: root.map_or_else(WorkspaceHandle::none, WorkspaceHandle::new),
            secrets: secrets::secret_store(),
            known: quarry_daemon::known_workspaces(),
            policy_file: QUARRY.policy_path(),
            audit: audit_sink(),
            approvals: None,
        })
        .context("internal error: cannot build Quarry's registry")
    }

    /// `QUARRY_SECRETS` (`memory`, `env`) and `QUARRY_AUDIT_LOG` apply
    /// here too: test and CI daemons never touch the keychain.
    fn daemon_registry(&self) -> anyhow::Result<Arc<Registry>> {
        Ok(quarry_daemon::daemon_registry(&DaemonOptions {
            secrets: secrets::secret_store(),
            known: quarry_daemon::known_workspaces(),
            policy_file: QUARRY.policy_path(),
            audit: audit_sink(),
        })?)
    }

    fn mcp_product(&self) -> Arc<McpProduct> {
        quarry_daemon::mcp::product()
    }

    fn mcp_http_product(&self) -> Arc<McpProduct> {
        quarry_daemon::mcp::http_product()
    }

    fn mcp_http_addr(&self) -> SocketAddr {
        DEFAULT_MCP_HTTP_ADDR
    }

    fn setup_next_steps(&self) -> Option<String> {
        Some(
            "Then: `quarry init` in a project (or `quarry workspace add` for an existing one), \
             and `quarry daemon start` with `quarry approvals watch` to answer agents' writes."
                .into(),
        )
    }
}
