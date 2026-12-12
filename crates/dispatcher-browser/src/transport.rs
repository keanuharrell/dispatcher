//! [`InPageTransport`]: `request.send` with `mode = "in_page"` runs `fetch`
//! inside a tab of the target site, through the extension
//! (ARCHITECTURE.md §8c, "In-page transport").

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use dispatcher_core::SendMode;
use dispatcher_core::action::{
    ActionError, AuditOutcome, AuditRecord, AuditSink, Caller, CancellationToken, ErrorCode,
};
use dispatcher_core::transport::{
    Header, PreparedBody, PreparedRequest, Timing, Transport, TransportError, TransportErrorKind,
    TransportResponse,
};
use futures::future::{BoxFuture, FutureExt};
use serde_json::json;

use crate::bridge::{BridgeError, BrowserBridge, DEFAULT_COMMAND_TIMEOUT, now_ms};
use crate::cdp::session::InPageRequest;
use crate::wire::{FetchCommand, FetchResult, NameValue, Redirect, ToExtension};

/// The audit action id of an in-page fetch.
pub const IN_PAGE_AUDIT_ACTION: &str = "browser.in_page.fetch";

/// Sends requests from inside the user's browser.
#[derive(Clone)]
pub struct InPageTransport {
    bridge: Arc<BrowserBridge>,
    audit: Option<Arc<dyn AuditSink>>,
}

impl fmt::Debug for InPageTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InPageTransport")
            .field("audit", &self.audit.is_some())
            .finish_non_exhaustive()
    }
}

impl InPageTransport {
    pub fn new(bridge: Arc<BrowserBridge>, audit: Option<Arc<dyn AuditSink>>) -> Self {
        Self { bridge, audit }
    }

    async fn run(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> Result<(TransportResponse, Via), TransportError> {
        let url = url::Url::parse(&request.url).map_err(|e| {
            err(
                TransportErrorKind::InvalidRequest,
                format!("invalid URL: {e}"),
            )
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(err(
                TransportErrorKind::InvalidRequest,
                "in-page requests need an http(s) URL",
            ));
        }
        let host = url
            .host_str()
            .ok_or_else(|| err(TransportErrorKind::InvalidRequest, "the URL has no host"))?
            .to_ascii_lowercase();
        let config = self.bridge.config().get();
        if !config.settings_for_host(&host).in_page {
            return Err(err(
                TransportErrorKind::InvalidRequest,
                format!(
                    "in-page mode is not enabled for {host}: enable it with \
                     `dispatch browser in-page allow {host}`"
                ),
            ));
        }
        let body_base64 = match &request.body {
            PreparedBody::None => None,
            PreparedBody::Bytes(bytes) => Some(BASE64.encode(bytes)),
        };
        let headers: Vec<NameValue> = request
            .headers
            .iter()
            .map(|h| NameValue {
                name: h.name.clone(),
                value: h.value.clone(),
            })
            .collect();
        let timeout_ms = request.timeout_ms;
        // The browser follows redirects itself, so a redirect guard (an
        // agent's send, ARCHITECTURE.md §8b "Redirects") can't be asked per
        // hop: don't follow any; the page gets an opaque redirect (status 0).
        let redirect = if request.follow_redirects && request.redirect_guard.is_none() {
            Redirect::Follow
        } else {
            Redirect::Manual
        };
        let method = request.method.as_str().to_owned();
        let target = request.url.clone();
        // The extension enforces `timeout_ms`; wait a little longer for its
        // answer.
        let wait = timeout_ms
            .map(|ms| Duration::from_millis(ms) + Duration::from_secs(5))
            .unwrap_or(DEFAULT_COMMAND_TIMEOUT);
        let started = Instant::now();
        let cdp = self.bridge.cdp();
        // The extension first (the user's own session, M3); a Dispatcher
        // browser session when no extension tab is on the origin (§8d).
        let via_extension = if self.bridge.is_connected() {
            Some(
                self.bridge
                    .request(
                        |id| {
                            ToExtension::Fetch(FetchCommand {
                                id,
                                url: target.clone(),
                                method: method.clone(),
                                headers: headers.clone(),
                                body_base64: body_base64.clone(),
                                timeout_ms,
                                redirect,
                            })
                        },
                        wait,
                        // Another Chrome profile may have the tab, or site access.
                        &["no_tab", "no_host_access"],
                        &cancel,
                    )
                    .await,
            )
        } else {
            None
        };
        let fallback = |e: &BridgeError| {
            matches!(e, BridgeError::NotConnected | BridgeError::Disconnected)
                || matches!(e, BridgeError::Remote(r) if r.code == "no_tab" || r.code == "no_host_access")
        };
        // Credentials added on the way (a borrowed page `Authorization`),
        // reported so the response is masked for them too.
        let mut borrowed = Vec::new();
        let (result, via) = match via_extension {
            Some(Ok(value)) => {
                let result: FetchResult = serde_json::from_value(value).map_err(|e| {
                    err(
                        TransportErrorKind::Other,
                        format!("the extension's fetch result is malformed: {e}"),
                    )
                })?;
                (result, Via::extension())
            }
            Some(Err(e)) if !(fallback(&e) && cdp.count() > 0) => {
                return Err(bridge_error(e, &url));
            }
            _ if cdp.count() == 0 => {
                return Err(bridge_error(BridgeError::NotConnected, &url));
            }
            _ => {
                let request = InPageRequest {
                    url: target.clone(),
                    method: method.clone(),
                    headers: headers.clone(),
                    body_base64: body_base64.clone(),
                    timeout_ms,
                    redirect,
                };
                match cdp.in_page_fetch(&request, &cancel).await {
                    Some(Ok(outcome)) => {
                        borrowed.extend(outcome.borrowed_auth);
                        (
                            outcome.result,
                            Via {
                                path: format!("cdp:{}", outcome.session),
                                page_auth: outcome.page_auth,
                            },
                        )
                    }
                    Some(Err(e)) => return Err(session_error(&e)),
                    None => return Err(bridge_error(BridgeError::NotConnected, &url)),
                }
            }
        };
        let body = BASE64.decode(result.body_base64.as_bytes()).map_err(|e| {
            err(
                TransportErrorKind::Other,
                format!("the extension's response body is not base64: {e}"),
            )
        })?;
        let total_ms = if result.duration_ms > 0.0 {
            result.duration_ms
        } else {
            started.elapsed().as_secs_f64() * 1000.0
        };
        Ok((
            TransportResponse {
                status: result.status,
                http_version: "in-page".into(),
                url: result.url,
                headers: result
                    .headers
                    .into_iter()
                    .map(|h| Header {
                        name: h.name,
                        value: h.value,
                    })
                    .collect(),
                body: body.into(),
                timing: Timing {
                    total_ms,
                    ..Timing::default()
                },
                redirects: Vec::new(),
                remote_addr: None,
                secret_values: borrowed,
            },
            via,
        ))
    }

    fn audit(
        &self,
        caller: Caller,
        request: &PreparedRequest,
        started_ms: u64,
        elapsed: Duration,
        outcome: &Result<(TransportResponse, Via), TransportError>,
    ) {
        let Some(audit) = &self.audit else {
            return;
        };
        let mut input = json!({
            "method": request.method.as_str(),
            "url": request.redact(&request.url),
        });
        if let Ok((_, via)) = outcome {
            input["via"] = json!(via.path);
            if via.page_auth {
                // Only that it happened: never the value.
                input["page_auth"] = json!(true);
            }
        }
        let outcome = match outcome {
            Ok(_) => AuditOutcome::Completed,
            Err(e) => AuditOutcome::Failed {
                code: match e.kind {
                    TransportErrorKind::Cancelled => ErrorCode::Cancelled,
                    _ => ErrorCode::Transport,
                },
                message: request.redact(&e.message),
            },
        };
        audit.record(&AuditRecord {
            ts: started_ms,
            caller,
            action: IN_PAGE_AUDIT_ACTION.into(),
            input,
            outcome,
            duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        });
    }
}

/// Which path an in-page send took, for the audit.
#[derive(Debug)]
struct Via {
    /// `extension` or `cdp:<session>`.
    path: String,
    /// Whether a borrowed page `Authorization` header was added.
    page_auth: bool,
}

impl Via {
    fn extension() -> Self {
        Self {
            path: "extension".into(),
            page_auth: false,
        }
    }
}

/// A failed in-page fetch in a browser session.
fn session_error(e: &ActionError) -> TransportError {
    let kind = e
        .details
        .as_ref()
        .and_then(|d| d.get("kind"))
        .and_then(serde_json::Value::as_str);
    let kind = match (e.code, kind) {
        (ErrorCode::Cancelled, _) => TransportErrorKind::Cancelled,
        (_, Some("timeout")) => TransportErrorKind::Timeout,
        (_, Some("session_closed")) => TransportErrorKind::Connect,
        _ => TransportErrorKind::Other,
    };
    err(kind, format!("in the browser session: {}", e.message))
}

fn err(kind: TransportErrorKind, message: impl Into<String>) -> TransportError {
    TransportError::new(kind, message)
}

fn bridge_error(error: BridgeError, url: &url::Url) -> TransportError {
    match error {
        BridgeError::Cancelled => err(TransportErrorKind::Cancelled, "cancelled"),
        BridgeError::Timeout(t) => err(
            TransportErrorKind::Timeout,
            format!("no answer from the browser within {t:?}"),
        ),
        BridgeError::TooLarge { .. } => err(TransportErrorKind::InvalidRequest, error.to_string()),
        BridgeError::NotConnected | BridgeError::Disconnected => {
            err(TransportErrorKind::Connect, error.to_string())
        }
        BridgeError::Remote(remote) => match remote.code.as_str() {
            "no_tab" => err(
                TransportErrorKind::Connect,
                format!(
                    "no browser tab is open on {}: open one first (in-page requests run inside \
                     a tab of the site), or start a Dispatcher browser session \
                     (`dispatch browser session start`), which opens one itself",
                    url.origin().ascii_serialization()
                ),
            ),
            "timeout" => err(TransportErrorKind::Timeout, remote.message),
            "not_allowed" | "no_host_access" | "bad_request" | "too_large" => {
                err(TransportErrorKind::InvalidRequest, remote.message)
            }
            _ => err(TransportErrorKind::Other, remote.to_string()),
        },
        BridgeError::Malformed(_) => err(TransportErrorKind::Other, error.to_string()),
    }
}

impl Transport for InPageTransport {
    fn mode(&self) -> SendMode {
        SendMode::InPage
    }

    fn send(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<TransportResponse, TransportError>> {
        // Without a caller (not through `request.send`), audit as unknown.
        self.send_as(
            request,
            Caller::Cli {
                client: "unknown".into(),
            },
            cancel,
        )
    }

    fn send_as(
        &self,
        request: PreparedRequest,
        caller: Caller,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<TransportResponse, TransportError>> {
        let this = self.clone();
        async move {
            let started_ms = now_ms();
            let started = Instant::now();
            let outcome = this.run(request.clone(), cancel).await;
            this.audit(caller, &request, started_ms, started.elapsed(), &outcome);
            outcome.map(|(response, _)| response)
        }
        .boxed()
    }
}
