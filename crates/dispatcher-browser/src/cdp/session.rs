//! [`CdpSessions`]: the Dispatcher-launched browsers and what agents do with
//! them (ARCHITECTURE.md §8d).
//!
//! A session is one Chrome process, its [`CdpClient`], one **page** (the tab
//! agents drive) and background tabs opened for in-page requests. A task
//! per session follows its events: page URL and title, dialogs, captures
//! and the page's own `Authorization` headers (for `page_auth` domains).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use dispatcher_core::action::{ActionError, Caller, CancellationToken};
use dispatcher_core::secrets::Secret;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Child;
use tokio::sync::broadcast;

use super::client::{CdpClient, CdpError, CdpEvent};
use super::launch::{ChromeLauncher, LaunchSpec, Launcher, create_private_dir};
use super::network::{self, NetworkTracker};
use super::snapshot::{self, Snapshot};
use crate::bridge::{BrowserBridge, now_ms};
use crate::config::{AgentAccess, ConfigStore, covers};
use crate::wire::{FetchResult, NameValue, Redirect};

/// Overrides `<data dir>/dispatcher/browser` (profiles, screenshots).
pub const DATA_DIR_ENV: &str = "DISPATCHER_BROWSER_DATA";

/// `$DISPATCHER_BROWSER_DATA`, else `<data dir>/dispatcher/browser`.
pub fn default_data_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(DATA_DIR_ENV).filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    dirs::data_dir().map(|d| d.join("dispatcher").join("browser"))
}

/// How long Chrome may take to answer its first command.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a borrowed `Authorization` header stays usable.
pub const PAGE_AUTH_TTL: Duration = Duration::from_secs(5 * 60);
/// Screenshots kept in the screenshots directory.
const KEEP_SCREENSHOTS: usize = 50;
/// The largest screenshot returned inline (base64).
pub const MAX_INLINE_SCREENSHOT: usize = 1024 * 1024;
/// In-page response bodies are cut here (like the extension's).
const MAX_IN_PAGE_BODY: usize = 32 * 1024 * 1024;
/// `browser.eval` values longer than this (as JSON) are cut.
const MAX_EVAL_JSON: usize = 64 * 1024;
/// The longest text `browser.type` sends.
pub const MAX_TYPE_CHARS: usize = 10_000;

fn failed(message: impl Into<String>) -> ActionError {
    ActionError::failed(message)
}

fn cdp_error(e: CdpError) -> ActionError {
    match e {
        CdpError::Closed => failed("the browser session closed (was the window closed?)")
            .with_details(json!({ "kind": "session_closed" })),
        CdpError::Cancelled => ActionError::cancelled("cancelled"),
        other => failed(other.to_string()),
    }
}

/// A tab the session attached to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Tab {
    target_id: String,
    /// The flat CDP session of the target.
    session_id: String,
    url: String,
    title: String,
}

/// A borrowed page header (in memory only).
struct Borrowed {
    value: Secret,
    at: Instant,
}

#[derive(Default)]
struct State {
    page: Option<Tab>,
    /// Background tabs for in-page requests, by origin.
    background: BTreeMap<String, Tab>,
    /// Hosts agents were approved for in this session.
    approved_hosts: BTreeSet<String>,
    /// The page's latest `Authorization` per request origin (page_auth
    /// domains only).
    page_auth: HashMap<String, Borrowed>,
    network: NetworkTracker,
}

/// What `browser.session.list` shows for a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionInfo {
    /// Pass as `session` to the browser actions, e.g. "s1".
    pub session: String,
    pub profile: String,
    pub profile_dir: String,
    pub headless: bool,
    /// e.g. "Chrome/131.0.6778.85".
    pub browser_version: String,
    /// The page's URL ("about:blank" before any navigation).
    pub url: String,
    pub title: String,
    /// Unix milliseconds.
    pub started_ms: u64,
    /// Hosts agents were approved for in this session.
    pub approved_hosts: Vec<String>,
    /// Background tabs opened for in-page requests (origins).
    pub background_tabs: Vec<String>,
}

/// One running browser.
pub struct CdpSession {
    id: String,
    profile: String,
    profile_dir: PathBuf,
    headless: bool,
    started_ms: u64,
    browser_version: String,
    client: CdpClient,
    child: Mutex<Option<Child>>,
    state: Mutex<State>,
    config: Arc<ConfigStore>,
    bridge: Weak<BrowserBridge>,
    screenshots: Option<PathBuf>,
    next_shot: AtomicU64,
}

impl fmt::Debug for CdpSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdpSession")
            .field("id", &self.id)
            .field("profile", &self.profile)
            .field("headless", &self.headless)
            .finish_non_exhaustive()
    }
}

/// The running sessions. A service of the browser bridge
/// ([`BrowserBridge::cdp`]).
pub struct CdpSessions {
    bridge: Weak<BrowserBridge>,
    config: Arc<ConfigStore>,
    launcher: RwLock<Arc<dyn Launcher>>,
    data_dir: RwLock<Option<PathBuf>>,
    sessions: Mutex<BTreeMap<u64, Arc<CdpSession>>>,
    /// Profiles being started (not yet in `sessions`).
    starting: Mutex<BTreeSet<String>>,
    next: AtomicU64,
}

impl fmt::Debug for CdpSessions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdpSessions")
            .field("sessions", &self.count())
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A profile name: `[a-z0-9_-]{1,32}`.
pub fn valid_profile(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// The host of `url`, lowercased.
pub fn host_of(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()?
        .host_str()
        .map(str::to_ascii_lowercase)
}

/// Checks a URL an action wants to open: `http(s)` or `about:blank` only.
pub fn check_url(raw: &str) -> Result<url::Url, ActionError> {
    let url = url::Url::parse(raw.trim())
        .map_err(|e| ActionError::invalid_input(format!("{raw:?} is not a URL: {e}")))?;
    match url.scheme() {
        "http" | "https" if url.host_str().is_some() => Ok(url),
        "about" if url.as_str() == "about:blank" => Ok(url),
        other => Err(ActionError::denied(format!(
            "only http(s) URLs (and about:blank) can be opened, not {other}: URLs"
        ))),
    }
}

fn is_user(caller: &Caller) -> bool {
    matches!(caller, Caller::Ui { .. } | Caller::Cli { .. })
}

impl CdpSessions {
    pub(crate) fn new(bridge: Weak<BrowserBridge>, config: Arc<ConfigStore>) -> Self {
        Self {
            bridge,
            config,
            launcher: RwLock::new(Arc::new(ChromeLauncher)),
            data_dir: RwLock::new(default_data_dir()),
            sessions: Mutex::new(BTreeMap::new()),
            starting: Mutex::new(BTreeSet::new()),
            next: AtomicU64::new(1),
        }
    }

    /// Replaces how browsers are started (tests use fakes).
    pub fn set_launcher(&self, launcher: Arc<dyn Launcher>) {
        *self
            .launcher
            .write()
            .unwrap_or_else(PoisonError::into_inner) = launcher;
    }

    /// Sets where profiles and screenshots live.
    pub fn set_data_dir(&self, dir: Option<PathBuf>) {
        *self
            .data_dir
            .write()
            .unwrap_or_else(PoisonError::into_inner) = dir;
    }

    pub fn data_dir(&self) -> Option<PathBuf> {
        self.data_dir
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Running sessions.
    pub fn count(&self) -> usize {
        lock(&self.sessions).len()
    }

    /// Running sessions, oldest first.
    pub fn list(&self) -> Vec<Arc<CdpSession>> {
        lock(&self.sessions).values().cloned().collect()
    }

    /// The session `selector` names (`s1`), or the only one.
    pub fn get(&self, selector: Option<&str>) -> Result<Arc<CdpSession>, ActionError> {
        let sessions = lock(&self.sessions);
        match selector.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => sessions
                .values()
                .find(|s| s.id == id)
                .cloned()
                .ok_or_else(|| {
                    let running: Vec<&str> = sessions.values().map(|s| s.id.as_str()).collect();
                    ActionError::not_found(format!(
                        "no browser session {id:?}; running: {}",
                        if running.is_empty() {
                            "none (start one with browser.session.start)".to_owned()
                        } else {
                            running.join(", ")
                        }
                    ))
                }),
            None => match sessions.len() {
                0 => Err(ActionError::not_found(
                    "no browser session is running: start one with browser.session.start",
                )
                .with_details(json!({ "kind": "no_session" }))),
                1 => Ok(sessions
                    .values()
                    .next()
                    .cloned()
                    .ok_or_else(|| ActionError::internal("the only session disappeared"))?),
                _ => {
                    let ids: Vec<&str> = sessions.values().map(|s| s.id.as_str()).collect();
                    Err(ActionError::invalid_input(format!(
                        "several browser sessions are running ({}); pass `session`",
                        ids.join(", ")
                    )))
                }
            },
        }
    }

    fn emit(&self) {
        if let Some(bridge) = self.bridge.upgrade() {
            bridge.emit_changed(true);
        }
    }

    /// Launches a browser on `profile` and attaches to its page.
    pub async fn start(
        self: &Arc<Self>,
        profile: &str,
        headless: bool,
    ) -> Result<Arc<CdpSession>, ActionError> {
        if !valid_profile(profile) {
            return Err(ActionError::invalid_input(format!(
                "{profile:?} is not a profile name: use 1-32 of a-z, 0-9, '-' and '_'"
            )));
        }
        let data_dir = self.data_dir().ok_or_else(|| {
            failed(format!(
                "no data directory for browser profiles; set {DATA_DIR_ENV}"
            ))
        })?;
        if let Some(s) = self.list().into_iter().find(|s| s.profile == profile) {
            return Err(ActionError::invalid_input(format!(
                "profile {profile:?} is already open in browser session {} (Chrome allows one \
                 browser per profile); use it, stop it, or pick another profile",
                s.id
            )));
        }
        if !lock(&self.starting).insert(profile.to_owned()) {
            return Err(ActionError::invalid_input(format!(
                "profile {profile:?} is being started already"
            )));
        }
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let result = self.launch(n, &data_dir, profile, headless).await;
        lock(&self.starting).remove(profile);
        let session = result?;
        lock(&self.sessions).insert(n, Arc::clone(&session));
        // Follow its events until it closes.
        let me = Arc::downgrade(self);
        let weak = Arc::downgrade(&session);
        let events = session.client.subscribe();
        let client = session.client.clone();
        drop(tokio::spawn(run_events(weak, me, events, client)));
        tracing::info!(session = %session.id, profile, headless, "browser session started");
        self.emit();
        Ok(session)
    }

    async fn launch(
        &self,
        n: u64,
        data_dir: &Path,
        profile: &str,
        headless: bool,
    ) -> Result<Arc<CdpSession>, ActionError> {
        let profile_dir = data_dir.join("profiles").join(profile);
        let spec = LaunchSpec {
            profile_dir: profile_dir.clone(),
            headless,
        };
        let launcher = Arc::clone(&*self.launcher.read().unwrap_or_else(PoisonError::into_inner));
        let process = launcher.launch(&spec).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => ActionError::unsupported(e.to_string()),
            _ => failed(format!("cannot start the browser: {e}")),
        })?;
        let client = CdpClient::connect(process.reader, process.writer);
        let mut child = process.child;
        let setup = async {
            let version = client
                .call_timeout(None, "Browser.getVersion", json!({}), STARTUP_TIMEOUT)
                .await?;
            client
                .call(
                    None,
                    "Target.setDiscoverTargets",
                    json!({ "discover": true }),
                )
                .await?;
            Ok::<_, CdpError>(version)
        };
        let version = match setup.await {
            Ok(v) => v,
            Err(e) => {
                client.close();
                if let Some(child) = child.as_mut() {
                    let _ = child.start_kill();
                }
                return Err(failed(format!(
                    "the browser did not start: {e} (is another Chrome using {}?)",
                    profile_dir.display()
                )));
            }
        };
        let session = Arc::new(CdpSession {
            id: format!("s{n}"),
            profile: profile.to_owned(),
            profile_dir,
            headless,
            started_ms: now_ms(),
            browser_version: version
                .get("product")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            client,
            child: Mutex::new(child),
            state: Mutex::new(State::default()),
            config: Arc::clone(&self.config),
            bridge: self.bridge.clone(),
            screenshots: Some(data_dir.join("screenshots")),
            next_shot: AtomicU64::new(1),
        });
        if let Err(e) = session.page().await {
            session.close().await;
            return Err(e);
        }
        Ok(session)
    }

    fn remove(&self, session: &Arc<CdpSession>) -> bool {
        let mut sessions = lock(&self.sessions);
        let key = sessions
            .iter()
            .find(|(_, s)| Arc::ptr_eq(s, session))
            .map(|(k, _)| *k);
        key.and_then(|k| sessions.remove(&k)).is_some()
    }

    /// Closes a session's browser.
    pub async fn stop(&self, selector: Option<&str>) -> Result<String, ActionError> {
        let session = self.get(selector)?;
        self.remove(&session);
        session.close().await;
        self.emit();
        Ok(session.id.clone())
    }

    /// Closes every session (daemon shutdown).
    pub async fn shutdown(&self) {
        let sessions: Vec<_> = std::mem::take(&mut *lock(&self.sessions))
            .into_values()
            .collect();
        for s in &sessions {
            s.close().await;
        }
        if !sessions.is_empty() {
            self.emit();
        }
    }

    /// Forgets borrowed headers for `domain` (page_auth revoked).
    pub fn forget_page_auth(&self, domain: &str) {
        for s in self.list() {
            lock(&s.state)
                .page_auth
                .retain(|origin, _| host_of(origin).is_none_or(|h| !covers(domain, &h)));
        }
    }

    /// Runs `fetch` inside a tab of the URL's origin in a session: one
    /// whose page or a background tab is on the origin, else the oldest,
    /// which opens a background tab. `None` when no session runs.
    pub async fn in_page_fetch(
        &self,
        request: &InPageRequest,
        cancel: &CancellationToken,
    ) -> Option<Result<InPageOutcome, ActionError>> {
        let origin = url::Url::parse(&request.url)
            .ok()?
            .origin()
            .ascii_serialization();
        let sessions = self.list();
        let session = sessions
            .iter()
            .find(|s| s.has_tab_on(&origin))
            .or_else(|| sessions.first())?
            .clone();
        let run = session.fetch(request, &origin);
        Some(tokio::select! {
            r = run => r,
            () = cancel.cancelled() => Err(ActionError::cancelled("cancelled")),
        })
    }

    /// For the policy: the selected session's page host and whether agents
    /// may use it. `None`: no such session, or no host (about:blank).
    pub fn page_access(&self, selector: Option<&str>) -> Option<(String, String, bool)> {
        let session = self.get(selector).ok()?;
        let host = session.page_host()?;
        let allowed = session.agents_may_use(&host);
        Some((session.id.clone(), host, allowed))
    }

    /// For the policy: whether agents may open `host` in the selected
    /// session without asking (already approved there, or
    /// `agents = "allow"`).
    pub fn host_allowed(&self, selector: Option<&str>, host: &str) -> bool {
        match self.get(selector) {
            Ok(session) => session.agents_may_use(host),
            Err(_) => self.config.get().settings_for_host(host).agents == AgentAccess::Allow,
        }
    }
}

/// An in-page request for a session.
#[derive(Clone)]
pub struct InPageRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<NameValue>,
    pub body_base64: Option<String>,
    pub timeout_ms: Option<u64>,
    pub redirect: Redirect,
}

impl fmt::Debug for InPageRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InPageRequest")
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

/// The answer of an in-page fetch over CDP.
#[derive(Debug)]
pub struct InPageOutcome {
    pub result: FetchResult,
    /// The session that ran it.
    pub session: String,
    /// Whether a borrowed page `Authorization` header was added.
    pub page_auth: bool,
    /// The borrowed header's value, so the response can be masked for it.
    pub borrowed_auth: Option<Secret>,
}

/// What `browser.navigate` reports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PageState {
    pub session: String,
    /// The page's URL now (after redirects).
    pub url: String,
    pub title: String,
}

/// When `browser.navigate` returns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WaitUntil {
    /// The load event (default).
    #[default]
    Load,
    /// DOMContentLoaded.
    Domcontentloaded,
    /// Return once the navigation started.
    None,
}

/// What a navigation did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Navigated {
    pub page: PageState,
    /// The document's HTTP status, when it was seen.
    pub status: Option<u16>,
    /// Whether the wait condition was met before the timeout.
    pub loaded: bool,
}

/// A screenshot written to disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shot {
    pub path: PathBuf,
    pub mime_type: &'static str,
    pub bytes: usize,
    pub data: Vec<u8>,
}

/// What `browser.wait_for` waits for.
#[derive(Clone, Debug, Default)]
pub struct WaitCondition {
    pub text: Option<String>,
    pub selector: Option<String>,
    pub url_contains: Option<String>,
}

/// The `fetch` that runs in an isolated world of the page; the same as the
/// extension's `pageFetch` (`extension/src/fetch.ts`).
const PAGE_FETCH_JS: &str = r#"async (args) => {
  const started = performance.now();
  const controller = new AbortController();
  const timer = args.timeout_ms != null ? setTimeout(() => controller.abort(), args.timeout_ms) : undefined;
  try {
    let body;
    if (args.body_base64 != null) {
      const binary = atob(args.body_base64);
      body = new Uint8Array(binary.length);
      for (let i = 0; i < binary.length; i++) body[i] = binary.charCodeAt(i);
    }
    const headers = new Headers();
    for (const h of args.headers) { try { headers.append(h.name, h.value); } catch (e) {} }
    const init = { method: args.method, headers, redirect: args.redirect, credentials: "include", signal: controller.signal };
    if (body !== undefined && args.method !== "GET" && args.method !== "HEAD") init.body = body;
    const response = await fetch(args.url, init);
    const bytes = new Uint8Array(await response.arrayBuffer());
    const truncated = bytes.length > args.max_body_bytes;
    const kept = truncated ? bytes.subarray(0, args.max_body_bytes) : bytes;
    let binary = "";
    for (let i = 0; i < kept.length; i += 0x8000) binary += String.fromCharCode(...kept.subarray(i, i + 0x8000));
    const out = [];
    response.headers.forEach((value, name) => out.push({ name, value }));
    return { ok: true, result: { status: response.status, status_text: response.statusText, url: response.url || args.url,
      redirected: response.redirected, headers: out, body_base64: btoa(binary), body_truncated: truncated,
      duration_ms: performance.now() - started } };
  } catch (e) {
    const name = e && e.name || "";
    if (name === "AbortError") return { ok: false, error: { code: "timeout", message: `no response within ${args.timeout_ms} ms` } };
    return { ok: false, error: { code: "fetch_failed", message: `${name || "Error"}: ${e && e.message || e}` } };
  } finally { if (timer !== undefined) clearTimeout(timer); }
}"#;

/// Describes an element for `browser.type`'s credential check.
const DESCRIBE_JS: &str = r#"function () {
  const attr = (n) => (this.getAttribute && this.getAttribute(n) || "").toLowerCase();
  return { tag: this.tagName || "", type: (this.type || attr("type") || "").toString().toLowerCase(),
    autocomplete: attr("autocomplete"), name: attr("name"), id: (this.id || "").toLowerCase(),
    editable: !!this.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(this.tagName) };
}"#;

/// Empties an input or editable element.
const CLEAR_JS: &str = r#"function () {
  if ("value" in this) { this.value = ""; this.dispatchEvent(new Event("input", { bubbles: true })); }
  else if (this.isContentEditable) { this.textContent = ""; }
}"#;

/// Why `browser.type` refuses an element, if it does: password fields and
/// credential autocomplete hints.
pub fn credential_field(described: &Value) -> Option<String> {
    let get = |k: &str| described.get(k).and_then(Value::as_str).unwrap_or("");
    if get("type") == "password" {
        return Some("a password field".into());
    }
    let autocomplete = get("autocomplete");
    for token in autocomplete.split_whitespace() {
        if matches!(token, "current-password" | "new-password" | "one-time-code")
            || token.starts_with("cc-")
        {
            return Some(format!("a field marked autocomplete=\"{token}\""));
        }
    }
    let named = |s: &str| {
        let s = s.to_ascii_lowercase();
        ["password", "passwd", "passcode", "otp-code", "totp"]
            .iter()
            .any(|w| s.contains(w))
    };
    if get("tag") == "INPUT" && (named(get("name")) || named(get("id"))) {
        return Some("a field named like a password".into());
    }
    None
}

impl CdpSession {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn profile(&self) -> &str {
        &self.profile
    }

    /// For `browser.session.list`.
    pub fn info(&self) -> SessionInfo {
        let state = lock(&self.state);
        let (url, title) = state
            .page
            .as_ref()
            .map(|t| (t.url.clone(), t.title.clone()))
            .unwrap_or_default();
        SessionInfo {
            session: self.id.clone(),
            profile: self.profile.clone(),
            profile_dir: self.profile_dir.display().to_string(),
            headless: self.headless,
            browser_version: self.browser_version.clone(),
            url,
            title,
            started_ms: self.started_ms,
            approved_hosts: state.approved_hosts.iter().cloned().collect(),
            background_tabs: state.background.keys().cloned().collect(),
        }
    }

    fn page_host(&self) -> Option<String> {
        lock(&self.state)
            .page
            .as_ref()
            .and_then(|t| host_of(&t.url))
    }

    fn has_tab_on(&self, origin: &str) -> bool {
        let state = lock(&self.state);
        state.background.contains_key(origin)
            || state.page.as_ref().is_some_and(|t| {
                url::Url::parse(&t.url).is_ok_and(|u| u.origin().ascii_serialization() == origin)
            })
    }

    /// Whether agents may use `host` here: approved in this session, or
    /// `agents = "allow"` in browser.toml.
    pub fn agents_may_use(&self, host: &str) -> bool {
        lock(&self.state).approved_hosts.contains(host)
            || self.config.get().settings_for_host(host).agents == AgentAccess::Allow
    }

    /// Records an approval for `host` (the policy let an agent open it).
    pub fn approve_host(&self, host: &str) {
        lock(&self.state).approved_hosts.insert(host.to_owned());
    }

    /// Fails unless `caller` may act on the page as it is now (re-checked
    /// by every page action, since the page may have navigated since the
    /// policy looked).
    pub fn check_access(&self, caller: &Caller) -> Result<(), ActionError> {
        if is_user(caller) {
            return Ok(());
        }
        let Some(host) = self.page_host() else {
            return Ok(());
        };
        if self.agents_may_use(&host) {
            return Ok(());
        }
        let url = lock(&self.state)
            .page
            .as_ref()
            .map(|t| t.url.clone())
            .unwrap_or_default();
        Err(ActionError::denied(format!(
            "the page is now on {host}, which you have not been approved for in browser session {}: \
             call browser.navigate with {url} to ask the user",
            self.id
        ))
        .with_details(json!({ "host": host, "url": url })))
    }

    /// The page tab, opening a new one if it was closed.
    async fn page(&self) -> Result<Tab, ActionError> {
        if let Some(tab) = lock(&self.state).page.clone() {
            return Ok(tab);
        }
        let targets = self
            .client
            .call(None, "Target.getTargets", json!({}))
            .await
            .map_err(cdp_error)?;
        let background: BTreeSet<String> = lock(&self.state)
            .background
            .values()
            .map(|t| t.target_id.clone())
            .collect();
        let existing = targets
            .get("targetInfos")
            .and_then(Value::as_array)
            .and_then(|list| {
                list.iter().find(|t| {
                    t.get("type").and_then(Value::as_str) == Some("page")
                        && t.get("targetId")
                            .and_then(Value::as_str)
                            .is_some_and(|id| !background.contains(id))
                })
            })
            .and_then(|t| t.get("targetId").and_then(Value::as_str).map(str::to_owned));
        let target_id = match existing {
            Some(id) => id,
            None => self.create_target("about:blank", false).await?,
        };
        let tab = self.attach(&target_id).await?;
        lock(&self.state).page = Some(tab.clone());
        Ok(tab)
    }

    async fn create_target(&self, url: &str, background: bool) -> Result<String, ActionError> {
        let created = self
            .client
            .call(
                None,
                "Target.createTarget",
                json!({ "url": url, "background": background }),
            )
            .await
            .map_err(cdp_error)?;
        created
            .get("targetId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| failed("the browser did not open a tab"))
    }

    async fn attach(&self, target_id: &str) -> Result<Tab, ActionError> {
        let attached = self
            .client
            .call(
                None,
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
            )
            .await
            .map_err(cdp_error)?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| failed("the browser did not attach to the tab"))?
            .to_owned();
        let s = Some(session_id.as_str());
        for method in ["Page.enable", "Network.enable"] {
            self.client
                .call(s, method, json!({}))
                .await
                .map_err(cdp_error)?;
        }
        let (url, title) = self.target_info(target_id).await.unwrap_or_default();
        Ok(Tab {
            target_id: target_id.to_owned(),
            session_id,
            url,
            title,
        })
    }

    async fn target_info(&self, target_id: &str) -> Result<(String, String), ActionError> {
        let info = self
            .client
            .call(
                None,
                "Target.getTargetInfo",
                json!({ "targetId": target_id }),
            )
            .await
            .map_err(cdp_error)?;
        let info = info.get("targetInfo").unwrap_or(&Value::Null);
        let get = |k| {
            info.get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        Ok((get("url"), get("title")))
    }

    /// The page's URL and title, refreshed.
    pub async fn page_state(&self) -> Result<PageState, ActionError> {
        let tab = self.page().await?;
        let (url, title) = self.target_info(&tab.target_id).await?;
        if let Some(page) = lock(&self.state).page.as_mut()
            && page.target_id == tab.target_id
        {
            page.url.clone_from(&url);
            page.title.clone_from(&title);
        }
        Ok(PageState {
            session: self.id.clone(),
            url,
            title,
        })
    }

    /// Opens `url` in the page and waits.
    pub async fn navigate(
        &self,
        url: &url::Url,
        wait: WaitUntil,
        timeout: Duration,
    ) -> Result<Navigated, ActionError> {
        let tab = self.page().await?;
        let mut events = self.client.subscribe();
        let nav = self
            .client
            .call(
                Some(&tab.session_id),
                "Page.navigate",
                json!({ "url": url.as_str() }),
            )
            .await
            .map_err(cdp_error)?;
        if let Some(error) = nav.get("errorText").and_then(Value::as_str)
            && !error.is_empty()
        {
            return Err(failed(format!("cannot open {url}: {error}"))
                .with_details(json!({ "kind": "navigation", "error": error })));
        }
        let loader = nav.get("loaderId").and_then(Value::as_str);
        let mut status = None;
        let mut loaded = wait == WaitUntil::None || loader.is_none();
        if !loaded {
            let want = match wait {
                WaitUntil::Domcontentloaded => "Page.domContentEventFired",
                _ => "Page.loadEventFired",
            };
            let deadline = Instant::now() + timeout;
            while let Some(e) = next_event(&mut events, deadline).await {
                if e.session_id.as_deref() != Some(tab.session_id.as_str()) {
                    continue;
                }
                if e.method == "Network.responseReceived"
                    && e.params.get("type").and_then(Value::as_str) == Some("Document")
                    && e.params.get("loaderId").and_then(Value::as_str) == loader
                {
                    status = e.params["response"]["status"]
                        .as_u64()
                        .and_then(|s| u16::try_from(s).ok());
                }
                if e.method == want {
                    loaded = true;
                    break;
                }
            }
        }
        Ok(Navigated {
            page: self.page_state().await?,
            status,
            loaded,
        })
    }

    /// The page's accessibility snapshot.
    pub async fn snapshot(&self, max_chars: usize) -> Result<(PageState, Snapshot), ActionError> {
        let tab = self.page().await?;
        let tree = self
            .client
            .call(
                Some(&tab.session_id),
                "Accessibility.getFullAXTree",
                json!({}),
            )
            .await
            .map_err(cdp_error)?;
        let nodes = tree
            .get("nodes")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let snap = snapshot::render(nodes, max_chars);
        Ok((self.page_state().await?, snap))
    }

    /// Resolves a snapshot ref to a JS object id.
    async fn resolve(&self, tab: &Tab, r: &str) -> Result<(i64, String), ActionError> {
        let backend = snapshot::parse_ref(r).ok_or_else(|| {
            ActionError::invalid_input(format!(
                "{r:?} is not a ref: use one from browser.snapshot, such as \"e42\""
            ))
        })?;
        let resolved = self
            .client
            .call(
                Some(&tab.session_id),
                "DOM.resolveNode",
                json!({ "backendNodeId": backend }),
            )
            .await
            .map_err(|e| match e {
                CdpError::Protocol { .. } => ActionError::not_found(format!(
                    "ref {r} is not on the page any more (it changed or navigated): take a new \
                     browser.snapshot"
                )),
                other => cdp_error(other),
            })?;
        let object = resolved["object"]["objectId"]
            .as_str()
            .ok_or_else(|| ActionError::not_found(format!("ref {r} has no element")))?
            .to_owned();
        Ok((backend, object))
    }

    async fn call_on(&self, tab: &Tab, object: &str, function: &str) -> Result<Value, ActionError> {
        let out = self
            .client
            .call(
                Some(&tab.session_id),
                "Runtime.callFunctionOn",
                json!({ "objectId": object, "functionDeclaration": function, "returnByValue": true }),
            )
            .await
            .map_err(cdp_error)?;
        if let Some(ex) = out.get("exceptionDetails") {
            return Err(failed(format!("the page threw: {}", exception_text(ex))));
        }
        Ok(out["result"].get("value").cloned().unwrap_or(Value::Null))
    }

    /// Clicks the element `r` refers to. Returns whether the page started
    /// a navigation.
    pub async fn click(&self, r: &str) -> Result<(PageState, bool), ActionError> {
        let tab = self.page().await?;
        let (backend, object) = self.resolve(&tab, r).await?;
        let s = Some(tab.session_id.as_str());
        let mut events = self.client.subscribe();
        let _ = self
            .client
            .call(
                s,
                "DOM.scrollIntoViewIfNeeded",
                json!({ "backendNodeId": backend }),
            )
            .await;
        let quads = self
            .client
            .call(
                s,
                "DOM.getContentQuads",
                json!({ "backendNodeId": backend }),
            )
            .await
            .ok();
        match quads.as_ref().and_then(|q| centre(&q["quads"])) {
            Some((x, y)) => {
                for (kind, buttons) in
                    [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 0)]
                {
                    let mut p = json!({ "type": kind, "x": x, "y": y, "buttons": buttons });
                    if kind != "mouseMoved" {
                        p["button"] = json!("left");
                        p["clickCount"] = json!(1);
                    }
                    self.client
                        .call(s, "Input.dispatchMouseEvent", p)
                        .await
                        .map_err(cdp_error)?;
                }
            }
            None => {
                self.call_on(&tab, &object, "function () { this.click(); }")
                    .await?;
            }
        }
        let navigated = self.follow_navigation(&tab, &mut events).await;
        Ok((self.page_state().await?, navigated))
    }

    /// After an input: if the page starts loading within 500 ms, waits up
    /// to 10 s for it to load.
    async fn follow_navigation(
        &self,
        tab: &Tab,
        events: &mut broadcast::Receiver<CdpEvent>,
    ) -> bool {
        let mut navigated = false;
        let mut deadline = Instant::now() + Duration::from_millis(500);
        while let Some(e) = next_event(events, deadline).await {
            if e.session_id.as_deref() != Some(tab.session_id.as_str()) {
                continue;
            }
            let main = e.params.get("frameId").and_then(Value::as_str)
                == Some(tab.target_id.as_str())
                || e.params["frame"].get("id").and_then(Value::as_str)
                    == Some(tab.target_id.as_str());
            match e.method.as_str() {
                "Page.frameStartedLoading" | "Page.frameNavigated" if main && !navigated => {
                    navigated = true;
                    deadline = Instant::now() + Duration::from_secs(10);
                }
                "Page.navigatedWithinDocument" if main => navigated = true,
                "Page.loadEventFired" if navigated => break,
                _ => {}
            }
        }
        navigated
    }

    /// Types `text` into the element `r` refers to. Refuses credential
    /// fields, for every caller.
    pub async fn type_text(
        &self,
        r: &str,
        text: &str,
        clear: bool,
        submit: bool,
    ) -> Result<(PageState, bool), ActionError> {
        if text.chars().count() > MAX_TYPE_CHARS {
            return Err(ActionError::invalid_input(format!(
                "text is longer than {MAX_TYPE_CHARS} characters"
            )));
        }
        let tab = self.page().await?;
        let (backend, object) = self.resolve(&tab, r).await?;
        let described = self.call_on(&tab, &object, DESCRIBE_JS).await?;
        if let Some(what) = credential_field(&described) {
            return Err(ActionError::denied(format!(
                "ref {r} is {what}: Dispatcher never types credentials. Type it yourself in the \
                 Dispatcher browser window (session {})",
                self.id
            ))
            .with_details(json!({ "kind": "credential_field" })));
        }
        if described.get("editable") == Some(&Value::Bool(false)) {
            return Err(ActionError::invalid_input(format!(
                "ref {r} is not a text field (it is a {}); click it instead",
                described["tag"]
                    .as_str()
                    .unwrap_or("element")
                    .to_ascii_lowercase()
            )));
        }
        let s = Some(tab.session_id.as_str());
        self.client
            .call(s, "DOM.focus", json!({ "backendNodeId": backend }))
            .await
            .map_err(cdp_error)?;
        if clear {
            self.call_on(&tab, &object, CLEAR_JS).await?;
        }
        if !text.is_empty() {
            self.client
                .call(s, "Input.insertText", json!({ "text": text }))
                .await
                .map_err(cdp_error)?;
        }
        let mut navigated = false;
        if submit {
            let mut events = self.client.subscribe();
            for kind in ["keyDown", "keyUp"] {
                let mut p = json!({
                    "type": kind, "key": "Enter", "code": "Enter",
                    "windowsVirtualKeyCode": 13, "nativeVirtualKeyCode": 13,
                });
                if kind == "keyDown" {
                    p["text"] = json!("\r");
                }
                self.client
                    .call(s, "Input.dispatchKeyEvent", p)
                    .await
                    .map_err(cdp_error)?;
            }
            navigated = self.follow_navigation(&tab, &mut events).await;
        }
        Ok((self.page_state().await?, navigated))
    }

    /// A screenshot of the page, written to the screenshots directory.
    pub async fn screenshot(&self, jpeg: bool, full_page: bool) -> Result<Shot, ActionError> {
        let tab = self.page().await?;
        let s = Some(tab.session_id.as_str());
        let mut params = json!({ "format": if jpeg { "jpeg" } else { "png" } });
        if jpeg {
            params["quality"] = json!(80);
        }
        if full_page {
            let metrics = self
                .client
                .call(s, "Page.getLayoutMetrics", json!({}))
                .await
                .map_err(cdp_error)?;
            let size = &metrics["cssContentSize"];
            let w = size["width"]
                .as_f64()
                .unwrap_or(1280.0)
                .clamp(1.0, 16_384.0);
            let h = size["height"]
                .as_f64()
                .unwrap_or(900.0)
                .clamp(1.0, 16_384.0);
            params["clip"] = json!({ "x": 0, "y": 0, "width": w, "height": h, "scale": 1 });
            params["captureBeyondViewport"] = json!(true);
        }
        let shot = self
            .client
            .call_timeout(s, "Page.captureScreenshot", params, Duration::from_secs(60))
            .await
            .map_err(cdp_error)?;
        let data = BASE64
            .decode(shot["data"].as_str().unwrap_or_default())
            .map_err(|_| failed("the browser sent an invalid screenshot"))?;
        let dir = self
            .screenshots
            .clone()
            .ok_or_else(|| failed("no screenshots directory"))?;
        create_private_dir(&dir)
            .map_err(|e| failed(format!("cannot create {}: {e}", dir.display())))?;
        let ext = if jpeg { "jpg" } else { "png" };
        let n = self.next_shot.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{}-{}-{n}.{ext}", self.id, now_ms()));
        write_private(&path, &data)
            .map_err(|e| failed(format!("cannot write {}: {e}", path.display())))?;
        prune(&dir, KEEP_SCREENSHOTS);
        Ok(Shot {
            path,
            mime_type: if jpeg { "image/jpeg" } else { "image/png" },
            bytes: data.len(),
            data,
        })
    }

    /// Creates an isolated world in the tab's main frame (page scripts
    /// can't see or patch it).
    async fn isolated_world(&self, tab: &Tab) -> Result<i64, ActionError> {
        let world = self
            .client
            .call(
                Some(&tab.session_id),
                "Page.createIsolatedWorld",
                json!({ "frameId": tab.target_id, "worldName": "dispatcher" }),
            )
            .await
            .map_err(cdp_error)?;
        world["executionContextId"]
            .as_i64()
            .ok_or_else(|| failed("the browser did not create an isolated world"))
    }

    /// Evaluates `expression` (in an isolated world when `isolated`).
    async fn evaluate(
        &self,
        tab: &Tab,
        expression: &str,
        isolated: bool,
        timeout: Duration,
    ) -> Result<Value, ActionError> {
        let mut params = json!({
            "expression": expression,
            "awaitPromise": true,
            "returnByValue": true,
        });
        if isolated {
            params["contextId"] = json!(self.isolated_world(tab).await?);
        } else {
            params["userGesture"] = json!(true);
        }
        let out = self
            .client
            .call_timeout(Some(&tab.session_id), "Runtime.evaluate", params, timeout)
            .await
            .map_err(cdp_error)?;
        if let Some(ex) = out.get("exceptionDetails") {
            return Err(failed(format!("the script threw: {}", exception_text(ex)))
                .with_details(json!({ "kind": "exception" })));
        }
        Ok(out.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Waits until the page matches `condition`.
    pub async fn wait_for(
        &self,
        condition: &WaitCondition,
        timeout: Duration,
    ) -> Result<(PageState, Duration), ActionError> {
        let tab = self.page().await?;
        let expression = format!(
            r#"(() => {{
  const t = {}, s = {}, u = {};
  if (u && !location.href.includes(u)) return false;
  if (s && !document.querySelector(s)) return false;
  if (t && !(document.body && document.body.innerText.includes(t))) return false;
  return true;
}})()"#,
            js(&condition.text),
            js(&condition.selector),
            js(&condition.url_contains)
        );
        let started = Instant::now();
        loop {
            match self
                .evaluate(&tab, &expression, true, Duration::from_secs(5))
                .await
            {
                Ok(v) if v.get("value") == Some(&Value::Bool(true)) => {
                    return Ok((self.page_state().await?, started.elapsed()));
                }
                Ok(_) => {}
                // A bad selector won't fix itself.
                Err(e) if e.message.contains("SyntaxError") => {
                    return Err(ActionError::invalid_input(format!(
                        "invalid selector: {}",
                        e.message
                    )));
                }
                // The world went away mid-navigation: try again.
                Err(e)
                    if e.details
                        .as_ref()
                        .is_some_and(|d| d["kind"] == "session_closed") =>
                {
                    return Err(e);
                }
                Err(_) => {}
            }
            if started.elapsed() >= timeout {
                return Err(failed(format!(
                    "the page did not match within {} ms",
                    timeout.as_millis()
                ))
                .with_details(json!({ "kind": "timeout" })));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Runs `expression` in the page's own world.
    pub async fn eval(&self, expression: &str) -> Result<(Value, String, bool), ActionError> {
        let tab = self.page().await?;
        let result = self
            .evaluate(&tab, expression, false, Duration::from_secs(30))
            .await?;
        let kind = result["type"].as_str().unwrap_or("undefined").to_owned();
        let value = result.get("value").cloned().unwrap_or(Value::Null);
        let text = value.to_string();
        if text.len() > MAX_EVAL_JSON {
            let cut: String = text.chars().take(MAX_EVAL_JSON).collect();
            return Ok((Value::String(cut), kind, true));
        }
        Ok((value, kind, false))
    }

    /// A tab on `origin`: the page if it is there, else a background tab
    /// (opened and loaded on first use).
    async fn tab_on(&self, origin: &str) -> Result<Tab, ActionError> {
        {
            let state = lock(&self.state);
            if let Some(tab) = state.background.get(origin) {
                return Ok(tab.clone());
            }
            if let Some(page) = &state.page
                && url::Url::parse(&page.url)
                    .is_ok_and(|u| u.origin().ascii_serialization() == origin)
            {
                return Ok(page.clone());
            }
        }
        let target_id = self.create_target("about:blank", true).await?;
        let tab = self.attach(&target_id).await?;
        let mut events = self.client.subscribe();
        let nav = self
            .client
            .call(
                Some(&tab.session_id),
                "Page.navigate",
                json!({ "url": format!("{origin}/") }),
            )
            .await
            .map_err(cdp_error)?;
        if let Some(error) = nav.get("errorText").and_then(Value::as_str)
            && !error.is_empty()
        {
            let _ = self
                .client
                .call(None, "Target.closeTarget", json!({ "targetId": target_id }))
                .await;
            return Err(failed(format!(
                "cannot open {origin} in a background tab: {error}"
            )));
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while let Some(e) = next_event(&mut events, deadline).await {
            if e.session_id.as_deref() == Some(tab.session_id.as_str())
                && e.method == "Page.domContentEventFired"
            {
                break;
            }
        }
        lock(&self.state)
            .background
            .insert(origin.to_owned(), tab.clone());
        Ok(tab)
    }

    /// A fresh borrowed `Authorization` for `origin`, if the page sent one.
    fn borrowed_auth(&self, origin: &str) -> Option<String> {
        let mut state = lock(&self.state);
        state
            .page_auth
            .retain(|_, b| b.at.elapsed() < PAGE_AUTH_TTL);
        state
            .page_auth
            .get(origin)
            .map(|b| b.value.expose().to_owned())
    }

    /// An in-page `fetch` on `origin`.
    async fn fetch(
        &self,
        request: &InPageRequest,
        origin: &str,
    ) -> Result<InPageOutcome, ActionError> {
        let tab = self.tab_on(origin).await?;
        let mut headers = request.headers.clone();
        let mut page_auth = false;
        let mut borrowed_auth = None;
        let host = host_of(&request.url).unwrap_or_default();
        if self.config.get().settings_for_host(&host).page_auth
            && !headers
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case("authorization"))
            && let Some(value) = self.borrowed_auth(origin)
        {
            borrowed_auth = Some(Secret::new(value.as_str()));
            headers.push(NameValue {
                name: "Authorization".into(),
                value,
            });
            page_auth = true;
        }
        let args = json!({
            "url": request.url,
            "method": request.method,
            "headers": headers,
            "body_base64": request.body_base64,
            "timeout_ms": request.timeout_ms,
            "redirect": request.redirect,
            "max_body_bytes": MAX_IN_PAGE_BODY,
        });
        // `args` may hold the borrowed header: it goes to the browser only.
        let expression = format!("({PAGE_FETCH_JS})({args})");
        drop(headers);
        let wait = request
            .timeout_ms
            .map(|ms| Duration::from_millis(ms) + Duration::from_secs(5))
            .unwrap_or(Duration::from_secs(60));
        let result = self.evaluate(&tab, &expression, true, wait).await;
        drop(expression);
        let value = result?
            .get("value")
            .cloned()
            .ok_or_else(|| failed("the in-page fetch returned nothing"))?;
        if value.get("ok") != Some(&Value::Bool(true)) {
            let code = value["error"]["code"]
                .as_str()
                .unwrap_or("failed")
                .to_owned();
            let message = value["error"]["message"]
                .as_str()
                .unwrap_or("failed")
                .to_owned();
            return Err(failed(message).with_details(json!({ "kind": code })));
        }
        let result: FetchResult = serde_json::from_value(value["result"].clone())
            .map_err(|e| failed(format!("the in-page fetch result is malformed: {e}")))?;
        Ok(InPageOutcome {
            result,
            session: self.id.clone(),
            page_auth,
            borrowed_auth,
        })
    }

    /// Closes the browser: `Browser.close`, then a kill after 3 s.
    async fn close(&self) {
        let _ = self
            .client
            .call_timeout(None, "Browser.close", json!({}), Duration::from_secs(2))
            .await;
        let child = lock(&self.child).take();
        if let Some(mut child) = child {
            match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
                Ok(_) => {}
                Err(_) => {
                    let _ = child.kill().await;
                }
            }
        }
        self.client.close();
    }

    /// One event from the session's task.
    fn on_event(&self, event: &CdpEvent) -> Option<network::Completed> {
        let p = &event.params;
        match event.method.as_str() {
            "Target.targetInfoChanged" => {
                let info = &p["targetInfo"];
                let id = info["targetId"].as_str()?;
                let mut guard = lock(&self.state);
                let state = &mut *guard;
                let tabs = state.page.iter_mut().chain(state.background.values_mut());
                for tab in tabs {
                    if tab.target_id == id {
                        tab.url = info["url"].as_str().unwrap_or_default().to_owned();
                        tab.title = info["title"].as_str().unwrap_or_default().to_owned();
                    }
                }
                None
            }
            "Target.targetDestroyed" | "Target.detachedFromTarget" => {
                let id = p["targetId"].as_str();
                let session = p["sessionId"].as_str();
                let gone = |t: &Tab| {
                    Some(t.target_id.as_str()) == id || Some(t.session_id.as_str()) == session
                };
                let mut state = lock(&self.state);
                if state.page.as_ref().is_some_and(gone) {
                    state.page = None;
                }
                state.background.retain(|_, t| !gone(t));
                None
            }
            "Page.javascriptDialogOpening" => {
                // Nobody can answer a dialog: dismiss it so the page doesn't hang.
                let client = self.client.clone();
                let session = event.session_id.clone();
                drop(tokio::spawn(async move {
                    let _ = client
                        .call(
                            session.as_deref(),
                            "Page.handleJavaScriptDialog",
                            json!({ "accept": false }),
                        )
                        .await;
                }));
                None
            }
            m if m.starts_with("Network.") => {
                if let Some((url, value)) = network::authorization_of(event) {
                    self.observe_auth(&url, value);
                }
                let capturing = self
                    .bridge
                    .upgrade()
                    .is_some_and(|b| b.with_captures(|c| c.active));
                let mut state = lock(&self.state);
                if !capturing && state.network.is_empty() {
                    return None;
                }
                state
                    .network
                    .on_event(event, capturing, &format!("cdp:{}", self.id))
            }
            _ => None,
        }
    }

    /// Keeps the page's `Authorization` for a `page_auth` host.
    fn observe_auth(&self, url: &str, value: String) {
        let Ok(parsed) = url::Url::parse(url) else {
            return;
        };
        let Some(host) = parsed.host_str() else {
            return;
        };
        if !self.config.get().settings_for_host(host).page_auth {
            return;
        }
        let origin = parsed.origin().ascii_serialization();
        lock(&self.state).page_auth.insert(
            origin,
            Borrowed {
                value: Secret::new(value),
                at: Instant::now(),
            },
        );
    }

    /// Fetches what a finished capture still needs, then hands it to the
    /// capture buffer (which masks it).
    async fn complete(&self, mut done: network::Completed) {
        let s = Some(done.session_id.as_str());
        if done.fetch_post_data
            && let Ok(r) = self
                .client
                .call(
                    s,
                    "Network.getRequestPostData",
                    json!({ "requestId": done.request_id }),
                )
                .await
        {
            done.raw.request_body = network::post_data(&r);
            done.raw.body_encoding = done.raw.request_body.as_ref().map(|_| "utf8".into());
        }
        if done.fetch_response_body {
            match self
                .client
                .call(
                    s,
                    "Network.getResponseBody",
                    json!({ "requestId": done.request_id }),
                )
                .await
            {
                Ok(r) => match network::response_body(&r) {
                    Ok(body) => done.raw.response_body = Some(body),
                    Err(why) => done.raw.response_body_omitted = Some(why),
                },
                Err(e) => {
                    done.raw.response_body_omitted =
                        Some(format!("the browser no longer had it ({e})"));
                }
            }
        }
        if let Some(bridge) = self.bridge.upgrade() {
            bridge.ingest_captures(vec![done.raw]);
        }
    }
}

/// Follows a session's events until its browser goes away.
async fn run_events(
    session: Weak<CdpSession>,
    sessions: Weak<CdpSessions>,
    mut events: broadcast::Receiver<CdpEvent>,
    client: CdpClient,
) {
    loop {
        let event = tokio::select! {
            biased;
            received = events.recv() => match received {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::debug!(missed = n, "browser session events lagged");
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            () = client.closed() => break,
        };
        let Some(s) = session.upgrade() else { return };
        if let Some(done) = s.on_event(&event) {
            drop(tokio::spawn(async move { s.complete(done).await }));
        }
    }
    drop(client);
    // The connection closed: the browser exited (or was stopped).
    let (Some(s), Some(sessions)) = (session.upgrade(), sessions.upgrade()) else {
        return;
    };
    if sessions.remove(&s) {
        tracing::info!(session = %s.id, "the browser of a session exited");
        if let Some(mut child) = lock(&s.child).take() {
            let _ = child.start_kill();
            drop(tokio::spawn(async move {
                let _ = child.wait().await;
            }));
        }
        sessions.emit();
    }
}

/// The next event before `deadline`; `None` on timeout or close.
async fn next_event(
    events: &mut broadcast::Receiver<CdpEvent>,
    deadline: Instant,
) -> Option<CdpEvent> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        match tokio::time::timeout(left, events.recv()).await {
            Ok(Ok(event)) => return Some(event),
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return None,
        }
    }
}

/// The centre of the first quad with an area.
fn centre(quads: &Value) -> Option<(f64, f64)> {
    for q in quads.as_array()? {
        let pts: Vec<f64> = q.as_array()?.iter().filter_map(Value::as_f64).collect();
        if pts.len() != 8 {
            continue;
        }
        let xs = [pts[0], pts[2], pts[4], pts[6]];
        let ys = [pts[1], pts[3], pts[5], pts[7]];
        let (w, h) = (
            xs.iter().copied().fold(f64::MIN, f64::max)
                - xs.iter().copied().fold(f64::MAX, f64::min),
            ys.iter().copied().fold(f64::MIN, f64::max)
                - ys.iter().copied().fold(f64::MAX, f64::min),
        );
        if w >= 1.0 && h >= 1.0 {
            return Some((xs.iter().sum::<f64>() / 4.0, ys.iter().sum::<f64>() / 4.0));
        }
    }
    None
}

fn exception_text(ex: &Value) -> String {
    ex["exception"]["description"]
        .as_str()
        .or_else(|| ex["text"].as_str())
        .unwrap_or("an exception")
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// A JS literal for an optional string.
fn js(s: &Option<String>) -> String {
    match s {
        Some(s) if !s.is_empty() => Value::String(s.clone()).to_string(),
        _ => "null".into(),
    }
}

fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(data)
}

/// Keeps the `keep` newest files of `dir`.
fn prune(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            meta.is_file().then(|| {
                (
                    meta.modified().ok().unwrap_or(std::time::UNIX_EPOCH),
                    e.path(),
                )
            })
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort();
    for (_, path) in &files[..files.len() - keep] {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_fields_are_recognized() {
        let d = |v: Value| credential_field(&v);
        assert!(d(json!({"tag": "INPUT", "type": "password"})).is_some());
        assert!(
            d(json!({"tag": "INPUT", "type": "text", "autocomplete": "username current-password"}))
                .is_some()
        );
        assert!(
            d(json!({"tag": "INPUT", "type": "text", "autocomplete": "one-time-code"})).is_some()
        );
        assert!(d(json!({"tag": "INPUT", "type": "tel", "autocomplete": "cc-number"})).is_some());
        assert!(d(json!({"tag": "INPUT", "type": "text", "name": "user_password"})).is_some());
        assert!(d(json!({"tag": "INPUT", "type": "email", "autocomplete": "email"})).is_none());
        assert!(d(json!({"tag": "TEXTAREA", "type": "textarea", "name": "comment"})).is_none());
    }

    #[test]
    fn urls_are_limited_to_the_web() {
        assert!(check_url("https://docs.rs/serde").is_ok());
        assert!(check_url("about:blank").is_ok());
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "chrome://settings",
            "data:text/html,x",
        ] {
            let e = check_url(bad).unwrap_err();
            assert_eq!(e.code, dispatcher_core::action::ErrorCode::Denied, "{bad}");
        }
        assert_eq!(
            check_url("not a url").unwrap_err().code,
            dispatcher_core::action::ErrorCode::InvalidInput
        );
    }

    #[test]
    fn profiles_and_quads() {
        assert!(valid_profile("default") && valid_profile("work_2"));
        assert!(!valid_profile("") && !valid_profile("../x") && !valid_profile("Caps"));
        let q = json!([[10.0, 10.0, 30.0, 10.0, 30.0, 20.0, 10.0, 20.0]]);
        assert_eq!(centre(&q), Some((20.0, 15.0)));
        assert_eq!(centre(&json!([[0, 0, 0, 0, 0, 0, 0, 0]])), None);
    }

    #[test]
    fn screenshots_are_pruned() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            write_private(&dir.path().join(format!("{i}.png")), b"x").unwrap();
        }
        prune(dir.path(), 3);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }
}
