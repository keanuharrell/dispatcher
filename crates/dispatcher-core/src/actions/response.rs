//! `response.get`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::resolve;
use crate::action::{Action, ActionContext, ActionError, Caller, SideEffect};
use crate::id::RequestId;
use crate::state::{Response, ResponseId, ResponseStore};
use crate::transport::{Header, RedirectHop, Timing};

/// Default `max_bytes` of `response.get`: 1 MiB.
pub const DEFAULT_MAX_BODY_BYTES: u64 = 1024 * 1024;

/// How `response.get` returns the body.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BodyMode {
    /// Metadata only; no body.
    None,
    /// The body as UTF-8 text (invalid bytes become U+FFFD).
    #[default]
    Text,
    /// The body as standard base64, for binary content.
    Base64,
}

/// How `body` is encoded in the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BodyEncoding {
    /// Valid UTF-8, returned as is.
    Utf8,
    /// Not valid UTF-8; invalid bytes were replaced with U+FFFD. Ask again
    /// with body "base64" for the exact bytes.
    Utf8Lossy,
    /// Standard base64 (with padding).
    Base64,
}

/// Input of `response.get`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetResponseInput {
    /// The response to read, as returned by request.send. If omitted, the
    /// latest response to `request_id` (or, without it, the latest response
    /// in the workspace) is returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<ResponseId>,
    /// Workspace id or root path, used with `request_id`. Optional when
    /// exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Return the latest response to this saved request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<RequestId>,
    /// How to return the body: "none", "text" (default) or "base64".
    #[serde(default)]
    pub body: BodyMode,
    /// Return at most this many body bytes (default 1048576, i.e. 1 MiB);
    /// `body_truncated` tells whether more exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// Show secret values the server echoed back instead of "••••". Only
    /// the user's app may ask (the UI's reveal toggle); every other caller
    /// gets `denied`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reveal_secrets: bool,
}

/// A stored response, as `response.get` returns it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResponseView {
    pub id: ResponseId,
    /// Workspace id the request was sent from; empty for an inline
    /// request sent outside any workspace.
    pub workspace_id: String,
    /// The saved request that was sent; absent for inline requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<RequestId>,
    /// When it was received, in Unix milliseconds.
    pub received_at_ms: u64,
    /// HTTP status code. Error statuses (4xx, 5xx) are normal responses.
    pub status: u16,
    /// e.g. "HTTP/1.1", "HTTP/2".
    pub http_version: String,
    /// Final URL, after redirects.
    pub url: String,
    /// Response headers, in order.
    pub headers: Vec<Header>,
    pub timing: Timing,
    /// Redirects followed on the way, in order.
    pub redirects: Vec<RedirectHop>,
    /// The server's IP address and port, when the transport knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_addr: Option<String>,
    /// Full body size in bytes (after decompression).
    pub body_size: u64,
    /// The body (possibly truncated), absent when body is "none".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// How `body` is encoded; absent when body is "none".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_encoding: Option<BodyEncoding>,
    /// Whether `body` stops before the end of the real body (because of
    /// `max_bytes`).
    pub body_truncated: bool,
    /// Whether secret values of the send were replaced with "••••" in the
    /// URL, headers or body (the server echoed one back).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secrets_masked: bool,
}

impl ResponseView {
    /// The view of `response`: masked, or as received with `reveal`.
    fn of(response: Response, mode: BodyMode, max_bytes: u64, reveal: bool) -> Self {
        let http = if reveal {
            response.revealed().clone()
        } else {
            response.http.clone()
        };
        let Response {
            id,
            workspace_id,
            request_id,
            received_at_ms,
            masker,
            masked,
            ..
        } = response;
        // A binary body is stored as received (masking never rewrites it);
        // its text rendering is still masked. Base64 returns exact bytes.
        let text_source: std::borrow::Cow<'_, [u8]> = if reveal || mode != BodyMode::Text {
            std::borrow::Cow::Borrowed(http.body.as_ref())
        } else {
            masker.mask_bytes(http.body.as_ref())
        };
        let secrets_masked = !reveal && (masked || text_source.len() != http.body.len());
        let full = http.body.as_ref();
        let limit = usize::try_from(max_bytes).unwrap_or(usize::MAX);
        let (body, body_encoding, body_truncated) = match mode {
            BodyMode::None => (None, None, false),
            BodyMode::Base64 => {
                let shown = full.get(..limit).unwrap_or(full);
                let truncated = shown.len() < full.len();
                (
                    Some(BASE64.encode(shown)),
                    Some(BodyEncoding::Base64),
                    truncated,
                )
            }
            BodyMode::Text => {
                let text = text_source.as_ref();
                let mut shown = text.get(..limit).unwrap_or(text);
                let truncated = shown.len() < text.len();
                // Don't split a UTF-8 character at the cut.
                if truncated
                    && let Err(e) = std::str::from_utf8(shown)
                    && e.error_len().is_none()
                {
                    shown = shown.get(..e.valid_up_to()).unwrap_or(shown);
                }
                let (text, encoding) = match String::from_utf8_lossy(shown) {
                    std::borrow::Cow::Borrowed(s) => (s.to_owned(), BodyEncoding::Utf8),
                    std::borrow::Cow::Owned(s) => (s, BodyEncoding::Utf8Lossy),
                };
                (Some(text), Some(encoding), truncated)
            }
        };
        Self {
            id,
            workspace_id,
            request_id,
            received_at_ms,
            status: http.status,
            http_version: http.http_version,
            url: http.url,
            headers: http.headers,
            timing: http.timing,
            redirects: http.redirects,
            remote_addr: http.remote_addr,
            body_size: u64::try_from(full.len()).unwrap_or(u64::MAX),
            body,
            body_encoding,
            body_truncated,
            secrets_masked,
        }
    }
}

/// `response.get`.
#[derive(Debug, Clone, Copy, Default)]
pub struct GetResponse;

impl Action for GetResponse {
    const ID: &'static str = "response.get";
    const TITLE: &'static str = "Get Response";
    const DESCRIPTION: &'static str = "Read a received HTTP response: status, headers, timing, redirects and body. \
Pick it by `response_id` (returned by request.send), or by `request_id` for that request's latest response, \
or with neither for the latest response in the workspace. Only recent responses are kept (the last 20 per request, in memory). \
`body` is \"text\" by default (UTF-8, invalid bytes replaced and body_encoding \"utf8_lossy\"), \"base64\" for exact bytes, \
or \"none\" for metadata only. Bodies longer than `max_bytes` (default 1 MiB) are cut and `body_truncated` is true; \
`body_size` is always the full size. \
Secret values of the send that the server echoed back are masked as •••• in the URL, headers and text body \
(`secrets_masked` is true when that happened).";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = GetResponseInput;
    type Output = ResponseView;

    fn run(
        &self,
        cx: ActionContext,
        input: GetResponseInput,
    ) -> BoxFuture<'static, Result<ResponseView, ActionError>> {
        async move {
            if input.reveal_secrets && !matches!(cx.caller(), Caller::Ui { .. }) {
                return Err(ActionError::denied(
                    "reveal_secrets is only for the user, in the Dispatcher app",
                ));
            }
            let store = cx.service::<ResponseStore>()?;
            let response = match &input.response_id {
                Some(id) => store.get(id).ok_or_else(|| {
                    ActionError::not_found(format!(
                        "no response {id}; it may have been evicted (only recent responses are kept)"
                    ))
                    .with_details(json!({ "response_id": id }))
                })?,
                None => {
                    let handle = resolve(&cx, input.workspace.as_deref())?;
                    match &input.request_id {
                        Some(request_id) => {
                            store.latest_for(handle.id(), request_id).ok_or_else(|| {
                                ActionError::not_found(format!(
                                    "request {request_id} has no response yet; send it with request.send"
                                ))
                                .with_details(json!({ "request_id": request_id }))
                            })?
                        }
                        None => store.latest_in_workspace(handle.id()).ok_or_else(|| {
                            ActionError::not_found(
                                "no response has been received in this workspace yet",
                            )
                        })?,
                    }
                }
            };
            Ok(ResponseView::of(
                response,
                input.body,
                input.max_bytes.unwrap_or(DEFAULT_MAX_BODY_BYTES),
                input.reveal_secrets,
            ))
        }
        .boxed()
    }
}
