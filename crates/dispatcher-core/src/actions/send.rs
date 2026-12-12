//! `request.send`: interpolate a saved request, send it through the
//! transport for its mode, and store the response.
//!
//! Secrets come from the `Arc<dyn SecretStore>` service (see
//! [`super::register`]). Secret values never reach the output, errors or
//! events: URLs and transport messages pass through
//! [`PreparedRequest::redact`], and the stored response's URLs are redacted
//! too, so `response.get` can't leak them either.

use std::path::Path;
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
use crate::action::{Action, ActionContext, ActionError, ProgressUpdate, SideEffect};
use crate::events::Event;
use crate::id::RequestId;
use crate::interpolate::{PrepareError, Scope, ScopeError, prepare};
use crate::secrets::SecretStore;
use crate::state::{ResponseId, ResponseStore};
use crate::transport::{
    PreparedRequest, Timing, TransportError, TransportErrorKind, TransportResponse, Transports,
};
use crate::workspace::{ENVIRONMENTS_DIR, LOCAL_FILE, MANIFEST_FILE};

/// Input of `request.send`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendRequestInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Request id, e.g. "users/create-user".
    pub id: RequestId,
    /// Environment key (file stem under environments/, e.g. "dev"). Defaults
    /// to the workspace's default_environment.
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
}

/// Output of `request.send`: a summary of the response. Fetch headers and
/// body with response.get.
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
}

/// `request.send`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SendRequest;

impl Action for SendRequest {
    const ID: &'static str = "request.send";
    const TITLE: &'static str = "Send Request";
    const DESCRIPTION: &'static str = "Send a saved request over the network and store the response. \
{{variables}} are resolved from, highest first: `vars`, .dispatcher/local.toml, the environment's secrets, \
the environment's vars, the workspace's vars. `env` picks the environment (default: the workspace's default_environment). \
`overrides` changes the request for this send only, without saving it (same shape as request.update's patch). \
Returns a summary (status, final URL, timing, body size, redirect count) and a `response_id`; \
read headers and body with response.get. HTTP error statuses are not errors. \
Errors: invalid_input with details.missing listing undefined variables, or details.available for an unknown environment; \
unsupported for a send mode with no transport; transport with details.kind (dns, connect, tls, timeout, …); cancelled. \
Secret values are masked as •••• in everything returned.";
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
            let handle = resolve(&cx, input.workspace.as_deref())?;
            let secrets = cx.service::<Arc<dyn SecretStore>>()?;
            let transports = cx.service::<Transports>()?;
            let responses = cx.service::<ResponseStore>()?;

            // Read under the lock; the guard is dropped at the end of the
            // block, before any `.await`. Secrets are looked up lazily by
            // `prepare`, outside the lock (a keychain may prompt).
            let (request, scope) = {
                let mut ws = handle.write();
                let (mut request, _) = refresh(&cx, &handle, &mut ws, &input.id)?;
                if let Some(overrides) = &input.overrides {
                    overrides.apply(&mut request);
                }
                // Re-read the manifest, the selected environment and the
                // local config under the same lock, so edits made outside
                // the app are picked up like the request file just was.
                let before_manifest = ws.manifest().clone();
                ws.reload_file(Path::new(MANIFEST_FILE))?;
                let env_key = input
                    .env
                    .as_deref()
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
                let scope = Scope::for_workspace(&ws, input.env.as_deref(), input.vars, &**secrets)
                    .map_err(scope_error)?;
                (request, scope)
            };
            let prepared = prepare(&request, &scope).map_err(prepare_error)?;
            drop(scope);

            let transport = transports
                .get(prepared.mode)
                .map_err(|e| transport_error(&prepared, e))?;

            cx.progress(ProgressUpdate::message("sending"));
            let started = Instant::now();
            let result = transport
                .send(prepared.clone(), cx.cancellation().clone())
                .await;
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let response = result.map_err(|e| transport_error(&prepared, e))?;
            cx.progress(ProgressUpdate::message("receiving"));

            let response = redact_response(&prepared, response);
            let status = response.status;
            let http_version = response.http_version.clone();
            let url = response.url.clone();
            let timing = response.timing.clone();
            let body_size = response.body.len() as u64;
            let redirects = response.redirects.len();
            let response_id = responses.insert(handle.id(), Some(input.id.clone()), response);
            cx.events().emit(Event::ResponseReceived {
                workspace_id: handle.id().to_owned(),
                request_id: input.id.to_string(),
                response_id: response_id.to_string(),
            });
            Ok(SendRequestOutput {
                response_id,
                status,
                http_version,
                url,
                timing,
                body_size,
                redirects,
                duration_ms,
            })
        }
        .boxed()
    }
}

/// Masks secret values in the URLs of a response before it is stored.
/// Headers and body come from the server and are kept as they are.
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

fn scope_error(err: ScopeError) -> ActionError {
    let message = err.to_string();
    match err {
        ScopeError::UnknownEnvironment { name, available } => ActionError::invalid_input(message)
            .with_details(json!({ "environment": name, "available": available })),
    }
}

fn prepare_error(err: PrepareError) -> ActionError {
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
