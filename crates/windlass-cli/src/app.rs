//! [`CliApp`]: what the kernel's CLI pieces need to know about the
//! product's command-line tool (its identity, its binary's name, the words
//! its messages use).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windlass_core::action::Caller;
use windlass_protocol::{AppIdentity, ClientInfo, ClientKind};

use crate::agent::{AgentDetector, Detection};

/// The product's CLI, as the kernel's CLI helpers see it.
///
/// Build it once (a `static` behind a `LazyLock`, say) with [`CliApp::new`]
/// and adjust the texts with the `with_*` methods.
#[derive(Debug, Clone)]
pub struct CliApp {
    /// The product's identity: socket, environment prefix, versions.
    pub identity: AppIdentity,
    /// The binary's name, as users type it (`notes`).
    pub program: &'static str,
    /// The name the CLI gives the daemon in its handshake (`notes-cli`).
    pub client_name: &'static str,
    /// The CLI's version, sent in the handshake.
    pub version: &'static str,
    /// Maps the running executable to the path a spawned daemon is started
    /// from (one that survives upgrades, for instance). Identity by default.
    pub stable_exe: fn(&Path) -> PathBuf,
    /// Printed (stdout) by the approval commands when no daemon runs.
    pub approvals_not_running: String,
    /// The end of the denial an agent gets when its call needed an approval
    /// and it ran in-process: after "The user must approve it, ", before ".".
    pub unanswerable_embedded: String,
    /// The same when the daemon had nobody to ask.
    pub unanswerable_daemon: String,
    /// The stderr line an agent-driven call prints while it waits for an
    /// approval, before ` (asked by <rule>: <reason>)`.
    pub waiting_notice: String,
    /// What [`run_main`](crate::run_main) prints before a failed command's
    /// error (`error: `).
    pub error_prefix: String,
}

fn same_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

impl CliApp {
    /// Defaults for `identity`'s CLI `program`; `client_name` is
    /// `<program>-cli`.
    pub fn new(identity: AppIdentity, program: &'static str, version: &'static str) -> Self {
        Self {
            identity,
            program,
            client_name: "",
            version,
            stable_exe: same_path,
            approvals_not_running: format!(
                "not running (approvals live in the daemon; start it with `{program} daemon start`)"
            ),
            unanswerable_embedded: format!(
                "but no {} daemon is running to ask them (this call ran in-process). Ask the \
                 user to run `{program} daemon start` and `{program} approvals watch` in a \
                 terminal of their own, then retry",
                identity.display_name
            ),
            unanswerable_daemon: format!(
                "but nobody answered: no `{program} approvals watch` is connected. Ask the user \
                 to run `{program} approvals watch` in a terminal of their own, then retry"
            ),
            waiting_notice: format!(
                "waiting for the user's approval in `{program} approvals watch`"
            ),
            error_prefix: "error: ".to_owned(),
        }
    }

    /// See [`error_prefix`](Self::error_prefix).
    pub fn with_error_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.error_prefix = prefix.into();
        self
    }

    /// The name the CLI gives the daemon in its handshake.
    pub fn with_client_name(mut self, client_name: &'static str) -> Self {
        self.client_name = client_name;
        self
    }

    /// See [`stable_exe`](Self::stable_exe).
    pub fn with_stable_exe(mut self, stable_exe: fn(&Path) -> PathBuf) -> Self {
        self.stable_exe = stable_exe;
        self
    }

    /// See [`approvals_not_running`](Self::approvals_not_running).
    pub fn with_approvals_not_running(mut self, text: impl Into<String>) -> Self {
        self.approvals_not_running = text.into();
        self
    }

    /// See [`unanswerable_embedded`](Self::unanswerable_embedded) and
    /// [`unanswerable_daemon`](Self::unanswerable_daemon).
    pub fn with_unanswerable(
        mut self,
        embedded: impl Into<String>,
        daemon: impl Into<String>,
    ) -> Self {
        self.unanswerable_embedded = embedded.into();
        self.unanswerable_daemon = daemon.into();
        self
    }

    /// See [`waiting_notice`](Self::waiting_notice).
    pub fn with_waiting_notice(mut self, text: impl Into<String>) -> Self {
        self.waiting_notice = text.into();
        self
    }

    /// The handshake name ([`with_client_name`](Self::with_client_name),
    /// else `<program>-cli`).
    pub fn client_name(&self) -> String {
        if self.client_name.is_empty() {
            format!("{}-cli", self.program)
        } else {
            self.client_name.to_owned()
        }
    }

    /// The product's agent detector (`<PREFIX>_CALLER` and the harnesses'
    /// variables).
    pub fn detector(&self) -> AgentDetector {
        AgentDetector::for_identity(&self.identity)
    }

    /// The agent caller this process's environment describes, if any;
    /// computed once per process.
    pub fn detected(&self) -> Option<&'static Detection> {
        static DETECTED: OnceLock<Option<Detection>> = OnceLock::new();
        DETECTED
            .get_or_init(|| self.detector().detect_process())
            .as_ref()
    }

    /// The caller of in-process invocations: the CLI
    /// (`<client name>/<pid>`), or the coding agent running it. Over the
    /// socket the daemon uses the connection's caller whatever this says.
    pub fn caller(&self) -> Caller {
        match self.detected() {
            Some(agent) => agent.caller(),
            None => Caller::Cli {
                client: format!("{}/{}", self.client_name(), std::process::id()),
            },
        }
    }

    /// The identity the CLI uses in `initialize`: `cli`, or `agent_cli`
    /// with the harness as its name when a coding agent runs it, so the
    /// daemon applies the approval rules.
    pub fn client_info(&self) -> ClientInfo {
        match self.detected() {
            Some(agent) => {
                ClientInfo::new(agent.harness.clone(), ClientKind::AgentCli, self.version)
            }
            None => ClientInfo::new(self.client_name(), ClientKind::Cli, self.version),
        }
    }

    /// [`client_info`](Self::client_info) naming `root` (the workspace the
    /// command runs in) as the connection's client root: the daemon's
    /// handlers see it as `ActionContext::client_root`.
    pub fn client_info_at(&self, root: Option<&Path>) -> ClientInfo {
        self.client_info().with_root(root.map(Path::to_path_buf))
    }
}
