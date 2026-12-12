//! The `browser.*` actions (ARCHITECTURE.md §8c, "Actions").

use std::sync::Arc;

use dispatcher_core::action::{Action, ActionContext, ActionError, CancellationToken, SideEffect};
use dispatcher_core::actions::{
    CreateRequest, CreateRequestInput, UpdateRequest, UpdateRequestInput,
};
use dispatcher_core::{Request, RequestId, Revision};
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::bridge::{BridgeError, BrowserBridge, CookieMeta, PeerInfo, SyncError};
use crate::capture::{Capture, MAX_CAPTURES_LIMIT};
use crate::config::{AgentAccess, ConfigError, DomainSettings, Setting, normalize_domain};

fn bridge(cx: &ActionContext) -> Result<Arc<BrowserBridge>, ActionError> {
    Ok(Arc::clone(&*cx.service::<Arc<BrowserBridge>>()?))
}

/// No input.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

/// One configured domain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DomainEntry {
    /// Covers this host and its subdomains.
    pub domain: String,
    /// Cookie sync into the keychain is allowed.
    pub cookies: bool,
    /// request.send with mode "in_page" is allowed.
    pub in_page: bool,
    /// request.send with mode "impersonated" is allowed.
    pub impersonate: bool,
    /// "allow": agents and MCP clients may use the browser here without approval.
    pub agents: AgentAccess,
    /// In-page sends over CDP may borrow the page's own Authorization header.
    pub page_auth: bool,
}

impl DomainEntry {
    fn new(domain: String, s: DomainSettings) -> Self {
        Self {
            domain,
            cookies: s.cookies,
            in_page: s.in_page,
            impersonate: s.impersonate,
            agents: s.agents,
            page_auth: s.page_auth,
        }
    }
}

fn domain_entries(bridge: &BrowserBridge) -> Vec<DomainEntry> {
    bridge
        .config()
        .get()
        .domains
        .into_iter()
        .map(|(d, s)| DomainEntry::new(d, s))
        .collect()
}

fn config_path(bridge: &BrowserBridge) -> Option<String> {
    bridge.config().path().map(|p| p.display().to_string())
}

fn config_error(e: ConfigError) -> ActionError {
    match e {
        ConfigError::Domain(e) => ActionError::invalid_input(e.to_string()),
        other => ActionError::failed(other.to_string()),
    }
}

fn not_connected() -> ActionError {
    ActionError::failed(BridgeError::NotConnected.to_string())
        .with_details(json!({ "kind": "not_connected" }))
}

fn sync_error(e: SyncError) -> ActionError {
    match e {
        SyncError::NotAllowed(m) => ActionError::invalid_input(m),
        SyncError::Bridge(BridgeError::NotConnected | BridgeError::Disconnected) => not_connected(),
        SyncError::Bridge(BridgeError::Cancelled) => ActionError::cancelled("cancelled"),
        SyncError::Bridge(other) => ActionError::failed(other.to_string()),
        SyncError::Store(m) => ActionError::failed(format!("secret store: {m}")),
    }
}

// --- browser.status -------------------------------------------------------

/// The capture state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CaptureStatus {
    pub active: bool,
    /// The capture filter; empty means every site.
    pub domains: Vec<String>,
    /// Captures held now.
    pub count: usize,
}

/// Output of `browser.status`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StatusOutput {
    /// Whether any extension is connected.
    pub connected: bool,
    /// Connected extensions (one per browser profile).
    pub peers: Vec<PeerInfo>,
    /// The bridge socket, when this process serves one (the daemon).
    pub bridge_socket: Option<String>,
    pub capture: CaptureStatus,
    pub domains: Vec<DomainEntry>,
    /// browser.toml.
    pub config_path: Option<String>,
    /// Running Dispatcher browser sessions (browser.session.list has details).
    #[serde(default)]
    pub sessions: usize,
    /// What to do next when nothing is connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// `browser.status`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Status;

impl Action for Status {
    const ID: &'static str = "browser.status";
    const TITLE: &'static str = "Browser: Status";
    const DESCRIPTION: &'static str = "Whether the Dispatcher browser extension is connected, the capture state and the per-domain browser settings. Never shows cookies.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = Empty;
    type Output = StatusOutput;

    fn run(
        &self,
        cx: ActionContext,
        _: Empty,
    ) -> BoxFuture<'static, Result<StatusOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            let peers = bridge.peers();
            let socket = bridge.socket_path();
            let hint = match (&socket, peers.is_empty()) {
                (None, _) => Some(
                    "the browser bridge runs in the daemon: start it with `dispatch daemon start`".to_owned(),
                ),
                (Some(_), true) => Some(
                    "no extension connected: load extension/ in Chrome (chrome://extensions, Load unpacked) \
                     and run `dispatch browser install`"
                        .to_owned(),
                ),
                (Some(_), false) => None,
            };
            let capture = bridge.with_captures(|c| CaptureStatus {
                active: c.active,
                domains: c.domains.clone(),
                count: c.len(),
            });
            Ok(StatusOutput {
                connected: !peers.is_empty(),
                peers,
                bridge_socket: socket.map(|p| p.display().to_string()),
                capture,
                domains: domain_entries(&bridge),
                config_path: config_path(&bridge),
                sessions: bridge.cdp().count(),
                hint,
            })
        }
        .boxed()
    }
}

// --- browser.domains ------------------------------------------------------

/// Output of `browser.domains`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DomainsOutput {
    pub config_path: Option<String>,
    pub domains: Vec<DomainEntry>,
}

/// `browser.domains`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Domains;

impl Action for Domains {
    const ID: &'static str = "browser.domains";
    const TITLE: &'static str = "Browser: Domain Settings";
    const DESCRIPTION: &'static str = "The per-domain browser settings from browser.toml: cookie sync, in-page requests, impersonated requests and whether agents need approval.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = Empty;
    type Output = DomainsOutput;

    fn run(
        &self,
        cx: ActionContext,
        _: Empty,
    ) -> BoxFuture<'static, Result<DomainsOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            Ok(DomainsOutput {
                config_path: config_path(&bridge),
                domains: domain_entries(&bridge),
            })
        }
        .boxed()
    }
}

// --- consent: browser.{cookies,in_page,impersonate,agents}.{allow,revoke} --

/// Input of the `browser.*.allow` / `browser.*.revoke` actions.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DomainInput {
    /// A host name such as "example.com" (covers its subdomains). A URL is
    /// accepted and reduced to its host.
    #[schemars(length(min = 1))]
    pub domain: String,
}

/// Output of the `browser.*.allow` / `browser.*.revoke` actions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DomainOutput {
    /// The normalized domain.
    pub domain: String,
    /// Its settings now.
    pub settings: DomainSettings,
    /// For browser.cookies.revoke: whether stored cookies were deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<bool>,
}

async fn set_setting(
    cx: &ActionContext,
    domain: &str,
    setting: Setting,
    on: bool,
) -> Result<DomainOutput, ActionError> {
    let bridge = bridge(cx)?;
    let config = Arc::clone(bridge.config());
    let domain = domain.to_owned();
    let (domain, settings) = config.set(&domain, setting, on).map_err(config_error)?;
    let mut deleted = None;
    if setting == Setting::Cookies && !on {
        bridge.delete_cookies(&domain).await.map_err(sync_error)?;
        deleted = Some(true);
    }
    if setting == Setting::PageAuth && !on {
        bridge.cdp().forget_page_auth(&domain);
    }
    bridge.push_config();
    Ok(DomainOutput {
        domain,
        settings,
        deleted,
    })
}

macro_rules! domain_action {
    ($name:ident, $id:literal, $title:literal, $desc:literal, $setting:expr, $on:expr) => {
        #[doc = concat!("`", $id, "`.")]
        #[derive(Debug, Clone, Copy, Default)]
        pub struct $name;

        impl Action for $name {
            const ID: &'static str = $id;
            const TITLE: &'static str = $title;
            const DESCRIPTION: &'static str = $desc;
            const SIDE_EFFECT: SideEffect = SideEffect::Write;
            type Input = DomainInput;
            type Output = DomainOutput;

            fn run(
                &self,
                cx: ActionContext,
                input: DomainInput,
            ) -> BoxFuture<'static, Result<DomainOutput, ActionError>> {
                async move { set_setting(&cx, &input.domain, $setting, $on).await }.boxed()
            }
        }
    };
}

domain_action!(
    AllowCookies,
    "browser.cookies.allow",
    "Browser: Allow Cookie Sync for a Domain",
    "Let the extension sync this domain's cookies (and its subdomains') into the OS keychain. Only the user can grant this; agents and MCP clients are denied.",
    Setting::Cookies,
    true
);
domain_action!(
    RevokeCookies,
    "browser.cookies.revoke",
    "Browser: Revoke Cookie Sync for a Domain",
    "Stop syncing this domain's cookies and delete the ones stored in the keychain.",
    Setting::Cookies,
    false
);
domain_action!(
    AllowInPage,
    "browser.in_page.allow",
    "Browser: Allow In-Page Requests for a Domain",
    "Allow request.send with mode \"in_page\" to this domain: the request runs as fetch inside an open tab of the site, with its cookies. Only the user can grant this; agents and MCP clients are denied.",
    Setting::InPage,
    true
);
domain_action!(
    RevokeInPage,
    "browser.in_page.revoke",
    "Browser: Revoke In-Page Requests for a Domain",
    "Stop allowing in-page requests to this domain.",
    Setting::InPage,
    false
);
domain_action!(
    AllowImpersonate,
    "browser.impersonate.allow",
    "Browser: Allow Impersonated Requests for a Domain",
    "Allow request.send with mode \"impersonated\" to this domain: Dispatcher sends it with a real browser's TLS and HTTP/2 fingerprint and headers. For your own apps and authorized testing. Only the user can grant this; agents and MCP clients are denied.",
    Setting::Impersonate,
    true
);
domain_action!(
    RevokeImpersonate,
    "browser.impersonate.revoke",
    "Browser: Revoke Impersonated Requests for a Domain",
    "Stop allowing impersonated requests to this domain.",
    Setting::Impersonate,
    false
);
domain_action!(
    AllowAgents,
    "browser.agents.allow",
    "Browser: Let Agents Use the Browser on a Domain",
    "Let agents and MCP clients capture, sync cookies, send in-page requests and send requests with browser cookies on this domain without asking each time. Only the user can grant this.",
    Setting::Agents,
    true
);
domain_action!(
    AllowPageAuth,
    "browser.page_auth.allow",
    "Browser: Let In-Page Requests Borrow the Page's Auth Header",
    "Let in-page requests sent through a Dispatcher browser session (CDP) borrow the Authorization header the page's own scripts computed for the same API origin (e.g. Google's SAPISIDHASH), held in memory for 5 minutes and never stored or shown. Only the user can grant this; agents and MCP clients are denied.",
    Setting::PageAuth,
    true
);
domain_action!(
    RevokePageAuth,
    "browser.page_auth.revoke",
    "Browser: Stop Borrowing the Page's Auth Header",
    "Stop letting in-page requests borrow the page's Authorization header on this domain, and forget any borrowed value.",
    Setting::PageAuth,
    false
);
domain_action!(
    RevokeAgents,
    "browser.agents.revoke",
    "Browser: Ask Before Agents Use the Browser on a Domain",
    "Make agents and MCP clients ask again before using the browser session on this domain (the default).",
    Setting::Agents,
    false
);

// --- cookies ----------------------------------------------------------------

/// A domain with cookie sync allowed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CookieDomain {
    pub domain: String,
    /// The last sync since the daemon started (count and time; never names
    /// or values). `null`: not synced since.
    pub synced: Option<CookieMeta>,
}

/// Output of `browser.cookies.list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CookieListOutput {
    pub domains: Vec<CookieDomain>,
}

/// `browser.cookies.list`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListCookies;

impl Action for ListCookies {
    const ID: &'static str = "browser.cookies.list";
    const TITLE: &'static str = "Browser: Cookie Sync Domains";
    const DESCRIPTION: &'static str = "Domains whose cookies are synced into the keychain, with the last sync's count and time. Never returns cookie names or values.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = Empty;
    type Output = CookieListOutput;

    fn run(
        &self,
        cx: ActionContext,
        _: Empty,
    ) -> BoxFuture<'static, Result<CookieListOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            let meta = bridge.cookie_meta();
            let domains = bridge
                .config()
                .get()
                .domains
                .into_iter()
                .filter(|(_, s)| s.cookies)
                .map(|(domain, _)| CookieDomain {
                    synced: meta.get(&domain).copied(),
                    domain,
                })
                .collect();
            Ok(CookieListOutput { domains })
        }
        .boxed()
    }
}

/// Input of `browser.cookies.sync`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SyncInput {
    /// One allowed domain; omit to sync every allowed domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

/// One synced domain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SyncedDomain {
    pub domain: String,
    /// Cookies stored.
    pub count: usize,
}

/// Output of `browser.cookies.sync`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SyncOutput {
    pub domains: Vec<SyncedDomain>,
}

/// `browser.cookies.sync`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SyncCookies;

impl Action for SyncCookies {
    const ID: &'static str = "browser.cookies.sync";
    const TITLE: &'static str = "Browser: Sync Cookies Now";
    const DESCRIPTION: &'static str = "Read the current cookies of an allowed domain (or every allowed domain) from the browser and store them in the OS keychain. Returns counts only, never cookies.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    type Input = SyncInput;
    type Output = SyncOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: SyncInput,
    ) -> BoxFuture<'static, Result<SyncOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            let domains: Vec<String> = match input.domain {
                Some(d) => vec![normalize_domain(&d).map_err(|e| ActionError::invalid_input(e.to_string()))?],
                None => bridge
                    .config()
                    .get()
                    .domains
                    .into_iter()
                    .filter(|(_, s)| s.cookies)
                    .map(|(d, _)| d)
                    .collect(),
            };
            if domains.is_empty() {
                return Err(ActionError::invalid_input(
                    "no domain allows cookie sync: allow one with `dispatch browser cookies allow <domain>`",
                ));
            }
            if !bridge.is_connected() {
                return Err(not_connected());
            }
            let cancel: CancellationToken = cx.cancellation().clone();
            let mut synced = Vec::new();
            for domain in domains {
                let count = bridge.sync_cookies(&domain, &cancel).await.map_err(sync_error)?;
                synced.push(SyncedDomain { domain, count });
            }
            Ok(SyncOutput { domains: synced })
        }
        .boxed()
    }
}

// --- capture ------------------------------------------------------------------

/// Input of `browser.capture.start`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StartCaptureInput {
    /// Capture only these domains (and their subdomains); omit for every site.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<String>,
    /// How many captures to keep (default 500, at most 5000); older ones are dropped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 5000))]
    pub max: Option<usize>,
}

/// Output of `browser.capture.start` and `browser.capture.stop`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CaptureStateOutput {
    pub active: bool,
    pub domains: Vec<String>,
    /// Captures held now.
    pub count: usize,
    /// Extensions told.
    pub peers: usize,
}

fn capture_state(bridge: &BrowserBridge) -> CaptureStateOutput {
    let peers = bridge.peers().len();
    bridge.with_captures(|c| CaptureStateOutput {
        active: c.active,
        domains: c.domains.clone(),
        count: c.len(),
        peers,
    })
}

/// `browser.capture.start`.
#[derive(Debug, Clone, Copy, Default)]
pub struct StartCapture;

impl Action for StartCapture {
    const ID: &'static str = "browser.capture.start";
    const TITLE: &'static str = "Browser: Start Capture";
    const DESCRIPTION: &'static str = "Record the XHR/fetch requests the browser makes (for the given domains, or every site) so they can be listed with browser.captures and saved as workspace requests with browser.capture.save. Captures come from the Dispatcher extension and from Dispatcher browser sessions (browser.session.start; these also record response bodies). Cookie, Authorization and other credential values are masked as ••••.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    type Input = StartCaptureInput;
    type Output = CaptureStateOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: StartCaptureInput,
    ) -> BoxFuture<'static, Result<CaptureStateOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            let domains = input
                .domains
                .iter()
                .map(|d| normalize_domain(d).map_err(|e| ActionError::invalid_input(e.to_string())))
                .collect::<Result<Vec<_>, _>>()?;
            // The extension, or a Dispatcher browser session, feeds captures.
            if !bridge.is_connected() && bridge.cdp().count() == 0 {
                return Err(not_connected());
            }
            bridge.start_capture(domains, input.max.map(|m| m.min(MAX_CAPTURES_LIMIT)));
            Ok(capture_state(&bridge))
        }
        .boxed()
    }
}

/// `browser.capture.stop`.
#[derive(Debug, Clone, Copy, Default)]
pub struct StopCapture;

impl Action for StopCapture {
    const ID: &'static str = "browser.capture.stop";
    const TITLE: &'static str = "Browser: Stop Capture";
    const DESCRIPTION: &'static str = "Stop recording browser requests. Captures already recorded are kept until browser.capture.clear or the daemon exits.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = Empty;
    type Output = CaptureStateOutput;

    fn run(
        &self,
        cx: ActionContext,
        _: Empty,
    ) -> BoxFuture<'static, Result<CaptureStateOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            bridge.stop_capture();
            Ok(capture_state(&bridge))
        }
        .boxed()
    }
}

/// Input of `browser.captures`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CapturesInput {
    /// At most this many (the newest), default 50, at most 500.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 500))]
    pub limit: Option<usize>,
    /// Only captures after this capture id (for polling).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Only this domain and its subdomains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

/// Output of `browser.captures`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CapturesOutput {
    /// Oldest first.
    pub captures: Vec<Capture>,
    /// Captures held in total.
    pub total: usize,
    pub active: bool,
}

/// `browser.captures`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Captures;

impl Action for Captures {
    const ID: &'static str = "browser.captures";
    const TITLE: &'static str = "Browser: Captured Requests";
    const DESCRIPTION: &'static str = "Requests captured from the browser (oldest first): method, URL, headers, body, status. Credential values are masked as ••••. Save one as a workspace request with browser.capture.save.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = CapturesInput;
    type Output = CapturesOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: CapturesInput,
    ) -> BoxFuture<'static, Result<CapturesOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            let domain = input
                .domain
                .as_deref()
                .map(normalize_domain)
                .transpose()
                .map_err(|e| ActionError::invalid_input(e.to_string()))?;
            let limit = input.limit.unwrap_or(50).clamp(1, 500);
            Ok(bridge.with_captures(|c| CapturesOutput {
                captures: c.list(limit, input.after.as_deref(), domain.as_deref()),
                total: c.len(),
                active: c.active,
            }))
        }
        .boxed()
    }
}

/// Input of `browser.capture.save`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SaveCaptureInput {
    /// The capture id from browser.captures, e.g. "c12".
    #[schemars(length(min = 1))]
    pub capture_id: String,
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Folder under requests/. Omit for the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Display name; defaults to "<METHOD> <path>".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Output of `browser.capture.save`: request.create's, plus what the saved
/// request lacks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SaveCaptureOutput {
    /// The new request's id.
    pub id: RequestId,
    pub request: Request,
    pub revision: Revision,
    /// The `Content-Encoding` the captured body was decoded from, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_decoded_from: Option<String>,
    /// What the saved request lacks and why (e.g. a body that was not
    /// captured).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// `browser.capture.save`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SaveCapture;

impl Action for SaveCapture {
    const ID: &'static str = "browser.capture.save";
    const TITLE: &'static str = "Browser: Save Capture as Request";
    const DESCRIPTION: &'static str = "Create a workspace request from a captured browser request: method, URL, useful headers and the body (decoded when the page compressed it). Masked credentials and browser-controlled headers (Cookie, Authorization, Host, Sec-*, Content-Encoding, …) are left out; add them as {{variables}}. Output: request.create's, plus `warnings` saying what the saved request lacks (e.g. a body that was not captured).";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = SaveCaptureInput;
    type Output = SaveCaptureOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: SaveCaptureInput,
    ) -> BoxFuture<'static, Result<SaveCaptureOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            let capture = bridge
                .with_captures(|c| c.get(&input.capture_id).cloned())
                .ok_or_else(|| {
                    ActionError::not_found(format!(
                        "no capture {}; list them with browser.captures",
                        input.capture_id
                    ))
                })?;
            // The save was approved as one action; run core's handlers
            // in-process with the same context (events included).
            let created = CreateRequest
                .run(
                    cx.clone(),
                    CreateRequestInput {
                        workspace: input.workspace.clone(),
                        folder: input.folder,
                        name: input.name.unwrap_or_else(|| capture.default_name()),
                        method: None,
                        url: None,
                    },
                )
                .await?;
            let updated = UpdateRequest
                .run(
                    cx.clone(),
                    UpdateRequestInput {
                        workspace: input.workspace,
                        id: created.id.clone(),
                        patch: capture.to_patch(),
                        expected_revision: Some(created.revision),
                    },
                )
                .await?;
            Ok(SaveCaptureOutput {
                id: created.id,
                request: updated.request,
                revision: updated.revision,
                body_decoded_from: capture.body_decoded_from.clone(),
                warnings: capture.save_warnings(),
            })
        }
        .boxed()
    }
}

/// Output of `browser.capture.clear`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClearOutput {
    pub cleared: usize,
}

/// `browser.capture.clear`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClearCaptures;

impl Action for ClearCaptures {
    const ID: &'static str = "browser.capture.clear";
    const TITLE: &'static str = "Browser: Clear Captures";
    const DESCRIPTION: &'static str = "Forget every captured browser request.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = Empty;
    type Output = ClearOutput;

    fn run(
        &self,
        cx: ActionContext,
        _: Empty,
    ) -> BoxFuture<'static, Result<ClearOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            Ok(ClearOutput {
                cleared: bridge.clear_captures(),
            })
        }
        .boxed()
    }
}
