//! [`BrowserBridge`]: the daemon side of the browser bridge
//! (ARCHITECTURE.md §8c). A registry service holding the connected
//! extensions ("peers"), the capture buffer and cookie sync state, and the
//! server for the bridge socket.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dispatcher_core::action::{
    ApprovalBroker, BROWSER_EXTENSION_CLIENT, Caller, CancellationToken, ErrorCode, Invocation,
    Registry,
};
use dispatcher_core::events::{Event, EventBus};
use dispatcher_core::secrets::{Secret, SecretKey, SecretStore};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};

use crate::capture::{CaptureBuffer, DEFAULT_MAX_CAPTURES, MAX_CAPTURE_BODY_BYTES};
use crate::cdp::CdpSessions;
use crate::config::{ConfigStore, covers, normalize_domain};
use crate::consent::{
    self, ConsentEffect, ConsentKind, ConsentRequest, ConsentState, ENDED_CONSENT_TTL_MS,
    PeerConsent,
};
use crate::framing::{read_line, write_line};
use crate::wire::POPUP_ACTIONS;
use crate::wire::{
    Cookie, DaemonInfo, ExtensionInfo, MAX_FROM_EXTENSION_BYTES, MAX_TO_EXTENSION_BYTES,
    PROTOCOL_VERSION, PeerCapture, PeerConfig, RawCapture, ToDaemon, ToExtension, WireError,
    extension_id_of,
};

/// The keychain service of synced cookies: `dispatcher:browser`.
pub const COOKIE_WORKSPACE: &str = "browser";
/// The keychain account prefix of synced cookies: `cookies/<domain>`.
pub const COOKIE_ENVIRONMENT: &str = "cookies";

/// The secret key holding `domain`'s cookies.
pub fn cookie_key(domain: &str) -> SecretKey {
    SecretKey::new(COOKIE_WORKSPACE, COOKIE_ENVIRONMENT, domain)
}

/// `<daemon socket>` with the extension `browser.sock`:
/// `daemon.sock` → `daemon.browser.sock`, in the same private directory.
pub fn bridge_socket_path(daemon_socket: &Path) -> PathBuf {
    daemon_socket.with_extension("browser.sock")
}

/// How long the handshake may take.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Captures arriving within this window share one `BrowserChanged` event.
const EMIT_INTERVAL: Duration = Duration::from_millis(500);
/// A command without its own timeout waits this long for an answer.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// Why a command to the extension failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BridgeError {
    #[error(
        "the browser extension is not connected: install it, run `dispatch browser install`, \
         and keep the daemon running (`dispatch daemon start`)"
    )]
    NotConnected,
    #[error(
        "the message to the extension is {size} bytes, over Chrome's 1 MiB native-messaging limit"
    )]
    TooLarge { size: usize },
    #[error("the browser extension disconnected before answering")]
    Disconnected,
    #[error("the browser extension did not answer within {0:?}")]
    Timeout(Duration),
    #[error("cancelled")]
    Cancelled,
    #[error("the extension answered: {0}")]
    Remote(WireError),
    #[error("the extension's answer was malformed: {0}")]
    Malformed(String),
}

/// One connected extension (a browser profile).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerInfo {
    pub extension_id: String,
    pub version: String,
    pub user_agent: String,
    /// The `dispatch` version of the native host relaying it.
    pub native_host_version: String,
    /// When it connected, in Unix milliseconds.
    pub connected_ms: u64,
    /// Its native host ran in what looked like a coding agent's shell
    /// (`native_hello`'s `agent_env`): popup actions through it are
    /// refused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_relay: bool,
}

/// What `browser.cookies.list` reports for a synced domain: no names, no
/// values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CookieMeta {
    /// Cookies stored by the last sync.
    pub count: usize,
    /// When the last sync was stored, in Unix milliseconds.
    pub synced_ms: u64,
}

struct Peer {
    id: u64,
    info: PeerInfo,
    tx: mpsc::UnboundedSender<Arc<str>>,
}

struct Pending {
    peer: u64,
    tx: oneshot::Sender<Result<Value, WireError>>,
}

/// A consent change from the popup (pending, or recently ended).
struct ConsentRecord {
    info: PeerConsent,
    /// Withdraws the pending approval.
    cancel: CancellationToken,
    /// Unix milliseconds; `None` while pending.
    ended_ms: Option<u64>,
}

#[derive(Default)]
struct State {
    /// Oldest first.
    peers: Vec<Peer>,
    next_peer: u64,
    pending: HashMap<String, Pending>,
    capture: CaptureBuffer,
    cookies: BTreeMap<String, CookieMeta>,
    last_emit: Option<Instant>,
    emit_scheduled: bool,
    /// Oldest first.
    consents: Vec<ConsentRecord>,
}

impl State {
    /// Drops consents that ended more than [`ENDED_CONSENT_TTL_MS`] ago.
    fn prune_consents(&mut self, now: u64) {
        self.consents.retain(|c| {
            c.ended_ms
                .is_none_or(|t| now.saturating_sub(t) < ENDED_CONSENT_TTL_MS)
        });
    }
}

/// The bridge service. Cheap to share (`Arc`); every method is safe to
/// call from any task. Locks are never held across an `.await`.
pub struct BrowserBridge {
    config: Arc<ConfigStore>,
    /// Dispatcher-launched browsers (CDP, ARCHITECTURE.md §8d).
    cdp: Arc<CdpSessions>,
    state: Mutex<State>,
    events: OnceLock<EventBus>,
    secrets: OnceLock<Arc<dyn SecretStore>>,
    runtime: OnceLock<Handle>,
    /// Weak: the registry owns this service.
    registry: OnceLock<Weak<Registry>>,
    socket: Mutex<Option<PathBuf>>,
    next_command: AtomicU64,
    me: Weak<BrowserBridge>,
}

impl fmt::Debug for BrowserBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserBridge")
            .field("config", &self.config)
            .field("peers", &self.peers().len())
            .field("socket", &self.socket_path())
            .finish_non_exhaustive()
    }
}

impl BrowserBridge {
    pub fn new(config: Arc<ConfigStore>) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            cdp: Arc::new(CdpSessions::new(me.clone(), Arc::clone(&config))),
            config,
            state: Mutex::new(State::default()),
            events: OnceLock::new(),
            secrets: OnceLock::new(),
            runtime: OnceLock::new(),
            registry: OnceLock::new(),
            socket: Mutex::new(None),
            next_command: AtomicU64::new(1),
            me: me.clone(),
        })
    }

    /// The registry, once bound: for actions that run other actions as
    /// their caller (`browser.capture.import` writing an environment).
    pub(crate) fn registry(&self) -> Option<Arc<Registry>> {
        self.registry.get().and_then(Weak::upgrade)
    }

    /// Gives the bridge the registry (for the popup's actions), its event
    /// bus, the secret store and the runtime to serve on. The first call
    /// wins.
    pub fn bind(&self, registry: &Arc<Registry>, secrets: Arc<dyn SecretStore>, runtime: Handle) {
        let _ = self.registry.set(Arc::downgrade(registry));
        let _ = self.events.set(registry.events().clone());
        let _ = self.secrets.set(secrets);
        let _ = self.runtime.set(runtime);
    }

    pub fn config(&self) -> &Arc<ConfigStore> {
        &self.config
    }

    /// The Dispatcher-launched browser sessions.
    pub fn cdp(&self) -> &Arc<CdpSessions> {
        &self.cdp
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The socket the bridge listens on, if it does.
    pub fn socket_path(&self) -> Option<PathBuf> {
        self.socket
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Connected extensions, oldest first.
    pub fn peers(&self) -> Vec<PeerInfo> {
        self.lock().peers.iter().map(|p| p.info.clone()).collect()
    }

    pub fn is_connected(&self) -> bool {
        !self.lock().peers.is_empty()
    }

    /// Whether the bridge has work that should keep an idle daemon alive: a
    /// capture in progress, or a running browser session.
    pub fn busy(&self) -> bool {
        self.lock().capture.active || self.cdp.count() > 0
    }

    /// Masks and stores captures (from the extension or a CDP session).
    pub(crate) fn ingest_captures(&self, raws: Vec<RawCapture>) {
        let kept = self.lock().capture.ingest(raws);
        if kept > 0 {
            self.emit_changed(false);
        }
    }

    /// Sync metadata by domain.
    pub fn cookie_meta(&self) -> BTreeMap<String, CookieMeta> {
        self.lock().cookies.clone()
    }

    /// Runs `f` on the capture buffer.
    pub fn with_captures<T>(&self, f: impl FnOnce(&CaptureBuffer) -> T) -> T {
        f(&self.lock().capture)
    }

    /// Turns capture on (replacing the filter) and tells every peer.
    pub fn start_capture(&self, domains: Vec<String>, max: Option<usize>) {
        self.lock()
            .capture
            .start(domains, max.unwrap_or(DEFAULT_MAX_CAPTURES));
        self.push_config();
        self.emit_changed(true);
    }

    /// Turns capture off and tells every peer. Returns the number kept.
    pub fn stop_capture(&self) -> usize {
        let count = {
            let mut state = self.lock();
            state.capture.stop();
            state.capture.len()
        };
        self.push_config();
        self.emit_changed(true);
        count
    }

    /// Forgets every capture. Returns how many there were.
    pub fn clear_captures(&self) -> usize {
        let n = self.lock().capture.clear();
        self.emit_changed(true);
        n
    }

    /// The configuration as the extension sees it.
    pub fn peer_config(&self) -> PeerConfig {
        let domains = self.config.get().peer_domains();
        let mut state = self.lock();
        state.prune_consents(now_ms());
        PeerConfig {
            domains,
            capture: PeerCapture {
                active: state.capture.active,
                domains: state.capture.domains.clone(),
                max_body_bytes: MAX_CAPTURE_BODY_BYTES,
            },
            consents: state.consents.iter().map(|c| c.info.clone()).collect(),
        }
    }

    /// Consent changes from the popup: pending ones, then recently denied,
    /// expired or failed ones, oldest first.
    pub fn consents(&self) -> Vec<PeerConsent> {
        let mut state = self.lock();
        state.prune_consents(now_ms());
        state.consents.iter().map(|c| c.info.clone()).collect()
    }

    /// The pending consent of `kind` whose domain covers `host`, if any.
    pub fn pending_consent(&self, kind: ConsentKind, host: &str) -> Option<PeerConsent> {
        self.lock()
            .consents
            .iter()
            .filter(|c| c.ended_ms.is_none() && c.info.kind == kind)
            .find(|c| c.info.domain.as_deref().is_some_and(|d| covers(d, host)))
            .map(|c| c.info.clone())
    }

    /// Sends the current configuration to every peer (after a consent or
    /// capture change).
    pub fn push_config(&self) {
        let message = ToExtension::Config(self.peer_config());
        let Ok(line) = serde_json::to_string(&message) else {
            return;
        };
        let line: Arc<str> = line.into();
        for peer in &self.lock().peers {
            let _ = peer.tx.send(Arc::clone(&line));
        }
    }

    /// Emits `BrowserChanged`. Unless `force`, at most once per 500 ms: a
    /// burst of captures is announced once, a little later.
    pub(crate) fn emit_changed(&self, force: bool) {
        let Some(events) = self.events.get() else {
            return;
        };
        let event = {
            let mut state = self.lock();
            let now = Instant::now();
            let recent = state
                .last_emit
                .is_some_and(|t| now.duration_since(t) < EMIT_INTERVAL);
            if !force && recent {
                if !state.emit_scheduled
                    && let Some(handle) = self.runtime.get()
                {
                    state.emit_scheduled = true;
                    let me = self.me.clone();
                    drop(handle.spawn(async move {
                        tokio::time::sleep(EMIT_INTERVAL).await;
                        if let Some(bridge) = me.upgrade() {
                            bridge.emit_changed(true);
                        }
                    }));
                }
                return;
            }
            state.last_emit = Some(now);
            state.emit_scheduled = false;
            changed_event(&state, self.cdp.count())
        };
        events.emit(event);
    }

    /// Sends a command built by `make` (given the command id) to peer
    /// `peer`, then waits for its `result`, the timeout or `cancel`.
    async fn request_peer(
        &self,
        peer: u64,
        make: impl FnOnce(String) -> ToExtension,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value, BridgeError> {
        let id = self
            .next_command
            .fetch_add(1, Ordering::Relaxed)
            .to_string();
        let line = serde_json::to_string(&make(id.clone()))
            .map_err(|e| BridgeError::Malformed(e.to_string()))?;
        if line.len() > MAX_TO_EXTENSION_BYTES {
            return Err(BridgeError::TooLarge { size: line.len() });
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.lock();
            let target = state
                .peers
                .iter()
                .find(|p| p.id == peer)
                .ok_or(BridgeError::NotConnected)?;
            if target.tx.send(line.into()).is_err() {
                return Err(BridgeError::Disconnected);
            }
            state.pending.insert(id.clone(), Pending { peer, tx });
        }
        let outcome = tokio::select! {
            answer = rx => match answer {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(error)) => Err(BridgeError::Remote(error)),
                Err(_) => Err(BridgeError::Disconnected),
            },
            () = cancel.cancelled() => Err(BridgeError::Cancelled),
            () = tokio::time::sleep(timeout) => Err(BridgeError::Timeout(timeout)),
        };
        self.lock().pending.remove(&id);
        outcome
    }

    /// Peer ids, newest first.
    fn peer_ids(&self) -> Vec<u64> {
        self.lock().peers.iter().rev().map(|p| p.id).collect()
    }

    /// Sends a command to the newest peer; on a `result` error whose code
    /// is in `retry_on` (such as `no_tab`), tries the next one. The last
    /// error is returned when every peer failed.
    pub async fn request(
        &self,
        make: impl Fn(String) -> ToExtension,
        timeout: Duration,
        retry_on: &[&str],
        cancel: &CancellationToken,
    ) -> Result<Value, BridgeError> {
        let mut last = BridgeError::NotConnected;
        for peer in self.peer_ids() {
            match self.request_peer(peer, &make, timeout, cancel).await {
                Err(BridgeError::Remote(error)) if retry_on.contains(&error.code.as_str()) => {
                    last = BridgeError::Remote(error);
                }
                Err(BridgeError::NotConnected | BridgeError::Disconnected) => {
                    last = BridgeError::Disconnected;
                }
                other => return other,
            }
        }
        Err(last)
    }

    /// Asks the extension for `domain`'s cookies now and stores them.
    /// Returns how many were stored.
    pub async fn sync_cookies(
        &self,
        domain: &str,
        cancel: &CancellationToken,
    ) -> Result<usize, SyncError> {
        let domain = normalize_domain(domain).map_err(|e| SyncError::NotAllowed(e.to_string()))?;
        self.ensure_cookies_allowed(&domain)?;
        let value = self
            .request(
                |id| ToExtension::CookiesGet {
                    id,
                    domain: domain.clone(),
                },
                DEFAULT_COMMAND_TIMEOUT,
                // Another Chrome profile may have been granted the site.
                &["no_host_access"],
                cancel,
            )
            .await
            .map_err(SyncError::Bridge)?;
        #[derive(Deserialize)]
        struct CookiesResult {
            cookies: Vec<Cookie>,
        }
        let result: CookiesResult = serde_json::from_value(value)
            .map_err(|e| SyncError::Bridge(BridgeError::Malformed(e.to_string())))?;
        self.store_cookies(&domain, result.cookies).await
    }

    fn ensure_cookies_allowed(&self, domain: &str) -> Result<(), SyncError> {
        let config = self.config.get();
        match config.domains.get(domain) {
            Some(s) if s.cookies => Ok(()),
            _ => Err(SyncError::NotAllowed(format!(
                "cookie sync is not allowed for {domain}: allow it with \
                 `dispatch browser cookies allow {domain}`"
            ))),
        }
    }

    /// Stores a snapshot of `domain`'s cookies in the secret store, if the
    /// user allowed cookie sync for exactly that entry. Cookies whose own
    /// domain isn't covered by it are dropped.
    pub async fn store_cookies(
        &self,
        domain: &str,
        cookies: Vec<Cookie>,
    ) -> Result<usize, SyncError> {
        let domain = normalize_domain(domain).map_err(|e| SyncError::NotAllowed(e.to_string()))?;
        self.ensure_cookies_allowed(&domain)?;
        let cookies: Vec<Cookie> = cookies
            .into_iter()
            .filter(|c| {
                let cookie_domain = c.domain.trim_start_matches('.').to_ascii_lowercase();
                covers(&domain, &cookie_domain)
            })
            .collect();
        let count = cookies.len();
        let json = serde_json::to_string(&cookies)
            .map_err(|e| SyncError::Store(format!("cannot encode cookies: {e}")))?;
        let secret = Secret::new(json);
        let key = cookie_key(&domain);
        self.with_secrets(move |store| store.set(&key, &secret))
            .await?;
        self.lock().cookies.insert(
            domain,
            CookieMeta {
                count,
                synced_ms: now_ms(),
            },
        );
        Ok(count)
    }

    /// Deletes `domain`'s stored cookies.
    pub async fn delete_cookies(&self, domain: &str) -> Result<(), SyncError> {
        let key = cookie_key(domain);
        self.with_secrets(move |store| store.delete(&key)).await?;
        self.lock().cookies.remove(domain);
        Ok(())
    }

    /// `domain`'s stored cookies (for the M4 impersonated transport).
    pub async fn stored_cookies(&self, domain: &str) -> Result<Vec<Cookie>, SyncError> {
        let key = cookie_key(domain);
        let secret = self.with_secrets(move |store| store.get(&key)).await?;
        match secret {
            None => Ok(Vec::new()),
            Some(secret) => serde_json::from_str(secret.expose()).map_err(|_| {
                SyncError::Store(format!("the stored cookies of {domain} are not valid"))
            }),
        }
    }

    /// Runs a (possibly blocking) secret store call off the async threads.
    async fn with_secrets<T: Send + 'static>(
        &self,
        f: impl FnOnce(&dyn SecretStore) -> Result<T, dispatcher_core::SecretError> + Send + 'static,
    ) -> Result<T, SyncError> {
        let store = self
            .secrets
            .get()
            .cloned()
            .ok_or_else(|| SyncError::Store("no secret store".into()))?;
        let run = move || f(&*store).map_err(|e| SyncError::Store(e.to_string()));
        match self.runtime.get() {
            Some(handle) => handle
                .spawn_blocking(run)
                .await
                .map_err(|e| SyncError::Store(format!("secret store task failed: {e}")))?,
            None => run(),
        }
    }

    /// Binds the bridge socket at `path` (removing a stale socket file: the
    /// caller holds the daemon lock) with mode 0600, and serves it on the
    /// bound runtime until the returned server is shut down or dropped.
    pub fn serve(self: &Arc<Self>, path: &Path) -> io::Result<BridgeServer> {
        let handle = self
            .runtime
            .get()
            .cloned()
            .ok_or_else(|| io::Error::other("the browser bridge is not bound to a runtime"))?;
        if std::fs::symlink_metadata(path).is_ok() {
            std::fs::remove_file(path)?;
        }
        let listener = {
            let _entered = handle.enter();
            UnixListener::bind(path)?
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        *self.socket.lock().unwrap_or_else(PoisonError::into_inner) = Some(path.to_owned());
        tracing::info!(socket = %path.display(), "browser bridge listening");
        let stop = CancellationToken::new();
        let bridge = Arc::clone(self);
        let stop_accept = stop.clone();
        let task = handle.spawn(async move {
            loop {
                tokio::select! {
                    () = stop_accept.cancelled() => break,
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => {
                            let bridge = Arc::clone(&bridge);
                            let stop = stop_accept.clone();
                            drop(tokio::spawn(async move {
                                tokio::select! {
                                    () = stop.cancelled() => {}
                                    () = bridge.connection(stream) => {}
                                }
                            }));
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "browser bridge accept failed");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    },
                }
            }
        });
        Ok(BridgeServer {
            path: path.to_owned(),
            stop,
            task: Some(task),
            bridge: Arc::clone(self),
        })
    }

    /// One native host connection: handshake, then messages until it
    /// closes.
    async fn connection(self: Arc<Self>, stream: UnixStream) {
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let info = match tokio::time::timeout(HANDSHAKE_TIMEOUT, self.handshake(&mut reader)).await
        {
            Ok(Ok(info)) => info,
            Ok(Err(refusal)) => {
                tracing::warn!(code = %refusal.code, reason = %refusal.message, "browser bridge refused a connection");
                if let Ok(line) = serde_json::to_string(&ToExtension::Error {
                    code: refusal.code,
                    message: refusal.message,
                }) {
                    let _ = write_line(&mut write, line.as_bytes()).await;
                }
                let _ = write.shutdown().await;
                return;
            }
            Err(_) => {
                tracing::debug!("browser bridge handshake timed out");
                return;
            }
        };

        let (tx, mut rx) = mpsc::unbounded_channel::<Arc<str>>();
        let welcome = ToExtension::Welcome {
            protocol: PROTOCOL_VERSION,
            daemon: DaemonInfo {
                version: env!("CARGO_PKG_VERSION").to_owned(),
            },
            config: self.peer_config(),
        };
        if let Ok(line) = serde_json::to_string(&welcome) {
            let _ = tx.send(line.into());
        }
        let peer = {
            let mut state = self.lock();
            state.next_peer += 1;
            let id = state.next_peer;
            state.peers.push(Peer {
                id,
                info: info.clone(),
                tx: tx.clone(),
            });
            id
        };
        tracing::info!(extension = %info.extension_id, version = %info.version, "browser extension connected");
        self.emit_changed(true);
        // Unregisters the peer however this future ends (closed, or dropped
        // when the server stops).
        let _guard = PeerGuard {
            bridge: Arc::clone(&self),
            peer,
            extension: info.extension_id.clone(),
        };

        let writer = tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if write_line(&mut write, line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });

        loop {
            let line = match read_line(&mut reader, MAX_FROM_EXTENSION_BYTES).await {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "browser bridge read failed");
                    break;
                }
            };
            let message: ToDaemon = match serde_json::from_slice(&line) {
                Ok(message) => message,
                Err(e) => {
                    tracing::debug!(error = %e, "ignoring a malformed bridge message");
                    continue;
                }
            };
            self.on_message(peer, &tx, message).await;
        }

        writer.abort();
    }

    /// `native_hello`, then `hello` from a trusted extension.
    async fn handshake(
        &self,
        reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    ) -> Result<PeerInfo, WireError> {
        let refuse = |code: &str, message: String| WireError {
            code: code.to_owned(),
            message,
        };
        let mut native: Option<(String, String, bool)> = None;
        loop {
            let line = read_line(reader, MAX_FROM_EXTENSION_BYTES)
                .await
                .map_err(|e| refuse("bad_request", e.to_string()))?
                .ok_or_else(|| refuse("closed", "closed during the handshake".into()))?;
            let message: ToDaemon = serde_json::from_slice(&line)
                .map_err(|e| refuse("bad_request", format!("not a bridge message: {e}")))?;
            match (message, &native) {
                (
                    ToDaemon::NativeHello {
                        protocol,
                        origin,
                        native_host,
                        agent_env,
                    },
                    None,
                ) => {
                    check_protocol(protocol)?;
                    native = Some((origin, native_host.version, agent_env));
                }
                (
                    ToDaemon::Hello {
                        protocol,
                        extension,
                    },
                    Some((origin, host_version, agent_env)),
                ) => {
                    check_protocol(protocol)?;
                    let mut info = self.trust(origin, host_version, extension)?;
                    info.agent_relay = *agent_env;
                    return Ok(info);
                }
                (_, None) => {
                    return Err(refuse(
                        "bad_request",
                        "expected native_hello first; connect through `dispatch browser native-host`"
                            .into(),
                    ));
                }
                // Captures or results racing the extension's hello: drop.
                (_, Some(_)) => {}
            }
        }
    }

    fn trust(
        &self,
        origin: &str,
        host_version: &str,
        extension: ExtensionInfo,
    ) -> Result<PeerInfo, WireError> {
        let from_chrome = extension_id_of(origin);
        if from_chrome != Some(extension.id.as_str()) {
            return Err(WireError {
                code: "untrusted_extension".into(),
                message: format!(
                    "the extension says it is {}, but Chrome started the native host for {origin}",
                    extension.id
                ),
            });
        }
        // Re-read: `dispatch browser install --extension-id` may have just
        // added it.
        if let Err(e) = self.config.reload() {
            tracing::warn!(error = %e, "cannot re-read browser.toml");
        }
        if !self.config.get().trusts(&extension.id) {
            return Err(WireError {
                code: "untrusted_extension".into(),
                message: format!(
                    "extension {} is not trusted; trust it with \
                     `dispatch browser install --extension-id {}`",
                    extension.id, extension.id
                ),
            });
        }
        Ok(PeerInfo {
            extension_id: extension.id,
            version: extension.version,
            user_agent: extension.user_agent,
            native_host_version: host_version.to_owned(),
            connected_ms: now_ms(),
            agent_relay: false,
        })
    }

    async fn on_message(&self, peer: u64, tx: &mpsc::UnboundedSender<Arc<str>>, message: ToDaemon) {
        match message {
            ToDaemon::Result {
                id,
                ok,
                result,
                error,
            } => {
                let pending = {
                    let mut state = self.lock();
                    match state.pending.get(&id) {
                        Some(p) if p.peer == peer => state.pending.remove(&id),
                        _ => None,
                    }
                };
                if let Some(pending) = pending {
                    let answer = if ok {
                        Ok(result.unwrap_or(Value::Null))
                    } else {
                        Err(error.unwrap_or_else(|| WireError {
                            code: "failed".into(),
                            message: "the extension reported an error without details".into(),
                        }))
                    };
                    let _ = pending.tx.send(answer);
                }
            }
            ToDaemon::Captured { mut requests } => {
                // The source is ours to set.
                for r in &mut requests {
                    r.source = None;
                }
                self.ingest_captures(requests);
            }
            ToDaemon::Cookies { domain, cookies } => {
                match self.store_cookies(&domain, cookies).await {
                    Ok(count) => tracing::debug!(%domain, count, "stored synced cookies"),
                    Err(SyncError::NotAllowed(_)) => {
                        tracing::warn!(%domain, "dropped cookies for a domain without consent");
                    }
                    Err(e) => tracing::warn!(%domain, error = %e, "cannot store synced cookies"),
                }
            }
            ToDaemon::Hello { extension, .. } => {
                // The extension's service worker restarted behind the same
                // native host: refresh its details and resend the state.
                {
                    let mut state = self.lock();
                    if let Some(p) = state.peers.iter_mut().find(|p| p.id == peer)
                        && p.info.extension_id == extension.id
                    {
                        p.info.version = extension.version;
                        p.info.user_agent = extension.user_agent;
                    }
                }
                let welcome = ToExtension::Welcome {
                    protocol: PROTOCOL_VERSION,
                    daemon: DaemonInfo {
                        version: env!("CARGO_PKG_VERSION").to_owned(),
                    },
                    config: self.peer_config(),
                };
                if let Ok(line) = serde_json::to_string(&welcome) {
                    let _ = tx.send(line.into());
                }
            }
            ToDaemon::Action { id, action, input } => {
                let (extension, agent_relay) = self
                    .lock()
                    .peers
                    .iter()
                    .find(|p| p.id == peer)
                    .map(|p| (p.info.extension_id.clone(), p.info.agent_relay))
                    .unwrap_or_default();
                let me = self.me.clone();
                let tx = tx.clone();
                // Run it off the read loop: an action may wait on the bridge.
                let run = async move {
                    let outcome = match me.upgrade() {
                        Some(bridge) => {
                            bridge
                                .popup_action(&extension, agent_relay, action, input)
                                .await
                        }
                        None => Err(WireError {
                            code: "failed".into(),
                            message: "the daemon is shutting down".into(),
                        }),
                    };
                    let reply = json_result(&id, outcome);
                    if let Ok(line) = serde_json::to_string(&reply) {
                        let _ = tx.send(line.into());
                    }
                };
                match self.runtime.get() {
                    Some(handle) => drop(handle.spawn(run)),
                    None => run.await,
                }
            }
            ToDaemon::NativeHello { .. } | ToDaemon::Unknown => {}
        }
    }
}

impl BrowserBridge {
    /// Runs one of [`POPUP_ACTIONS`] for the popup of `extension`. A
    /// consent change becomes a pending approval and the answer says so
    /// (`{"pending": true, "consent": ...}`); a revoke applies at once and
    /// withdraws a pending ask for the same thing.
    async fn popup_action(
        self: &Arc<Self>,
        extension: &str,
        agent_relay: bool,
        action: String,
        input: Value,
    ) -> Result<Value, WireError> {
        if !POPUP_ACTIONS.contains(&action.as_str()) {
            return Err(WireError {
                code: "not_allowed".into(),
                message: format!("the extension may not run {action}"),
            });
        }
        // Popup actions run as the user: not through a relay a coding agent
        // may have started (and be feeding).
        if agent_relay {
            return Err(WireError {
                code: "not_allowed".into(),
                message: format!(
                    "{action} refused: this browser connection's native host ran in a coding \
                     agent's shell. Start the browser yourself, or use `dispatch browser ...` in \
                     your own terminal"
                ),
            });
        }
        let Some(registry) = self.registry() else {
            return Err(WireError {
                code: "failed".into(),
                message: "the daemon is shutting down".into(),
            });
        };
        let caller = Caller::Ui {
            client: format!("{BROWSER_EXTENSION_CLIENT}{extension}"),
        };
        let effect = consent::classify(&action, &input).map_err(|message| WireError {
            code: ErrorCode::InvalidInput.as_str().to_owned(),
            message,
        })?;
        match effect {
            ConsentEffect::Grant(request) => {
                let capture = {
                    let state = self.lock();
                    state.capture.active.then(|| state.capture.domains.clone())
                };
                if !request.already_granted(&self.config.get(), capture.as_deref()) {
                    let consent = self.ask_consent(&registry, caller, action, input, request)?;
                    return Ok(serde_json::json!({ "pending": true, "consent": consent }));
                }
            }
            ConsentEffect::Withdraw(kind, domain) => {
                self.withdraw_consents(kind, domain.as_deref())
            }
            ConsentEffect::None => {}
        }
        invoke_as(&registry, action, input, caller).await
    }

    /// Parks a consent change until the user confirms it in Dispatcher
    /// (the app's approval card, or `dispatch approvals`), then applies it
    /// as `caller`. Returns the pending consent at once; an identical one
    /// already pending is returned instead of asking twice.
    fn ask_consent(
        self: &Arc<Self>,
        registry: &Arc<Registry>,
        caller: Caller,
        action: String,
        input: Value,
        request: ConsentRequest,
    ) -> Result<PeerConsent, WireError> {
        if let Some(existing) = self
            .lock()
            .consents
            .iter()
            .find(|c| c.ended_ms.is_none() && request.same_as(&c.info))
        {
            return Ok(existing.info.clone());
        }
        let unsupported = |message: &str| WireError {
            code: ErrorCode::Unsupported.as_str().to_owned(),
            message: message.to_owned(),
        };
        let handle = self
            .runtime
            .get()
            .cloned()
            .ok_or_else(|| unsupported("the browser bridge is not running in the daemon"))?;
        let broker = registry.services().get::<ApprovalBroker>().ok_or_else(|| {
            unsupported("confirming a consent change needs the daemon's approvals")
        })?;
        let cancel = CancellationToken::new();
        let (pending, wait) = broker
            .ask_patiently(
                registry.events(),
                &caller,
                &action,
                &input,
                request.ask(),
                cancel.clone(),
            )
            .map_err(|e| WireError {
                code: e.code.as_str().to_owned(),
                message: e.message,
            })?;
        let info = PeerConsent {
            id: pending.approval_id.clone(),
            kind: request.kind,
            action: action.clone(),
            domain: request.domain.clone(),
            domains: request.domains.clone(),
            state: ConsentState::Pending,
            message: None,
            created_ms: pending.created_ms,
            expires_ms: pending.expires_ms,
        };
        {
            let mut state = self.lock();
            state.consents.retain(|c| !request.same_as(&c.info));
            state.consents.push(ConsentRecord {
                info: info.clone(),
                cancel,
                ended_ms: None,
            });
        }
        tracing::info!(%action, id = %info.id, "a consent change from the browser waits for confirmation");
        self.push_config();
        let me = self.me.clone();
        let registry = Arc::downgrade(registry);
        let id = info.id.clone();
        drop(handle.spawn(async move {
            let answer = wait.await;
            let ended = match answer {
                Ok(()) => {
                    let Some(registry) = registry.upgrade() else {
                        return;
                    };
                    match invoke_as(&registry, action, input, caller).await {
                        Ok(_) => None,
                        Err(e) => Some((ConsentState::Failed, Some(e.message))),
                    }
                }
                Err(e) if e.code == ErrorCode::Cancelled => None,
                Err(e) => {
                    let expired = e
                        .details
                        .as_ref()
                        .and_then(|d| d.get("outcome"))
                        .and_then(Value::as_str)
                        == Some("expired");
                    let state = if expired {
                        ConsentState::Expired
                    } else {
                        ConsentState::Denied
                    };
                    Some((state, Some(e.message)))
                }
            };
            if let Some(bridge) = me.upgrade() {
                bridge.finish_consent(&id, ended);
            }
        }));
        Ok(info)
    }

    /// A consent ended: applied or withdrawn (`None`: it leaves the list),
    /// or denied, expired or failed (kept a while, so the popup can say).
    fn finish_consent(&self, id: &str, ended: Option<(ConsentState, Option<String>)>) {
        {
            let mut state = self.lock();
            match ended {
                None => state.consents.retain(|c| c.info.id != id),
                Some((outcome, message)) => {
                    if let Some(c) = state.consents.iter_mut().find(|c| c.info.id == id) {
                        c.info.state = outcome;
                        c.info.message = message;
                        c.ended_ms = Some(now_ms());
                    }
                }
            }
        }
        self.push_config();
    }

    /// A revoke from the popup: withdraws pending asks of `kind` (for
    /// `domain`, or any) and forgets ended ones.
    fn withdraw_consents(&self, kind: ConsentKind, domain: Option<&str>) {
        let changed = {
            let mut state = self.lock();
            let before = state.consents.len();
            state.consents.retain(|c| {
                if !consent::withdraws(kind, domain, &c.info) {
                    return true;
                }
                if c.ended_ms.is_none() {
                    // The waiting task removes it once the broker reports
                    // the cancellation.
                    c.cancel.cancel();
                    return true;
                }
                false
            });
            state.consents.len() != before
        };
        if changed {
            self.push_config();
        }
    }
}

/// Invokes `action` as `caller`, with its error as a wire error.
async fn invoke_as(
    registry: &Registry,
    action: String,
    input: Value,
    caller: Caller,
) -> Result<Value, WireError> {
    registry
        .invoke(Invocation::new(action, input, caller))
        .await
        .map_err(|e| WireError {
            code: e.code.as_str().to_owned(),
            message: e.message,
        })
}

/// A `result` message for the extension.
fn json_result(id: &str, outcome: Result<Value, WireError>) -> Value {
    match outcome {
        Ok(result) => serde_json::json!({"type": "result", "id": id, "ok": true, "result": result}),
        Err(error) => serde_json::json!({"type": "result", "id": id, "ok": false, "error": error}),
    }
}

struct PeerGuard {
    bridge: Arc<BrowserBridge>,
    peer: u64,
    extension: String,
}

impl Drop for PeerGuard {
    fn drop(&mut self) {
        {
            let mut state = self.bridge.lock();
            state.peers.retain(|p| p.id != self.peer);
            // Dropping the senders fails the waiting commands with
            // `Disconnected`.
            state.pending.retain(|_, p| p.peer != self.peer);
        }
        tracing::info!(extension = %self.extension, "browser extension disconnected");
        self.bridge.emit_changed(true);
    }
}

fn changed_event(state: &State, sessions: usize) -> Event {
    Event::BrowserChanged {
        connected: !state.peers.is_empty(),
        peers: state.peers.len(),
        capturing: state.capture.active,
        captured: state.capture.len(),
        sessions,
    }
}

fn check_protocol(protocol: u32) -> Result<(), WireError> {
    if protocol == PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(WireError {
            code: "protocol_mismatch".into(),
            message: format!(
                "bridge protocol {protocol} is not supported; this daemon speaks {PROTOCOL_VERSION}: \
                 update the extension or `dispatch`"
            ),
        })
    }
}

/// Why a cookie sync failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SyncError {
    #[error("{0}")]
    NotAllowed(String),
    #[error(transparent)]
    Bridge(BridgeError),
    #[error("secret store: {0}")]
    Store(String),
}

/// Unix milliseconds, saturating.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// A running bridge socket server. [`shutdown`](Self::shutdown) (or drop)
/// stops accepting, closes every connection and removes the socket file.
pub struct BridgeServer {
    path: PathBuf,
    stop: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
    bridge: Arc<BrowserBridge>,
}

impl fmt::Debug for BridgeServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeServer")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl BridgeServer {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stops the server and waits for the accept loop to end.
    pub async fn shutdown(mut self) {
        self.stop.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        self.cleanup();
    }

    fn cleanup(&self) {
        *self
            .bridge
            .socket
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        if let Err(e) = std::fs::remove_file(&self.path)
            && e.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(socket = %self.path.display(), error = %e, "cannot remove the bridge socket");
        }
    }
}

impl Drop for BridgeServer {
    fn drop(&mut self) {
        if self.task.is_some() {
            self.stop.cancel();
            self.cleanup();
        }
    }
}
