//! The contract between request preparation, transports and the response store.
//!
//! - [`PreparedRequest`] is a request after interpolation: every `{{variable}}`
//!   is resolved, query params are already in the URL, and the body is bytes.
//! - A [`Transport`] sends it in one [`SendMode`] and returns a [`Response`].
//! - [`Transports`] is the registry service that `request.send` uses to pick a
//!   transport by mode. Modules install transports into it at host build time.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, RwLock};

use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::action::{Caller, CancellationToken};
use crate::model::{Method, SendMode};
use crate::network::{Diagnosis, NetworkConfig};
use crate::secrets::Secret;

/// One header or form field after interpolation. Order and duplicates are kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Header {
    /// The header or field name.
    pub name: String,
    /// The header or field value.
    pub value: String,
}

/// A request ready to go on the wire. Produced by interpolation, consumed by transports.
#[derive(Clone, PartialEq, Eq)]
pub struct PreparedRequest {
    pub method: Method,
    /// Absolute URL with the enabled query params already appended and encoded.
    pub url: String,
    /// Enabled headers, in file order. Includes a `Content-Type` derived from the
    /// body type unless the user set one.
    pub headers: Vec<Header>,
    pub body: PreparedBody,
    pub timeout_ms: Option<u64>,
    pub follow_redirects: bool,
    /// Trace mode (`settings.trace`): the direct transport opens a fresh
    /// connection per hop and fills [`Timing`]'s connection phases. Other
    /// transports ignore it.
    pub trace: bool,
    pub mode: SendMode,
    /// The impersonation profile (`mode = "impersonated"`); `None` is the
    /// transport's default. Other transports ignore it.
    pub profile: Option<String>,
    /// Secret values that went into this request. Anything shown to a user,
    /// log or agent must mask them; see [`PreparedRequest::redact`].
    pub secret_values: Vec<String>,
    /// Asked before following a redirect to another host; `Err` stops
    /// there and returns the redirect response. `request.send` sets it for
    /// agents and MCP clients, so a redirect can't take a request somewhere
    /// the approval policy wouldn't let it go.
    pub redirect_guard: Option<RedirectGuard>,
    /// The environment's `[network]` settings (proxy, extra roots, client
    /// certificate), resolved. The direct transport applies them; others
    /// ignore them.
    pub network: NetworkConfig,
}

/// Decides whether a redirect may be followed: called with the next hop's
/// method and URL, `Err(reason)` to stop.
#[derive(Clone)]
pub struct RedirectGuard(Arc<RedirectCheck>);

/// `(method, url) -> Ok(()) | Err(reason)`.
type RedirectCheck = dyn Fn(&str, &str) -> Result<(), String> + Send + Sync;

impl RedirectGuard {
    pub fn new(check: impl Fn(&str, &str) -> Result<(), String> + Send + Sync + 'static) -> Self {
        Self(Arc::new(check))
    }

    /// Whether a hop to `url` with `method` may be followed.
    pub fn check(&self, method: &str, url: &str) -> Result<(), String> {
        (self.0)(method, url)
    }
}

impl PartialEq for RedirectGuard {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for RedirectGuard {}

impl fmt::Debug for RedirectGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RedirectGuard")
    }
}

impl PreparedRequest {
    /// Replace every secret value occurring in `text` with `••••`: raw,
    /// and percent-, form- or base64-encoded
    /// ([`redact_message`](crate::mask::redact_message)), since HTTP
    /// clients' errors quote the encoded URL.
    pub fn redact(&self, text: &str) -> String {
        crate::mask::redact_message(&self.secret_values, text)
    }
}

/// Never print secrets: `Debug` shows the redacted URL and header names only.
impl fmt::Debug for PreparedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedRequest")
            .field("method", &self.method)
            .field("url", &self.redact(&self.url))
            .field(
                "headers",
                &self.headers.iter().map(|h| &h.name).collect::<Vec<_>>(),
            )
            .field("body_len", &self.body.len())
            .field("mode", &self.mode)
            .field("profile", &self.profile)
            .field("network", &self.network)
            .finish_non_exhaustive()
    }
}

/// The body after interpolation and encoding (form bodies are already URL-encoded).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PreparedBody {
    #[default]
    None,
    Bytes(bytes::Bytes),
}

impl PreparedBody {
    pub fn len(&self) -> usize {
        match self {
            PreparedBody::None => 0,
            PreparedBody::Bytes(b) => b.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Phase timings in milliseconds.
///
/// Every transport fills `total`, `ttfb` and `download`. A traced direct
/// send (`settings.trace = true`, ARCHITECTURE.md §6) also fills `dns`,
/// `connect` and `tls` (`tls` only for https), plus `redirect` after
/// redirects; then each phase starts where the previous one ended, so
/// `redirect + dns + connect + tls + ttfb + download` equals `total`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Timing {
    /// From sending the request to the end of the body.
    pub total_ms: f64,
    /// Time to first byte: until the response headers arrived. Without
    /// connection phases it runs from the start of the send (connecting and
    /// any redirect hops included); in a trace it runs from the end of the
    /// final hop's connection setup (TCP, or TLS for https), so it includes
    /// the HTTP handshake (the HTTP/2 preface) and writing the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttfb_ms: Option<f64>,
    /// Reading the body, after the headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_ms: Option<f64>,
    /// DNS lookup of the final hop's host. Trace only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_ms: Option<f64>,
    /// TCP connect of the final hop. Trace only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_ms: Option<f64>,
    /// TLS handshake of the final hop (https only). Trace only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_ms: Option<f64>,
    /// Redirect hops before the final request, all phases included. Trace
    /// only, when a redirect was followed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_ms: Option<f64>,
}

impl Timing {
    /// Whether connection phases were measured (a traced send).
    pub fn has_phases(&self) -> bool {
        self.dns_ms.is_some() || self.connect_ms.is_some()
    }
}

/// One redirect that was followed on the way to the final response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RedirectHop {
    /// The redirect status, such as 301 or 302.
    pub status: u16,
    /// The URL that answered with the redirect.
    pub url: String,
    /// The `Location` it pointed to, resolved to an absolute URL.
    pub location: String,
}

/// What a transport returns. The response store assigns the id and request id.
#[derive(Clone, Debug, PartialEq)]
pub struct TransportResponse {
    pub status: u16,
    /// e.g. `HTTP/1.1`, `HTTP/2`.
    pub http_version: String,
    /// Final URL after redirects.
    pub url: String,
    pub headers: Vec<Header>,
    /// Decoded body (after content-encoding decompression).
    pub body: bytes::Bytes,
    pub timing: Timing,
    pub redirects: Vec<RedirectHop>,
    pub remote_addr: Option<String>,
    /// Credentials the transport added itself, beyond the request's (the
    /// in-page transport's borrowed page `Authorization`): the response is
    /// masked for them too. Empty for most transports; never stored.
    pub secret_values: Vec<Secret>,
}

/// Why a transport could not produce a response. HTTP error statuses are not
/// transport errors: a 500 is a successful [`TransportResponse`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, thiserror::Error)]
#[error("{kind}: {message}")]
pub struct TransportError {
    pub kind: TransportErrorKind,
    pub message: String,
}

impl TransportError {
    pub fn new(kind: TransportErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TransportErrorKind {
    InvalidRequest,
    Dns,
    Connect,
    Tls,
    Timeout,
    TooManyRedirects,
    Cancelled,
    UnsupportedMode,
    Other,
}

impl fmt::Display for TransportErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = serde_json::to_value(self)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("{self:?}"));
        f.write_str(&s)
    }
}

/// A named variant of a transport: one of the impersonated transport's
/// browser profiles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TransportProfile {
    /// What a request's `profile` may say, e.g. "chrome" or "chrome_149".
    pub name: String,
    /// For an alias such as "chrome", the profile it currently stands for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias_of: Option<String>,
}

/// Sends prepared requests in one [`SendMode`].
pub trait Transport: Send + Sync + 'static {
    fn mode(&self) -> SendMode;

    /// The profiles a request's `profile` may name; empty when the transport
    /// has none.
    fn profiles(&self) -> Vec<TransportProfile> {
        Vec::new()
    }

    /// The profile used when a request names none.
    fn default_profile(&self) -> Option<String> {
        None
    }

    /// Send `request`. Implementations must stop promptly and return
    /// [`TransportErrorKind::Cancelled`] when `cancel` fires.
    fn send(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<TransportResponse, TransportError>>;

    /// [`send`](Self::send) on behalf of `caller`. `request.send` calls this.
    /// Transports that act inside the user's own session (the in-page
    /// transport, ARCHITECTURE.md §8c) override it to audit the caller and
    /// apply per-caller rules; the default ignores the caller.
    fn send_as(
        &self,
        request: PreparedRequest,
        caller: Caller,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<TransportResponse, TransportError>> {
        let _ = caller;
        self.send(request, cancel)
    }

    /// Checks the way to `request.url` step by step (proxy, DNS, TCP, TLS,
    /// HTTP) with `request.network`, explaining failures (`network.diagnose`,
    /// `dispatch doctor`). An empty URL checks only the configuration.
    /// Only the direct transport implements it.
    fn diagnose(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<Diagnosis, TransportError>> {
        let _ = (request, cancel);
        let mode = self.mode();
        Box::pin(async move {
            Err(TransportError::new(
                TransportErrorKind::UnsupportedMode,
                format!("the {mode:?} transport has no diagnosis"),
            ))
        })
    }
}

/// Registry service: the installed transports, by mode.
#[derive(Default)]
pub struct Transports {
    by_mode: RwLock<HashMap<SendMode, Arc<dyn Transport>>>,
    /// Why a mode has no transport in this build (a cargo feature left out),
    /// so a send in that mode fails with something actionable.
    unavailable: RwLock<HashMap<SendMode, String>>,
}

impl fmt::Debug for Transports {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let modes: Vec<SendMode> = self
            .by_mode
            .read()
            .map(|m| m.keys().copied().collect())
            .unwrap_or_default();
        f.debug_struct("Transports").field("modes", &modes).finish()
    }
}

impl Transports {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install (or replace) the transport for its mode.
    pub fn install(&self, transport: Arc<dyn Transport>) {
        if let Ok(mut map) = self.by_mode.write() {
            map.insert(transport.mode(), transport);
        }
    }

    /// Records why `mode` has no transport in this build (e.g. a cargo
    /// feature left out); [`get`](Self::get) reports it. An installed
    /// transport still wins.
    pub fn set_unavailable(&self, mode: SendMode, reason: impl Into<String>) {
        if let Ok(mut map) = self.unavailable.write() {
            map.insert(mode, reason.into());
        }
    }

    /// The installed transports, in mode order.
    pub fn list(&self) -> Vec<Arc<dyn Transport>> {
        let mut list: Vec<(SendMode, Arc<dyn Transport>)> = self
            .by_mode
            .read()
            .map(|m| m.iter().map(|(k, v)| (*k, Arc::clone(v))).collect())
            .unwrap_or_default();
        list.sort_by_key(|(mode, _)| *mode as u8);
        list.into_iter().map(|(_, t)| t).collect()
    }

    pub fn get(&self, mode: SendMode) -> Result<Arc<dyn Transport>, TransportError> {
        self.by_mode
            .read()
            .ok()
            .and_then(|m| m.get(&mode).cloned())
            .ok_or_else(|| {
                let reason = self
                    .unavailable
                    .read()
                    .ok()
                    .and_then(|m| m.get(&mode).cloned());
                TransportError::new(
                    TransportErrorKind::UnsupportedMode,
                    reason.unwrap_or_else(|| format!("no transport installed for mode {mode:?}")),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_redact_hide_secrets() {
        let req = PreparedRequest {
            method: Method::get(),
            url: "https://api.example.com/?key=s3cret".into(),
            headers: vec![Header {
                name: "Authorization".into(),
                value: "Bearer s3cret".into(),
            }],
            body: PreparedBody::None,
            timeout_ms: None,
            follow_redirects: true,
            trace: false,
            mode: SendMode::Direct,
            profile: None,
            secret_values: vec!["s3cret".into()],
            redirect_guard: None,
            network: Default::default(),
        };
        let dbg = format!("{req:?}");
        assert!(!dbg.contains("s3cret"), "{dbg}");
        assert_eq!(req.redact("Bearer s3cret"), "Bearer ••••".to_string());
    }

    #[test]
    fn missing_transport_is_unsupported_mode() {
        let t = Transports::new();
        let err = t.get(SendMode::InPage).err().map(|e| e.kind);
        assert_eq!(err, Some(TransportErrorKind::UnsupportedMode));
    }

    #[test]
    fn unavailable_mode_says_why() {
        let t = Transports::new();
        t.set_unavailable(SendMode::Impersonated, "built without it");
        let err = t.get(SendMode::Impersonated).err();
        assert_eq!(
            err.map(|e| (e.kind, e.message)),
            Some((
                TransportErrorKind::UnsupportedMode,
                "built without it".into()
            ))
        );
    }
}
