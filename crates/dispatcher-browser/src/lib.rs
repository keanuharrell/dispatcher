//! The browser bridge (ARCHITECTURE.md §8c): Dispatcher's Chrome extension
//! talks to the daemon through Chrome native messaging, relayed by
//! `dispatch browser native-host` to a private bridge socket.
//!
//! - [`register`] installs the [`BrowserBridge`] service (keyed
//!   `Arc<BrowserBridge>`), the [`InPageTransport`] for
//!   `mode = "in_page"`, core's `BrowserSession` service ([`SyncedSession`]:
//!   per-domain enablement and synced cookies for `request.send`) and the
//!   `browser.*` actions;
//! - [`BrowserPolicy`] wraps the host's approval policy so browser sessions
//!   always need approval unless a domain allows agents;
//! - [`bind`] (after the registry is built) gives the bridge the event bus,
//!   the secret store and the runtime; [`serve`] (the daemon) listens on
//!   the bridge socket;
//! - [`native_host::run`] is the relay; [`install`] writes the host
//!   manifests.
//!
//! Depends on core only.

pub mod actions;
pub mod bridge;
pub mod browse;
pub mod capture;
pub mod cdp;
pub mod config;
pub mod framing;
pub mod host_setup;
pub mod install;
pub mod native_host;
pub mod policy;
pub mod session;
pub mod transport;
pub mod wire;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dispatcher_core::action::{
    ApprovalPolicy, AuditSink, Registry, RegistryBuilder, RegistryError,
};
use dispatcher_core::secrets::SecretStore;
use dispatcher_core::session::BrowserSession;
use dispatcher_core::state::Workspaces;
use dispatcher_core::transport::Transports;
use tokio::runtime::Handle;

pub use bridge::{
    BridgeError, BridgeServer, BrowserBridge, PeerInfo, bridge_socket_path, cookie_key,
};
pub use config::{AgentAccess, BrowserConfig, ConfigStore, DomainSettings, default_config_path};
pub use host_setup::NativeHostSetup;
pub use policy::BrowserPolicy;
pub use session::SyncedSession;
pub use transport::InPageTransport;

/// How [`register`] sets the module up.
#[derive(Clone)]
pub struct BrowserOptions {
    /// `browser.toml` (default: [`default_config_path`]); `None` keeps
    /// consent in memory only (tests).
    pub config_path: Option<PathBuf>,
    /// Where in-page fetches are audited (the host's audit sink).
    pub audit: Option<Arc<dyn AuditSink>>,
    /// Where `browser.host.*` installs the native-messaging host, and what
    /// it runs (default: this user's directories, install unsupported).
    pub native_host: NativeHostSetup,
}

impl Default for BrowserOptions {
    fn default() -> Self {
        Self {
            config_path: default_config_path(),
            audit: None,
            native_host: NativeHostSetup::detect(),
        }
    }
}

impl fmt::Debug for BrowserOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserOptions")
            .field("config_path", &self.config_path)
            .field("audit", &self.audit.is_some())
            .field("native_host", &self.native_host)
            .finish()
    }
}

/// Installs the bridge service, the in-page transport (into core's
/// `Transports`, which must be installed first), the `BrowserSession`
/// service and the `browser.*` actions. Returns the bridge.
pub fn register(
    builder: &mut RegistryBuilder,
    options: BrowserOptions,
) -> Result<Arc<BrowserBridge>, RegistryError> {
    let bridge = BrowserBridge::new(Arc::new(ConfigStore::open(options.config_path)));
    builder.insert_service::<Arc<BrowserBridge>>(Arc::clone(&bridge));
    builder.insert_service::<Arc<NativeHostSetup>>(Arc::new(options.native_host));
    builder.insert_service::<Arc<dyn BrowserSession>>(Arc::new(SyncedSession::new(
        Arc::clone(&bridge),
        options.audit.clone(),
    )));
    match builder.get_service::<Transports>() {
        Some(transports) => transports.install(Arc::new(InPageTransport::new(
            Arc::clone(&bridge),
            options.audit,
        ))),
        None => tracing::warn!("no Transports service; the in-page transport is not installed"),
    }
    use actions::*;
    builder
        .register(Status)?
        .register(Domains)?
        .register(ListCookies)?
        .register(AllowCookies)?
        .register(RevokeCookies)?
        .register(SyncCookies)?
        .register(AllowInPage)?
        .register(RevokeInPage)?
        .register(AllowImpersonate)?
        .register(RevokeImpersonate)?
        .register(AllowAgents)?
        .register(RevokeAgents)?
        .register(AllowPageAuth)?
        .register(RevokePageAuth)?
        .register(StartCapture)?
        .register(StopCapture)?
        .register(Captures)?
        .register(SaveCapture)?
        .register(ClearCaptures)?;
    builder
        .register(host_setup::HostStatus)?
        .register(host_setup::HostInstall)?
        .register(host_setup::HostUninstall)?;
    use browse::*;
    builder
        .register(StartSession)?
        .register(StopSession)?
        .register(ListSessions)?
        .register(Navigate)?
        .register(TakeSnapshot)?
        .register(Click)?
        .register(TypeText)?
        .register(Screenshot)?
        .register(WaitFor)?
        .register(Eval)?;
    Ok(bridge)
}

/// [`BrowserPolicy`] around `inner`, for a builder [`register`] ran on
/// (`inner` itself otherwise). Uses the builder's `Workspaces` service to
/// recognize in-page `request.send`s.
pub fn wrap_policy(
    builder: &RegistryBuilder,
    inner: Arc<dyn ApprovalPolicy>,
) -> Arc<dyn ApprovalPolicy> {
    let Some(bridge) = builder.get_service::<Arc<BrowserBridge>>() else {
        return inner;
    };
    let mut policy = BrowserPolicy::new(inner, Arc::clone(&*bridge));
    if let Some(workspaces) = builder.get_service::<Workspaces>() {
        policy = policy.with_workspaces(workspaces);
    }
    Arc::new(policy)
}

/// The bridge of a built registry, if the module is installed.
pub fn bridge(registry: &Registry) -> Option<Arc<BrowserBridge>> {
    registry
        .services()
        .get::<Arc<BrowserBridge>>()
        .map(|b| Arc::clone(&*b))
}

/// Binds the bridge to the registry (its events, its secret store, and
/// itself for the popup's actions) and to `runtime`. A no-op without the
/// module.
pub fn bind(registry: &Arc<Registry>, runtime: Handle) {
    let Some(bridge) = bridge(registry) else {
        return;
    };
    let Some(secrets) = registry.services().get::<Arc<dyn SecretStore>>() else {
        tracing::warn!("no secret store; cookie sync is unavailable");
        return;
    };
    bridge.bind(registry, Arc::clone(&*secrets), runtime);
}

/// Serves the bridge socket next to `daemon_socket`
/// ([`bridge_socket_path`]). `None` without the module.
pub fn serve(registry: &Registry, daemon_socket: &Path) -> Option<io::Result<BridgeServer>> {
    let bridge = bridge(registry)?;
    Some(bridge.serve(&bridge_socket_path(daemon_socket)))
}
