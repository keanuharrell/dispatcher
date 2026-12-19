//! `request.send`: interpolate a saved request (or an inline one), send it
//! through the transport for its mode, and store the response.
//!
//! Secrets come from the `Arc<dyn SecretStore>` service (see
//! [`super::register`]). Secret values never reach the output, errors or
//! events: URLs and transport messages pass through
//! [`PreparedRequest::redact`], and the stored response is masked (URLs,
//! headers and text body, [`SecretMasker`]), so `response.get` can't leak
//! them either, even when the server echoes a secret back.

use crate::action::ActionContextExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::patch::RequestPatch;
use super::request::refresh;
use super::resolve;
use super::response::{BodyEncoding, text_body};
use crate::action::{
    Action, ActionContext, ActionError, ApprovalBroker, Caller, GrantScope, ProgressUpdate,
    SideEffect,
};
use crate::events::Event;
use crate::expect::{Capture, CheckResult, Expect, ExpectReport, ResponseFacts, evaluate};
use crate::id::RequestId;
use crate::interpolate::{PrepareError, Scope, ScopeError, prepare};
use crate::mask::{MaskedResponse, SecretMasker, redact_message};
use crate::model::{Body, CookieSource, KeyValue, Method, Request, RequestSettings, SendMode};
use crate::policy::{
    PolicyService, RequestTarget, RuleDecision, Subject, TargetCheck, resolve_request,
};
use crate::secrets::Secret;
use crate::session::{BrowserSession, DomainUse, SessionCookie, SessionError, cookie_header};
use crate::state::{CaptureStore, ResponseId, ResponseStore, RunVar, WorkspaceHandle};
use crate::transport::{
    Header, PreparedRequest, RedirectGuard, Timing, TransportError, TransportErrorKind,
    TransportProfile, TransportResponse, Transports,
};
use crate::workspace::{ENVIRONMENTS_DIR, LOCAL_FILE, MANIFEST_FILE, Workspace};

/// Input of `request.send`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendRequestInput {
    /// Workspace id or root path. With `id`: optional when exactly one
    /// workspace is open. With `request`: omit it to send outside any
    /// workspace (only `vars` are interpolated); give it to use that
    /// workspace's variables, environments and secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Saved request id, e.g. "users/create-user". Give `id` or `request`,
    /// not both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<RequestId>,
    /// An inline request, sent without being saved: same shape as a request
    /// file (method, url, query, headers, body, settings, mode, ...), with
    /// `name` optional and method defaulting to GET. Give `id` or
    /// `request`, not both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<InlineRequest>,
    /// Environment key (file stem under environments/, e.g. "dev"). Defaults
    /// to the workspace's default_environment. Needs a workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// Variables for this send only. They take precedence over local,
    /// secret, environment and workspace variables.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub vars: IndexMap<String, String>,
    /// Changes applied to the request for this send only; the file is not
    /// modified. Same shape as request.update's `patch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overrides: Option<RequestPatch>,
    /// Return the response's headers and up to this many bytes of its body
    /// inline (default 32768; 0 for the summary only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_body_bytes: Option<u64>,
    /// A run name of your choice: values the request's [capture] takes are
    /// kept under it, and later sends with the same `run` can use them as
    /// {{variables}} (a captured token is used without being returned).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 200))]
    pub run: Option<String>,
}

/// Default `max_body_bytes` of `request.send`: 32 KiB.
pub const DEFAULT_INLINE_BODY_BYTES: u64 = 32 * 1024;

/// Response headers left out of `request.send`'s inline `headers` (noise
/// for testing an API; response.get has them all).
const NOISY_HEADERS: &[&str] = &[
    "accept-ranges",
    "alt-svc",
    "cache-control",
    "connection",
    "content-security-policy",
    "content-security-policy-report-only",
    "date",
    "expect-ct",
    "keep-alive",
    "nel",
    "permissions-policy",
    "pragma",
    "referrer-policy",
    "report-to",
    "server",
    "server-timing",
    "strict-transport-security",
    "transfer-encoding",
    "vary",
    "via",
    "x-content-type-options",
    "x-dns-prefetch-control",
    "x-frame-options",
    "x-powered-by",
    "x-xss-protection",
];

/// Whether a response header is worth returning inline.
fn is_useful_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    !NOISY_HEADERS.contains(&name.as_str())
        && !name.starts_with("access-control-")
        && !name.starts_with("cross-origin-")
}

/// An unsaved request for `request.send`: a [`Request`] whose `name` and
/// `method` may be omitted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InlineRequest {
    /// Display name; only used in approval prompts and logs. Optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// HTTP method, such as "GET" or "POST". Defaults to GET.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<Method>,
    /// Absolute URL, e.g. "http://localhost:3000/users". May contain
    /// {{variables}}.
    pub url: String,
    /// "direct" (default), "impersonated" or "in_page".
    #[serde(default, skip_serializing_if = "SendMode::is_direct")]
    pub mode: SendMode,
    /// The browser to impersonate with mode "impersonated".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// "none" (default) or "browser" (the cookies synced from the user's
    /// browser, for domains with cookie consent).
    #[serde(default, skip_serializing_if = "CookieSource::is_none")]
    pub cookies: CookieSource,
    /// Query parameters, in order: [{"name": "page", "value": "1"}].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub query: Vec<KeyValue>,
    /// Headers, in order: [{"name": "Accept", "value": "application/json"}].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<KeyValue>,
    /// Body, tagged by type: {"type": "json", "content": "{...}"},
    /// {"type": "text", "content": "...", "content_type": "..."} or
    /// {"type": "form", "fields": [...]}. Defaults to none.
    #[serde(default, skip_serializing_if = "Body::is_none")]
    pub body: Body,
    /// Transport settings (timeout_ms, follow_redirects, ...).
    #[serde(default, skip_serializing_if = "RequestSettings::is_default")]
    pub settings: RequestSettings,
    /// Checks on the response, reported in `assertions`: {"status": 201,
    /// "json": {"$.id": {"exists": true}}}, as a request file's [expect].
    #[serde(default, skip_serializing_if = "Expect::is_empty")]
    pub expect: Expect,
    /// Values to take from the response for later sends with the same
    /// `run`: {"token": "$.token"}, as a request file's [capture].
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub capture: IndexMap<String, Capture>,
}

impl From<InlineRequest> for Request {
    fn from(inline: InlineRequest) -> Self {
        Self {
            name: inline.name.unwrap_or_default(),
            method: inline.method.unwrap_or_default(),
            url: inline.url,
            mode: inline.mode,
            profile: inline.profile,
            cookies: inline.cookies,
            query: inline.query,
            headers: inline.headers,
            body: inline.body,
            settings: inline.settings,
            expect: inline.expect,
            capture: inline.capture,
        }
    }
}

/// Output of `request.send`: a summary of the response, plus its headers
/// and the start of its body unless `max_body_bytes` is 0. The full
/// response is kept for response.get.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SendRequestOutput {
    /// Pass to response.get for headers and body.
    pub response_id: ResponseId,
    /// HTTP status. Error statuses (4xx, 5xx) are successful sends.
    pub status: u16,
    /// e.g. "HTTP/1.1", "HTTP/2".
    pub http_version: String,
    /// Final URL after redirects, with secret values masked as "••••".
    pub url: String,
    pub timing: Timing,
    /// Size of the decoded response body in bytes.
    pub body_size: u64,
    /// Number of redirects followed.
    pub redirects: usize,
    /// Wall time of the send, in milliseconds.
    pub duration_ms: u64,
    /// Response headers, minus noise such as `date`, `server` and security
    /// policies (response.get has them all). Absent with `max_body_bytes`
    /// 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<Vec<Header>>,
    /// The body as text, at most `max_body_bytes` of it. Absent with
    /// `max_body_bytes` 0, for an empty body, and for a binary (not UTF-8)
    /// body: read that with response.get, body "base64".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// The body was cut at `max_body_bytes`: page through the rest with
    /// response.get (`response_id`, `offset`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub body_truncated: bool,
    /// Secret values of the send that the server echoed back were replaced
    /// with "••••" in the URL, headers or body.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secrets_masked: bool,
    /// The results of the request's [expect] checks and [capture]s
    /// (absent when it has none). `failed` > 0 means the response isn't
    /// what the request expects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assertions: Option<ExpectReport>,
    /// Values the request's [capture] took. Secret ones (credentials) have
    /// no `value`: later sends with the same `run` use them as
    /// {{variables}}.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub captures: Vec<CaptureOutput>,
}

/// One captured value in `request.send`'s output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CaptureOutput {
    /// The variable name.
    pub name: String,
    /// A credential: kept for the run, never returned.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secret: bool,
    /// The value (masked, cut at 200 characters); absent for secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// `request.send`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SendRequest;

impl Action for SendRequest {
    const ID: &'static str = "request.send";
    const TITLE: &'static str = "Send Request";
    const DESCRIPTION: &'static str = "Send a saved (`id`) or inline (`request`) HTTP request and return the response: status, headers and body. \
Give either `id` (a saved request) or `request` (an inline one, same shape as a request file, not saved; \
without `workspace` it is sent outside any workspace and only `vars` are interpolated). \
{{variables}} are resolved from, highest first: `vars`, .dispatcher/local.toml, the environment's secrets, \
the environment's vars, the workspace's vars. `env` picks the environment (default: the workspace's default_environment). \
`overrides` changes the request for this send only, without saving it (same shape as request.update's patch). \
Returns status, final URL, timing, body size, the useful response headers and the body as text (up to `max_body_bytes`, \
default 32 KiB; `body_truncated` when cut, then page with response.get and `offset`), and a `response_id`. \
HTTP error statuses are not errors. \
`mode = \"impersonated\"` (with `profile`, see transport.list) needs the user to enable impersonation for the URL's domain; \
`cookies = \"browser\"` adds the cookies synced from the user's browser, only for domains with cookie consent. \
Errors: invalid_input with details.missing listing undefined variables, or details.available for an unknown environment; \
unsupported for a send mode with no transport; transport with details.kind (dns, connect, tls, timeout, invalid_request, …; \
a domain not enabled for impersonation or browser cookies is invalid_request with details.host); cancelled. \
Secret values and cookies are masked as •••• in everything returned.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    const LONG_RUNNING: bool = true;
    type Input = SendRequestInput;
    type Output = SendRequestOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: SendRequestInput,
    ) -> BoxFuture<'static, Result<SendRequestOutput, ActionError>> {
        async move {
            let secrets = cx.secret_store()?;
            let transports = cx.service::<Transports>()?;
            let responses = cx.service::<ResponseStore>()?;
            let run = input.run.clone();
            let run_vars = match (&run, cx.service::<CaptureStore>()) {
                (Some(run), Ok(store)) => store.vars(run),
                _ => IndexMap::new(),
            };
            let scoped_run_vars = run_vars.clone();

            // Read under the lock; the guard is dropped at the end of each
            // branch, before any `.await`. Secrets are looked up lazily by
            // `prepare`, outside the lock (a keychain may prompt).
            let url_overridden = input
                .overrides
                .as_ref()
                .is_some_and(|o| o.url.is_some());
            // What is actually about to be sent, from the files as reloaded
            // here, for the approval policy's re-check.
            let sending: (RequestTarget, Option<PathBuf>);
            let (request, scope, workspace_id, request_id) = match (input.id, input.request) {
                (Some(id), None) => {
                    let handle = resolve(&cx, input.workspace.as_deref())?;
                    let mut ws = handle.write();
                    let (mut request, _) = refresh(&cx, &handle, &mut ws, &id)?;
                    if let Some(overrides) = &input.overrides {
                        overrides.apply(&mut request);
                    }
                    reload_scope_files(&cx, &handle, &mut ws, input.env.as_deref())?;
                    sending = (
                        resolve_request(
                            Some(&ws),
                            &request,
                            url_overridden,
                            input.env.as_deref(),
                            &input.vars,
                            &run_vars,
                        ),
                        Some(handle.root().to_owned()),
                    );
                    let scope =
                        Scope::for_workspace(&ws, input.env.as_deref(), input.vars, &*secrets)
                            .map_err(scope_error)?
                            .with_root(handle.root())
                            .with_run_vars(scoped_run_vars);
                    (request, scope, handle.id().to_owned(), Some(id))
                }
                (None, Some(inline)) => {
                    let mut request = Request::from(inline);
                    if let Some(overrides) = &input.overrides {
                        overrides.apply(&mut request);
                    }
                    match input.workspace.as_deref() {
                        Some(selector) => {
                            let handle = resolve(&cx, Some(selector))?;
                            let mut ws = handle.write();
                            reload_scope_files(&cx, &handle, &mut ws, input.env.as_deref())?;
                            sending = (
                                resolve_request(
                                    Some(&ws),
                                    &request,
                                    true,
                                    input.env.as_deref(),
                                    &input.vars,
                                    &run_vars,
                                ),
                                Some(handle.root().to_owned()),
                            );
                            let scope = Scope::for_workspace(
                                &ws,
                                input.env.as_deref(),
                                input.vars,
                                &*secrets,
                            )
                            .map_err(scope_error)?
                            .with_root(handle.root())
                            .with_run_vars(scoped_run_vars);
                            (request, scope, handle.id().to_owned(), None)
                        }
                        None => {
                            if let Some(env) = &input.env {
                                return Err(ActionError::invalid_input(format!(
                                    "env {env:?} needs a workspace: pass `workspace` with the inline request"
                                ))
                                .with_details(json!([{ "path": "/env", "message": "needs `workspace`" }])));
                            }
                            sending = (
                                resolve_request(None, &request, true, None, &input.vars, &run_vars),
                                None,
                            );
                            let scope =
                                Scope::from_vars(input.vars).with_run_vars(scoped_run_vars);
                            (request, scope, String::new(), None)
                        }
                    }
                }
                (Some(_), Some(_)) => {
                    return Err(ActionError::invalid_input(
                        "give either `id` (a saved request) or `request` (an inline one), not both",
                    )
                    .with_details(json!([{ "path": "/request", "message": "conflicts with `id`" }])));
                }
                (None, None) => {
                    return Err(ActionError::invalid_input(
                        "missing request: give `id` (a saved request, see workspace.open) or `request` (an inline one: { method, url, headers?, body? })",
                    )
                    .with_details(json!([{ "path": "/id", "message": "required unless `request` is given" }])));
                }
            };
            let uses_session =
                request.cookies == CookieSource::Browser || request.mode == SendMode::InPage;
            let guard = recheck_policy(&cx, &sending.0, sending.1.as_deref(), uses_session)?;
            let mut prepared = prepare(&request, &scope).map_err(prepare_error)?;
            drop(scope);
            prepared.redirect_guard = guard;

            let transport = transports
                .get(prepared.mode)
                .map_err(|e| transport_error(&prepared, e))?;

            // Per-domain enablement and synced cookies (ARCHITECTURE.md §9).
            if prepared.mode == SendMode::Impersonated {
                let host = host_of(&prepared);
                browser_session(&cx, "impersonated sends")?
                    .check(&host, DomainUse::Impersonate)
                    .map_err(|e| session_error(&prepared, e))?;
            }
            let mut cookie_values = Vec::new();
            if request.cookies == CookieSource::Browser && prepared.mode != SendMode::InPage {
                cx.progress(ProgressUpdate::message("reading browser cookies"));
                let cookies = browser_session(&cx, "browser cookies")?
                    .cookies(&prepared.url, cx.caller())
                    .await
                    .map_err(|e| session_error(&prepared, e))?;
                cookie_values = add_cookies(&mut prepared, &cookies);
            }

            cx.progress(ProgressUpdate::message("sending"));
            let started = Instant::now();
            let result = transport
                .send_as(
                    prepared.clone(),
                    cx.caller().clone(),
                    cx.cancellation().clone(),
                )
                .await;
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let response = result.map_err(|e| transport_error(&prepared, e))?;
            cx.progress(ProgressUpdate::message("receiving"));

            // Secrets the server echoes back are masked before the response
            // is stored, so every reader of the store gets the masked form.
            let response = redact_response(&prepared, response);

            // [expect] and [capture] look at the unmasked response; what
            // they report is masked below. Secret captures (and every
            // secret captured earlier in the run) join the masker, so the
            // token a login returns is masked in its own response too.
            let checked = (!request.expect.is_empty() || !request.capture.is_empty()).then(|| {
                evaluate(
                    &request.expect,
                    &request.capture,
                    &ResponseFacts {
                        status: response.status,
                        headers: &response.headers,
                        body: &response.body,
                        duration_ms,
                    },
                )
            });
            let mut secret_texts: Vec<String> = prepared.secret_values.clone();
            secret_texts.extend(response.secret_values.iter().map(|s| s.expose().to_owned()));
            secret_texts.extend(
                run_vars
                    .values()
                    .filter(|v| v.secret)
                    .map(|v| v.value.expose().to_owned()),
            );
            if let Some(checked) = &checked {
                secret_texts.extend(
                    checked
                        .captured
                        .iter()
                        .filter(|c| c.secret)
                        .map(|c| c.value.clone()),
                );
            }
            let run_secrets = secret_texts[prepared.secret_values.len()..].to_vec();
            let masker =
                SecretMasker::for_send(&prepared, &cookie_values).with_secrets(&run_secrets);
            let mask = |text: &str| redact_message(&secret_texts, &masker.mask_str(text));
            let (assertions, captures) = match checked {
                Some(checked) => {
                    let results: Vec<CheckResult> = checked
                        .results
                        .into_iter()
                        .map(|mut r| {
                            r.map_text(mask);
                            r
                        })
                        .collect();
                    let captures = checked
                        .captured
                        .iter()
                        .map(|c| CaptureOutput {
                            name: c.name.clone(),
                            secret: c.secret,
                            value: (!c.secret).then(|| cut_value(&mask(&c.value))),
                        })
                        .collect();
                    if let (Some(run), Ok(store)) = (&run, cx.service::<CaptureStore>()) {
                        for c in checked.captured {
                            store.set(
                                run,
                                &c.name,
                                RunVar {
                                    value: Secret::new(c.value),
                                    secret: c.secret,
                                },
                            );
                        }
                    }
                    (Some(ExpectReport::new(results)), captures)
                }
                None => (None, Vec::new()),
            };
            let masked = MaskedResponse::new_off_thread(masker, response)
                .await
                .ok_or_else(|| ActionError::internal("masking the response failed"))?;
            let stored = responses.insert_masked(&workspace_id, request_id.clone(), masked);
            let response_id = stored.id.clone();
            let http = &stored.http;
            let status = http.status;
            let http_version = http.http_version.clone();
            let url = http.url.clone();
            let timing = http.timing.clone();
            let body_size = http.body.len() as u64;
            let redirects = http.redirects.len();
            // From the stored (masked) response, so it carries exactly
            // what response.get would return.
            let max_body_bytes = input.max_body_bytes.unwrap_or(DEFAULT_INLINE_BODY_BYTES);
            let (headers, body, body_truncated) = if max_body_bytes > 0 {
                inline_body(http, max_body_bytes)
            } else {
                (None, None, false)
            };
            let secrets_masked = stored.masked;
            // Only saved requests have a request id to announce; the UI
            // shows a response next to the request it belongs to.
            if let Some(request_id) = request_id {
                cx.events().emit(Event::ResponseReceived {
                    workspace_id,
                    request_id: request_id.to_string(),
                    response_id: response_id.to_string(),
                });
            }
            Ok(SendRequestOutput {
                response_id,
                status,
                http_version,
                url,
                timing,
                body_size,
                redirects,
                duration_ms,
                headers,
                body,
                body_truncated,
                secrets_masked,
                assertions,
                captures,
            })
        }
        .boxed()
    }
}

/// A captured value for output: at most 200 characters.
fn cut_value(value: &str) -> String {
    match value.char_indices().nth(200) {
        Some((at, _)) => format!("{}…", &value[..at]),
        None => value.to_owned(),
    }
}

/// For agents and MCP clients whose invocation went through a policy that
/// resolves requests ([`InteractivePolicy`](crate::action::InteractivePolicy)):
/// refuses to send anything other than what the policy evaluated (and a
/// human may have approved), unless that is allowed on its own, since files
/// can change between the check and the send. Returns the redirect guard:
/// a redirect to another host is followed only if the policy would allow a
/// request there.
///
/// A request that uses the browser session (`cookies = "browser"` or
/// in-page) was approved for that session on one host: if it changed, it is
/// refused outright. The core rules don't know about the browser session,
/// so "allowed on its own" isn't enough there.
fn recheck_policy(
    cx: &ActionContext,
    sending: &RequestTarget,
    root: Option<&Path>,
    browser_session: bool,
) -> Result<Option<RedirectGuard>, ActionError> {
    if !cx.caller().is_agent() {
        return Ok(None);
    }
    let checked = match cx.policy_check() {
        TargetCheck::NotApplicable => return Ok(None),
        TargetCheck::Unresolved => None,
        TargetCheck::Resolved(t) => t.get::<RequestTarget>(),
    };
    let Some(policy) = cx.services().get::<PolicyService>() else {
        return Ok(None);
    };
    let broker = cx.services().get::<ApprovalBroker>();
    // Rules and session grants don't look at how the browser session is
    // used, so "allowed on its own" below would let a request approved
    // without cookies start sending them: any change there is refused.
    if let Some(was) = checked
        && (was.mode != sending.mode || was.cookies != sending.cookies)
    {
        let session = |t: &RequestTarget| {
            format!(
                "mode {}, cookies {}",
                json!(t.mode).as_str().unwrap_or("?"),
                json!(t.cookies).as_str().unwrap_or("?")
            )
        };
        return Err(ActionError::denied(format!(
            "refusing to send: how the request uses the browser session changed after it was \
             checked ({} then; now {}); a workspace file was edited in between. Send it again \
             to be asked about the new request",
            session(was),
            session(sending)
        ))
        .with_details(json!({ "checked": checked, "sending": sending })));
    }
    // A browser-session send that changed in any other way (another host,
    // path or environment) is refused too: it was approved for the session
    // on what was checked, and the rules below don't know about sessions.
    if checked != Some(sending)
        && (browser_session || !allowed(&policy, broker.as_deref(), cx.caller(), sending, root))
    {
        let was = match checked {
            Some(t) => format!("checked {} {}", t.method, t.url),
            None => {
                "it couldn't be worked out when checked (the request didn't exist yet?)".to_owned()
            }
        };
        return Err(ActionError::denied(format!(
            "refusing to send: the request changed after it was checked ({was}; now {} {}); \
             a workspace file was edited in between. Send it again to be asked about the new request",
            sending.method, sending.url
        ))
        .with_details(json!({ "checked": checked, "sending": sending })));
    }
    let caller = cx.caller().clone();
    let root = root.map(Path::to_owned);
    let environment = sending.environment.clone();
    let (workspace, workspace_id) = (sending.workspace.clone(), sending.workspace_id.clone());
    Ok(Some(RedirectGuard::new(move |method, url| {
        let method = Method::new(method).unwrap_or_else(|_| Method::get());
        // The server picked this host: like a caller's, environments don't
        // vouch for it.
        let mut hop = resolve_request(
            None,
            &Request::new("", method, url),
            true,
            None,
            &IndexMap::new(),
            &IndexMap::new(),
        );
        hop.environment.clone_from(&environment);
        hop.workspace.clone_from(&workspace);
        hop.workspace_id.clone_from(&workspace_id);
        if allowed(&policy, broker.as_deref(), &caller, &hop, root.as_deref()) {
            Ok(())
        } else {
            Err(format!("a redirect to {} needs approval", hop.url))
        }
    })))
}

/// Whether the policy allows `target` without asking, or a session grant
/// covers it.
fn allowed(
    policy: &PolicyService,
    broker: Option<&ApprovalBroker>,
    caller: &Caller,
    target: &RequestTarget,
    root: Option<&Path>,
) -> bool {
    let subject = Subject {
        caller,
        action: SendRequest::ID,
        effect: SideEffect::External,
        request: Some(target),
    };
    policy.evaluate(&subject, root).decision == RuleDecision::Allow
        || broker.is_some_and(|b| {
            b.is_granted_scoped(
                caller,
                SendRequest::ID,
                &GrantScope::Key(target.grant_scope()),
            )
        })
}

/// The useful headers and the start of the body, as text, for
/// `request.send`'s output. A binary body is left out.
fn inline_body(
    response: &TransportResponse,
    max_body_bytes: u64,
) -> (Option<Vec<Header>>, Option<String>, bool) {
    let headers = response
        .headers
        .iter()
        .filter(|h| is_useful_header(&h.name))
        .cloned()
        .collect();
    let full = response.body.as_ref();
    if full.is_empty() {
        return (Some(headers), None, false);
    }
    match text_body(full, 0, max_body_bytes) {
        (text, BodyEncoding::Utf8, truncated) => (Some(headers), Some(text), truncated),
        _ => (Some(headers), None, false),
    }
}

/// Re-reads the manifest, the selected environment (`env`, else the
/// default) and the local config under the caller's lock, so edits made
/// outside the app are picked up before a send, and emits
/// `WorkspaceChanged` for each file that changed.
pub(super) fn reload_scope_files(
    cx: &ActionContext,
    handle: &WorkspaceHandle,
    ws: &mut Workspace,
    env: Option<&str>,
) -> Result<(), ActionError> {
    let before_manifest = ws.manifest().clone();
    ws.reload_file(Path::new(MANIFEST_FILE))?;
    let env_key = env
        .or(ws.manifest().default_environment.as_deref())
        .map(str::to_owned);
    let before_env = env_key.as_deref().and_then(|k| ws.environment(k)).cloned();
    let before_local = ws.local().cloned();
    if let Some(key) = &env_key {
        ws.reload_file(&Path::new(ENVIRONMENTS_DIR).join(format!("{key}.toml")))?;
    }
    ws.reload_file(Path::new(LOCAL_FILE))?;
    let workspace_id = handle.id().to_owned();
    if before_manifest != *ws.manifest() {
        cx.events().emit(Event::WorkspaceChanged {
            workspace_id: workspace_id.clone(),
            path: MANIFEST_FILE.to_owned(),
        });
    }
    if let Some(key) = &env_key
        && before_env != ws.environment(key).cloned()
    {
        cx.events().emit(Event::WorkspaceChanged {
            workspace_id: workspace_id.clone(),
            path: format!("{ENVIRONMENTS_DIR}/{key}.toml"),
        });
    }
    if before_local != ws.local().cloned() {
        cx.events().emit(Event::WorkspaceChanged {
            workspace_id,
            path: LOCAL_FILE.to_owned(),
        });
    }
    Ok(())
}

/// The `BrowserSession` service, or `unsupported` naming `what` needs it.
fn browser_session(
    cx: &ActionContext,
    what: &str,
) -> Result<Arc<Arc<dyn BrowserSession>>, ActionError> {
    cx.service::<Arc<dyn BrowserSession>>().map_err(|_| {
        ActionError::unsupported(format!(
            "{what} need per-domain consent from the browser module, which is not installed"
        ))
    })
}

/// The URL's host, lowercased (`prepare` checked the URL).
fn host_of(prepared: &PreparedRequest) -> String {
    url::Url::parse(&prepared.url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default()
}

fn session_error(prepared: &PreparedRequest, err: SessionError) -> ActionError {
    match err {
        SessionError::NotEnabled { host, message } => {
            ActionError::transport(format!("invalid_request: {}", prepared.redact(&message)))
                .with_details(json!({ "kind": TransportErrorKind::InvalidRequest, "host": host }))
        }
        SessionError::Failed(message) => ActionError::failed(prepared.redact(&message)),
    }
}

/// Adds the browser cookies to the request's `Cookie` header (after any the
/// request wrote itself) and registers their values as secrets, so every
/// message, record and log masks them. Returns the values, so the response
/// masker can keep only the secret-looking ones.
fn add_cookies(prepared: &mut PreparedRequest, cookies: &[SessionCookie]) -> Vec<String> {
    if cookies.is_empty() {
        return Vec::new();
    }
    let value = cookie_header(cookies);
    match prepared
        .headers
        .iter_mut()
        .find(|h| h.name.eq_ignore_ascii_case("cookie"))
    {
        Some(existing) if !existing.value.trim().is_empty() => {
            existing.value = format!("{}; {value}", existing.value);
        }
        Some(existing) => existing.value = value,
        None => prepared.headers.push(Header {
            name: "Cookie".to_owned(),
            value,
        }),
    }
    let values: Vec<String> = cookies
        .iter()
        .map(|c| c.value.expose().to_owned())
        .filter(|v| !v.is_empty())
        .collect();
    prepared.secret_values.extend(values.iter().cloned());
    values
}

/// Input of `transport.list`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListTransportsInput {}

/// Output of `transport.list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ListTransportsOutput {
    /// The send modes this build and host can use.
    pub transports: Vec<TransportInfo>,
}

/// One installed transport.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TransportInfo {
    /// The request `mode` it sends.
    pub mode: SendMode,
    /// The profile used when a request names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    /// What a request's `profile` may say (aliases first).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<TransportProfile>,
}

/// `transport.list`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListTransports;

impl Action for ListTransports {
    const ID: &'static str = "transport.list";
    const TITLE: &'static str = "List Send Modes";
    const DESCRIPTION: &'static str = "List the send modes available for request.send's `mode` \
(direct, impersonated, in_page; impersonated only in builds with the `impersonate` feature) and, \
for impersonated, the browser profiles a request's `profile` may name: family aliases such as \
\"chrome\" or \"firefox\" (with the version they stand for), then every versioned profile.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ListTransportsInput;
    type Output = ListTransportsOutput;

    fn run(
        &self,
        cx: ActionContext,
        _input: ListTransportsInput,
    ) -> BoxFuture<'static, Result<ListTransportsOutput, ActionError>> {
        async move {
            let transports = cx.service::<Transports>()?;
            Ok(ListTransportsOutput {
                transports: transports
                    .list()
                    .iter()
                    .map(|t| TransportInfo {
                        mode: t.mode(),
                        default_profile: t.default_profile(),
                        profiles: t.profiles(),
                    })
                    .collect(),
            })
        }
        .boxed()
    }
}

/// Masks secret values in the URLs of a response, whatever their length
/// (the store then masks headers and text body, see [`SecretMasker`]).
fn redact_response(
    prepared: &PreparedRequest,
    mut response: TransportResponse,
) -> TransportResponse {
    response.url = prepared.redact(&response.url);
    for hop in &mut response.redirects {
        hop.url = prepared.redact(&hop.url);
        hop.location = prepared.redact(&hop.location);
    }
    response
}

pub(super) fn scope_error(err: ScopeError) -> ActionError {
    let message = err.to_string();
    match err {
        ScopeError::UnknownEnvironment { name, available } => ActionError::invalid_input(message)
            .with_details(json!({ "environment": name, "available": available })),
    }
}

pub(super) fn prepare_error(err: PrepareError) -> ActionError {
    let message = err.to_string();
    match err {
        PrepareError::MissingVariables(missing) => ActionError::invalid_input(format!(
            "{message}; pass them in `vars` or define them in the environment"
        ))
        .with_details(json!({ "missing": missing })),
        PrepareError::Template { field, .. } => {
            ActionError::invalid_input(message).with_details(json!({ "field": field }))
        }
        PrepareError::InvalidUrl { url, reason } => ActionError::invalid_input(message)
            .with_details(json!({ "field": "url", "url": url, "reason": reason })),
        PrepareError::ProcessEnvNotAllowed(_) => ActionError::invalid_input(message),
        PrepareError::Network { field, .. } => ActionError::invalid_input(message)
            .with_details(json!({ "field": format!("network.{field}") })),
        PrepareError::UnsupportedDynamic(_) => ActionError::unsupported(message),
        PrepareError::Secret(_) => ActionError::failed(message),
    }
}

fn transport_error(prepared: &PreparedRequest, err: TransportError) -> ActionError {
    let message = prepared.redact(&err.message);
    match err.kind {
        TransportErrorKind::Cancelled => ActionError::cancelled(message),
        TransportErrorKind::UnsupportedMode => ActionError::unsupported(message)
            .with_details(json!({ "kind": err.kind, "mode": prepared.mode })),
        kind => ActionError::transport(format!("{kind}: {message}"))
            .with_details(json!({ "kind": kind })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every field of a request file is accepted inline (so a new `Request`
    /// field fails here until `InlineRequest` has it too), and converts back
    /// unchanged.
    #[test]
    fn inline_request_has_the_request_file_shape() {
        let mut request = Request::new(
            "Create user",
            Method::new("POST").unwrap(),
            "{{base_url}}/users",
        );
        request.mode = SendMode::Impersonated;
        request.profile = Some("chrome".into());
        request.cookies = CookieSource::Browser;
        request.query = vec![KeyValue::new("page", "1")];
        request.headers = vec![KeyValue::new("Accept", "application/json")];
        request.body = Body::Json {
            content: "{}".into(),
        };
        request.settings.timeout_ms = Some(5000);
        let value = serde_json::to_value(&request).unwrap();
        let inline: InlineRequest = serde_json::from_value(value).unwrap();
        assert_eq!(Request::from(inline), request);

        let minimal: InlineRequest =
            serde_json::from_value(json!({ "url": "http://localhost:3000" })).unwrap();
        let minimal = Request::from(minimal);
        assert_eq!(minimal.method.as_str(), "GET");
        assert_eq!(minimal.name, "");
    }
}
