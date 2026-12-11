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

/// One header or form field after interpolation. Order and duplicates are kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Header {
    pub name: String,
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
    pub mode: SendMode,
    /// Secret values that went into this request. Anything shown to a user,
    /// log or agent must mask them; see [`PreparedRequest::redact`].
    pub secret_values: Vec<String>,
}

impl PreparedRequest {
    /// Replace every secret value occurring in `text` with `••••`.
    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for secret in self.secret_values.iter().filter(|s| !s.is_empty()) {
            out = out.replace(secret.as_str(), "••••");
        }
        out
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

/// Phase timings in milliseconds. M1 transports fill `total`, `ttfb` and
/// `download`; `dns`, `connect` and `tls` are for the later trace path.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Timing {
    pub total_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttfb_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_ms: Option<f64>,
}

/// One redirect that was followed on the way to the final response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RedirectHop {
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

/// Sends prepared requests in one [`SendMode`].
pub trait Transport: Send + Sync + 'static {
    fn mode(&self) -> SendMode;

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
}

/// Registry service: the installed transports, by mode.
#[derive(Default)]
pub struct Transports {
    by_mode: RwLock<HashMap<SendMode, Arc<dyn Transport>>>,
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

    pub fn get(&self, mode: SendMode) -> Result<Arc<dyn Transport>, TransportError> {
        self.by_mode
            .read()
            .ok()
            .and_then(|m| m.get(&mode).cloned())
            .ok_or_else(|| {
                TransportError::new(
                    TransportErrorKind::UnsupportedMode,
                    format!("no transport installed for mode {mode:?}"),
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
            mode: SendMode::Direct,
            secret_values: vec!["s3cret".into()],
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
}
