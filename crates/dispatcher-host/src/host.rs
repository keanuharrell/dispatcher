//! [`Host`] and [`HostBuilder`].

use dispatcher_core::action::ApprovalPolicyExt;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dispatcher_browser::BrowserOptions;
use dispatcher_core::action::{
    Action, ActionError, ActionSpec, ApprovalBroker, ApprovalPolicy, AuditRecord, AuditSink,
    BrokerMode, Caller, DEFAULT_APPROVAL_TIMEOUT, DEFAULT_NO_RESPONDER_TIMEOUT, Decision,
    InteractivePolicy, Invocation, Job, JobId, Registry, RegistryBuilder, RegistryError,
    SideEffect, Spawner, Timer,
};
use dispatcher_core::entitlements::{AllFeatures, Entitlements};
use dispatcher_core::events::{Event, EventBus};
use dispatcher_core::policy::PolicyService;
use dispatcher_core::secrets::{MemorySecretStore, SecretStore};
use dispatcher_core::transport::Transports;
use futures::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::runtime::{Handle, Runtime, RuntimeFlavor};
use tokio::sync::{broadcast, oneshot};
use tracing::Instrument;
use windlass_mcp::client::McpClientOptions;

use crate::keychain::default_secret_store;

/// Where the host's secrets live.
#[derive(Debug, Clone, Default)]
pub enum SecretStoreChoice {
    /// The OS keychain, then `DISPATCHER_SECRET_*` env vars
    /// ([`default_secret_store`]); env-only if the keychain is unavailable.
    #[default]
    Keychain,
    /// A fresh, empty in-memory store (tests, throwaway embedded use).
    Memory,
    /// A store supplied by the caller.
    Custom(Arc<dyn SecretStore>),
}

/// How the host answers a policy's `Ask` (ARCHITECTURE.md §8b).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApprovalMode {
    /// Park the invocation and wait for `approval.respond` from a UI or
    /// `dispatch approvals` (the daemon).
    Interactive,
    /// Deny at once, pointing the user to the app or the daemon. The
    /// embedded default: nobody could answer in-process.
    #[default]
    NoResponder,
    /// No broker: `Ask` fails with `approval_required` and the `approval.*`
    /// actions are `unsupported`.
    Disabled,
}

/// Where the workspace roots the user has opened are remembered:
/// `<state dir>/dispatcher/known-workspaces.json` (ARCHITECTURE.md §5).
pub fn known_workspaces_path() -> Option<PathBuf> {
    crate::audit::state_dir().map(|d| d.join("known-workspaces.json"))
}

/// The user's approval rules: `$DISPATCHER_POLICY` if set, else
/// `<config dir>/dispatcher/policy.toml`.
pub fn policy_file_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("DISPATCHER_POLICY").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    dirs::config_dir().map(|d| d.join("dispatcher").join("policy.toml"))
}

/// [`InteractivePolicy`] with the rules from [`policy_file_path`], re-read
/// whenever the file changes. A file that can't be read or parsed is logged
/// and its last good rules (none at first) apply, with the built-in ones.
pub fn load_policy() -> InteractivePolicy {
    let Some(path) = policy_file_path() else {
        return InteractivePolicy::new();
    };
    let service = PolicyService::with_file(&path);
    match service.load_error() {
        Some(e) => {
            tracing::warn!(path = %path.display(), error = %e, "ignoring the approval policy file");
        }
        None => {
            let rules = service.user_rules().len();
            if rules > 0 {
                tracing::debug!(path = %path.display(), rules, "loaded the approval policy");
            }
        }
    }
    InteractivePolicy::from_service(Arc::new(service))
}

/// Errors from [`HostBuilder::build`].
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    /// The tokio runtime could not be started.
    #[error("cannot start the tokio runtime: {0}")]
    Runtime(#[source] std::io::Error),
    /// A module failed to register its actions.
    #[error(transparent)]
    Registry(#[from] RegistryError),
}

type Module = Box<dyn FnOnce(&mut RegistryBuilder) -> Result<(), RegistryError> + Send>;

/// Configures a [`Host`]. The default is what the CLI and app use: the core
/// actions, the HTTP transports (direct, and impersonated with the
/// `impersonate` feature), the built-in agent (`agent.*`), the browser
/// bridge (`browser.*`, the in-page transport, the `BrowserSession` service
/// for impersonation consent and synced cookies, and `BrowserPolicy`; only
/// the daemon serves its socket), the keychain-then-env secret store,
/// `InteractivePolicy` with the user's policy file ([`load_policy`]),
/// [`ApprovalMode::NoResponder`], no audit sink, `AllFeatures`, and an owned
/// multi-threaded tokio runtime.
pub struct HostBuilder {
    secrets: SecretStoreChoice,
    policy: Option<Arc<dyn ApprovalPolicy>>,
    audit: Option<Arc<dyn AuditSink>>,
    approvals: ApprovalMode,
    /// Where known workspace roots persist; `None`: in memory.
    known_workspaces: Option<PathBuf>,
    /// `None`: the policy file's `[approvals] timeout`, else 10 minutes.
    approval_timeout: Option<Duration>,
    /// `None`: the policy file's `[approvals] no_responder_timeout`, else 5
    /// seconds.
    no_responder_timeout: Option<Duration>,
    entitlements: Arc<dyn Entitlements>,
    handle: Option<Handle>,
    worker_threads: Option<usize>,
    http: bool,
    agent: bool,
    /// `Some` when the browser module is enabled.
    browser: Option<BrowserOptions>,
    /// `Some` when MCP clients are enabled.
    mcp_clients: Option<McpClientOptions>,
    modules: Vec<Module>,
}

impl Default for HostBuilder {
    fn default() -> Self {
        Self {
            secrets: SecretStoreChoice::default(),
            policy: None,
            audit: None,
            approvals: ApprovalMode::default(),
            known_workspaces: None,
            approval_timeout: None,
            no_responder_timeout: None,
            entitlements: Arc::new(AllFeatures),
            handle: None,
            worker_threads: None,
            http: true,
            agent: true,
            browser: Some(BrowserOptions::default()),
            mcp_clients: None,
            modules: Vec::new(),
        }
    }
}

impl fmt::Debug for HostBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostBuilder")
            .field("secrets", &self.secrets)
            .field("custom_policy", &self.policy.is_some())
            .field("custom_audit", &self.audit.is_some())
            .field("approvals", &self.approvals)
            .field("approval_timeout", &self.approval_timeout)
            .field("no_responder_timeout", &self.no_responder_timeout)
            .field("handle", &self.handle)
            .field("worker_threads", &self.worker_threads)
            .field("http", &self.http)
            .field("agent", &self.agent)
            .field("browser", &self.browser)
            .field("mcp_clients", &self.mcp_clients)
            .field("modules", &self.modules.len())
            .finish_non_exhaustive()
    }
}

impl HostBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Chooses the secret store (default: [`SecretStoreChoice::Keychain`]).
    #[must_use]
    pub fn secrets(mut self, choice: SecretStoreChoice) -> Self {
        self.secrets = choice;
        self
    }

    /// Shorthand for `secrets(SecretStoreChoice::Memory)`.
    #[must_use]
    pub fn memory_secrets(self) -> Self {
        self.secrets(SecretStoreChoice::Memory)
    }

    /// Shorthand for `secrets(SecretStoreChoice::Custom(store))`.
    #[must_use]
    pub fn secret_store(self, store: Arc<dyn SecretStore>) -> Self {
        self.secrets(SecretStoreChoice::Custom(store))
    }

    /// Replaces the approval policy (default: `InteractivePolicy` with the
    /// user's policy file, see [`load_policy`]).
    #[must_use]
    pub fn policy(mut self, policy: impl ApprovalPolicy + 'static) -> Self {
        self.policy = Some(Arc::new(policy));
        self
    }

    /// Replaces the audit sink (default: `NoopAudit`).
    #[must_use]
    pub fn audit(mut self, audit: impl AuditSink + 'static) -> Self {
        self.audit = Some(Arc::new(audit));
        self
    }

    /// How `Ask` decisions are answered (default:
    /// [`ApprovalMode::NoResponder`]; the daemon uses `Interactive`).
    #[must_use]
    pub fn approvals(mut self, mode: ApprovalMode) -> Self {
        self.approvals = mode;
        self
    }

    /// How long an interactive approval waits before it is denied as
    /// expired (default: the policy file's `[approvals] timeout`, else 10
    /// minutes).
    #[must_use]
    pub fn approval_timeout(mut self, timeout: Duration) -> Self {
        self.approval_timeout = Some(timeout);
        self
    }

    /// Persists the workspace roots the user opens to `path`, so agents may
    /// open them later without asking (default: in memory; the daemon and
    /// the CLI use [`known_workspaces_path`]).
    #[must_use]
    pub fn known_workspaces_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.known_workspaces = Some(path.into());
        self
    }

    /// How long an interactive approval waits when the broker's responder
    /// probe says nobody can answer (default: the policy file's
    /// `[approvals] no_responder_timeout`, else 5 seconds).
    #[must_use]
    pub fn no_responder_timeout(mut self, timeout: Duration) -> Self {
        self.no_responder_timeout = Some(timeout);
        self
    }

    /// Replaces the entitlement source (default: `AllFeatures`).
    #[must_use]
    pub fn entitlements(mut self, entitlements: impl Entitlements + 'static) -> Self {
        self.entitlements = Arc::new(entitlements);
        self
    }

    /// Runs on an existing runtime instead of starting one, for callers that
    /// already have one (the daemon, async tests). The host then never shuts
    /// that runtime down. A current-thread runtime works, but every
    /// invocation then runs on that one thread.
    #[must_use]
    pub fn with_handle(mut self, handle: Handle) -> Self {
        self.handle = Some(handle);
        self
    }

    /// Worker threads of the owned runtime (default: one per core). Ignored
    /// with [`with_handle`](Self::with_handle).
    #[must_use]
    pub fn worker_threads(mut self, threads: usize) -> Self {
        self.worker_threads = Some(threads);
        self
    }

    /// Whether to install the HTTP transports (default: `true`).
    #[must_use]
    pub fn http(mut self, enabled: bool) -> Self {
        self.http = enabled;
        self
    }

    /// Whether to register the built-in agent's `agent.*` actions (default:
    /// `true`).
    #[must_use]
    pub fn agent(mut self, enabled: bool) -> Self {
        self.agent = enabled;
        self
    }

    /// Whether to register the browser bridge: the `browser.*` actions, the
    /// in-page transport and `BrowserPolicy` around the approval policy
    /// (default: `true`, with `browser.toml` at
    /// `dispatcher_browser::default_config_path`).
    #[must_use]
    pub fn browser(mut self, enabled: bool) -> Self {
        self.browser = enabled.then(|| self.browser.take().unwrap_or_default());
        self
    }

    /// Whether to register the parked agent browsing actions
    /// (`dispatcher_browser::AGENT_BROWSING_ACTIONS`, ARCHITECTURE.md §14).
    /// Default: `agent_browsing` in `browser.toml` or
    /// `$DISPATCHER_AGENT_BROWSING`. Enables the browser bridge.
    #[must_use]
    pub fn agent_browsing(mut self, enabled: bool) -> Self {
        let mut options = self.browser.take().unwrap_or_default();
        options.agent_browsing = Some(enabled);
        self.browser = Some(options);
        self
    }

    /// Enables the browser bridge with consent in `path` instead of the
    /// default `browser.toml` (tests).
    #[must_use]
    pub fn browser_config(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        let mut options = self.browser.take().unwrap_or_default();
        options.config_path = Some(path.into());
        self.browser = Some(options);
        self
    }

    /// Lets `browser.host.install` write a native-messaging host that runs
    /// `dispatch_exe --socket daemon_socket browser native-host` (default:
    /// install is `unsupported`, status still works). The daemon passes its
    /// own executable, the app its bundled `dispatch`.
    #[must_use]
    pub fn native_host(
        self,
        dispatch_exe: impl Into<std::path::PathBuf>,
        daemon_socket: impl Into<std::path::PathBuf>,
    ) -> Self {
        self.native_host_setup(dispatcher_browser::NativeHostSetup::with_exe(
            dispatch_exe.into(),
            daemon_socket.into(),
        ))
    }

    /// [`native_host`](Self::native_host) with every path given (tests: a
    /// temp home instead of the user's browsers).
    #[must_use]
    pub fn native_host_setup(mut self, setup: dispatcher_browser::NativeHostSetup) -> Self {
        let mut options = self.browser.take().unwrap_or_default();
        options.native_host = setup;
        self.browser = Some(options);
        self
    }

    /// Whether to connect to the external MCP servers in `mcp.toml` and
    /// register their tools as `mcp.<server>.<tool>` actions, plus
    /// `mcp.servers`, `mcp.reload` and `mcp.server_tools` (default: `false`;
    /// the daemon turns it on). Servers connect in the background; building
    /// the host never waits for them.
    #[must_use]
    pub fn mcp_clients(mut self, enabled: bool) -> Self {
        self.mcp_clients = enabled.then(|| {
            self.mcp_clients
                .take()
                .unwrap_or_else(|| McpClientOptions::new(&dispatcher_mcp::dispatcher::product()))
        });
        self
    }

    /// Enables MCP clients with these options (config file, timeouts).
    #[must_use]
    pub fn mcp_client_options(mut self, options: McpClientOptions) -> Self {
        self.mcp_clients = Some(options);
        self
    }

    /// Runs `register` after the first-party modules, to add actions or
    /// services (tests, add-on modules).
    #[must_use]
    pub fn module(
        mut self,
        register: impl FnOnce(&mut RegistryBuilder) -> Result<(), RegistryError> + Send + 'static,
    ) -> Self {
        self.modules.push(Box::new(register));
        self
    }

    /// Starts the runtime (unless one was given), opens the secret store and
    /// builds the registry.
    pub fn build(self) -> Result<Host, HostError> {
        let runtime = match self.handle {
            Some(handle) => RuntimeGuard {
                owned: None,
                handle,
            },
            None => {
                let mut builder = tokio::runtime::Builder::new_multi_thread();
                builder.enable_all().thread_name("dispatcher-host");
                if let Some(threads) = self.worker_threads {
                    builder.worker_threads(threads.max(1));
                }
                let owned = builder.build().map_err(HostError::Runtime)?;
                RuntimeGuard {
                    handle: owned.handle().clone(),
                    owned: Some(owned),
                }
            }
        };

        let secrets: Arc<dyn SecretStore> = match self.secrets {
            SecretStoreChoice::Keychain => Arc::new(default_secret_store()),
            SecretStoreChoice::Memory => Arc::new(MemorySecretStore::new()),
            SecretStoreChoice::Custom(store) => store,
        };

        let mut builder = Registry::builder();
        let policy: Arc<dyn ApprovalPolicy> = match self.policy {
            Some(policy) => policy,
            None => Arc::new(load_policy()),
        };
        // The rules the `policy.*` actions show and edit: the policy's own,
        // or the built-in ones for a policy without rules.
        let rules = policy
            .policy_service()
            .unwrap_or_else(|| Arc::new(PolicyService::new()));
        let settings = rules.settings();
        builder.insert_service_arc(Arc::clone(&rules));
        if let Some(path) = &self.known_workspaces {
            builder.insert_service(dispatcher_core::policy::KnownWorkspaces::with_file(path));
        }
        let broker_mode = match self.approvals {
            ApprovalMode::Interactive => Some(BrokerMode::Interactive),
            ApprovalMode::NoResponder => Some(BrokerMode::NoResponder),
            ApprovalMode::Disabled => None,
        };
        if let Some(mode) = broker_mode {
            let timer: Arc<dyn Timer> = Arc::new(TokioTimer(runtime.handle.clone()));
            let timeout = self
                .approval_timeout
                .or(settings.timeout)
                .unwrap_or(DEFAULT_APPROVAL_TIMEOUT);
            let no_responder = self
                .no_responder_timeout
                .or(settings.no_responder_timeout)
                .unwrap_or(DEFAULT_NO_RESPONDER_TIMEOUT);
            builder = builder.approvals(
                ApprovalBroker::new(mode)
                    .with_timeout(timeout)
                    .with_no_responder_timeout(no_responder)
                    .with_timer(timer),
            );
        }
        if let Some(audit) = &self.audit {
            builder = builder.audit(SharedAudit(Arc::clone(audit)));
        }
        builder.insert_service::<Arc<dyn SecretStore>>(Arc::clone(&secrets));
        builder.insert_service::<Arc<dyn Entitlements>>(self.entitlements);
        dispatcher_core::actions::register(&mut builder)?;
        if self.http {
            match builder.get_service::<Transports>() {
                Some(transports) => dispatcher_http::install(&transports),
                None => tracing::warn!("no Transports service; HTTP transports not installed"),
            }
        }
        if self.agent {
            dispatcher_agent::register(&mut builder)?;
        }
        if let Some(options) = self.mcp_clients {
            windlass_mcp::client::register(&mut builder, options)?;
        }
        if let Some(mut options) = self.browser {
            // In-page fetches are audited with the host's sink.
            options.audit = self.audit.clone();
            dispatcher_browser::register(&mut builder, options)?;
        }
        for module in self.modules {
            module(&mut builder)?;
        }
        // Browser sessions stay behind approval whatever the user's rules
        // say, unless a domain allows agents (ARCHITECTURE.md §8c).
        let policy = dispatcher_browser::wrap_policy(&builder, policy);
        builder = builder.policy(SharedPolicy(policy));
        let registry = builder.build();
        // The agent runs its tools through the registry; a no-op unless an
        // agent module was registered.
        dispatcher_agent::bind(&registry, Arc::new(TokioSpawner(runtime.handle.clone())));
        // Starts connecting to MCP servers in the background; a no-op unless
        // MCP clients are enabled.
        windlass_mcp::client::bind(&registry, runtime.handle.clone());
        // Gives the browser bridge its events, secrets and runtime; the
        // daemon also serves its socket.
        dispatcher_browser::bind(&registry, runtime.handle.clone());
        tracing::debug!(
            actions = registry.specs().len(),
            owned_runtime = runtime.owned.is_some(),
            "host built"
        );

        Ok(Host {
            inner: Arc::new(Inner {
                registry,
                secrets,
                runtime,
            }),
        })
    }
}

/// Owns the runtime, if the host started it, and shuts it down on drop.
struct RuntimeGuard {
    owned: Option<Runtime>,
    handle: Handle,
}

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        if let Some(runtime) = self.owned.take() {
            // `shutdown_background` never blocks, so this is safe even when
            // the last `Host` clone drops inside an async task (a plain
            // `Runtime` drop would panic there). Pending invocations resolve
            // to `cancelled`; blocking threads finish their current call.
            tracing::debug!("shutting down the host runtime");
            runtime.shutdown_background();
        }
    }
}

struct Inner {
    registry: Arc<Registry>,
    secrets: Arc<dyn SecretStore>,
    runtime: RuntimeGuard,
}

/// The assembled system: the registry with every first-party module, the
/// secret store, the event bus, background jobs and a tokio runtime.
///
/// Cheap to clone; clones share everything. When the last clone drops, an
/// owned runtime is shut down without waiting for running tasks.
///
/// # Async model (ARCHITECTURE.md §3)
///
/// [`invoke`](Self::invoke) and [`call`](Self::call) spawn the work on the
/// host runtime and return a future backed by a oneshot channel, so any
/// executor (GPUI's, `futures::executor::block_on`, tokio) can await it.
/// The work runs whether or not the future is polled; dropping the future
/// does not cancel it (use [`Invocation::with_cancel`] for that).
///
/// Handlers do small synchronous file I/O (workspace load and save). On a
/// multi-threaded runtime, local actions (side effect `read` or `write`, not
/// `long_running`) therefore run on tokio's blocking pool; `external` and
/// long-running actions, and every background job, run as ordinary tasks.
#[derive(Clone)]
pub struct Host {
    inner: Arc<Inner>,
}

impl fmt::Debug for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Host")
            .field("registry", &self.inner.registry)
            .field("secrets", &self.inner.secrets)
            .field("owned_runtime", &self.inner.runtime.owned.is_some())
            .finish_non_exhaustive()
    }
}

impl Host {
    pub fn builder() -> HostBuilder {
        HostBuilder::new()
    }

    /// A host with the default configuration (see [`HostBuilder`]).
    pub fn new() -> Result<Self, HostError> {
        HostBuilder::new().build()
    }

    /// Runs `invocation` through the registry pipeline on the host runtime.
    /// The returned future works on any executor; see the type docs.
    pub fn invoke(
        &self,
        invocation: Invocation,
    ) -> impl Future<Output = Result<Value, ActionError>> + Send + 'static {
        let registry = Arc::clone(&self.inner.registry);
        let local = self.is_local(&invocation.action);
        let span = tracing::debug_span!("invoke", action = %invocation.action);
        self.run(
            local,
            async move { registry.invoke(invocation).await }.instrument(span),
        )
    }

    /// Typed form of [`invoke`](Self::invoke): runs action `A` with `input`
    /// through the same pipeline and deserializes its output.
    pub fn call<A>(
        &self,
        input: A::Input,
        caller: Caller,
    ) -> impl Future<Output = Result<A::Output, ActionError>> + Send + 'static
    where
        A: Action,
        A::Input: Serialize,
        A::Output: DeserializeOwned,
    {
        let registry = Arc::clone(&self.inner.registry);
        let local = self.is_local(A::ID);
        let span = tracing::debug_span!("invoke", action = A::ID);
        self.run(
            local,
            async move { registry.invoke_typed::<A>(input, caller).await }.instrument(span),
        )
    }

    /// Starts `invocation` as a background job on the host runtime and
    /// returns its id at once. Progress and the end arrive as events; the
    /// result is in [`job`](Self::job).
    pub fn spawn_job(&self, invocation: Invocation) -> JobId {
        tracing::debug!(action = %invocation.action, "spawning job");
        self.inner.registry.spawn_job(invocation, &self.spawner())
    }

    /// Snapshots of every known job, oldest first.
    pub fn jobs(&self) -> Vec<Job> {
        self.inner.registry.job_manager().jobs()
    }

    /// A snapshot of one job.
    pub fn job(&self, id: &JobId) -> Option<Job> {
        self.inner.registry.job_manager().job(id)
    }

    /// Requests cancellation of a job. Returns `false` if it is unknown or
    /// already finished.
    pub fn cancel_job(&self, id: &JobId) -> bool {
        self.inner.registry.job_manager().cancel(id)
    }

    /// Every action spec, sorted by id.
    pub fn specs(&self) -> Vec<ActionSpec> {
        self.inner.registry.specs()
    }

    /// A receiver for every event emitted after this call.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.inner.registry.events().subscribe()
    }

    pub fn events(&self) -> &EventBus {
        self.inner.registry.events()
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.inner.registry
    }

    /// The approval broker, unless approvals are
    /// [disabled](ApprovalMode::Disabled).
    pub fn approvals(&self) -> Option<Arc<ApprovalBroker>> {
        self.inner.registry.services().get::<ApprovalBroker>()
    }

    /// The secret store, also installed as the `Arc<dyn SecretStore>`
    /// service.
    pub fn secrets(&self) -> &Arc<dyn SecretStore> {
        &self.inner.secrets
    }

    /// The runtime the host spawns on. The daemon uses it for its own tasks
    /// (socket server, file watchers).
    pub fn handle(&self) -> &Handle {
        &self.inner.runtime.handle
    }

    /// A [`Spawner`] onto the host runtime.
    pub fn spawner(&self) -> TokioSpawner {
        TokioSpawner(self.inner.runtime.handle.clone())
    }

    /// Whether `action` runs on the blocking pool; see the type docs.
    fn is_local(&self, action: &str) -> bool {
        self.inner
            .registry
            .spec(action)
            .is_some_and(|s| s.side_effect != SideEffect::External && !s.long_running)
    }

    /// Spawns `work` on the host runtime and returns a runtime-agnostic
    /// future for its result.
    fn run<T: Send + 'static>(
        &self,
        local: bool,
        work: impl Future<Output = Result<T, ActionError>> + Send + 'static,
    ) -> impl Future<Output = Result<T, ActionError>> + Send + 'static {
        let (tx, rx) = oneshot::channel();
        let task = async move {
            // The caller may have dropped the receiver; nothing to do then.
            let _ = tx.send(work.await);
        };
        let handle = &self.inner.runtime.handle;
        if local && handle.runtime_flavor() == RuntimeFlavor::MultiThread {
            let runtime = handle.clone();
            drop(handle.spawn_blocking(move || runtime.block_on(task)));
        } else {
            drop(handle.spawn(task));
        }
        async move {
            rx.await.unwrap_or_else(|_| {
                Err(ActionError::cancelled(
                    "the host shut down before the action finished",
                ))
            })
        }
    }
}

/// A [`Spawner`] that spawns onto a tokio runtime.
#[derive(Debug, Clone)]
pub struct TokioSpawner(pub Handle);

impl Spawner for TokioSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        drop(self.0.spawn(future));
    }
}

/// Sleeps on the host runtime's timer, from any executor.
struct TokioTimer(Handle);

impl Timer for TokioTimer {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        // A `Sleep` binds to the runtime it is created in; polling it from
        // another executor is fine while that runtime lives.
        let _entered = self.0.enter();
        Box::pin(tokio::time::sleep(duration))
    }
}

struct SharedPolicy(Arc<dyn ApprovalPolicy>);

impl ApprovalPolicy for SharedPolicy {
    fn check(&self, caller: &Caller, spec: &ActionSpec, input: &Value) -> Decision {
        self.0.check(caller, spec, input)
    }

    fn check_with_target(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
    ) -> (Decision, dispatcher_core::policy::TargetCheck) {
        self.0.check_with_target(caller, spec, input)
    }

    fn decide(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
        target: dispatcher_core::policy::TargetCheck,
    ) -> (Decision, dispatcher_core::policy::TargetCheck) {
        self.0.decide(caller, spec, input, target)
    }

    fn resolvers(&self) -> dispatcher_core::action::Resolvers {
        self.0.resolvers()
    }
}

struct SharedAudit(Arc<dyn AuditSink>);

impl AuditSink for SharedAudit {
    fn record(&self, record: &AuditRecord) {
        self.0.record(record);
    }
}
