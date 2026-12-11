//! [`DirectTransport`]: plain HTTP(S) requests from Dispatcher, on reqwest.
//!
//! # Redirects
//!
//! reqwest's automatic redirects are disabled and redirects are followed here,
//! one hop at a time, up to [`MAX_REDIRECTS`]. That gives exact per-request hop
//! data without sharing state between concurrent sends, and lets
//! `follow_redirects: false` reuse the same pooled client. The rules match
//! reqwest's and browsers':
//!
//! - 301, 302 and 303 switch to `GET` (`HEAD` stays `HEAD`) and drop the body
//!   and its `Content-Type`/`Content-Length`/`Content-Encoding`/`Transfer-Encoding`.
//! - 307 and 308 keep the method and body.
//! - On a cross-origin hop (scheme, host or port differ), `Authorization`,
//!   `Proxy-Authorization`, `Cookie`, `Cookie2` and `WWW-Authenticate` are
//!   removed.
//! - A redirect status without a `Location` header is returned as the final
//!   response. Other 3xx statuses (300, 304, ...) are never followed.
//!
//! # Timeouts
//!
//! `timeout_ms` bounds the whole send: every hop plus reading the final body.

use std::error::Error as StdError;
use std::io;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use dispatcher_core::action::CancellationToken;
use dispatcher_core::model::SendMode;
use dispatcher_core::transport::{
    Header, PreparedBody, PreparedRequest, RedirectHop, Timing, Transport, TransportError,
    TransportErrorKind, TransportResponse,
};
use futures::FutureExt;
use futures::future::{BoxFuture, Either};
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, StatusCode, Url, Version};

/// Most redirects followed before failing with `TooManyRedirects`.
pub const MAX_REDIRECTS: usize = 10;

/// Default response body cap: 512 MiB.
pub const DEFAULT_MAX_BODY_BYTES: u64 = 512 * 1024 * 1024;

/// The `User-Agent` sent when the request has none: `dispatcher/<version>`.
pub const DEFAULT_USER_AGENT: &str = concat!("dispatcher/", env!("CARGO_PKG_VERSION"));

/// Settings for [`DirectTransport`].
#[derive(Debug, Clone)]
pub struct DirectConfig {
    /// `User-Agent` used when the request doesn't set one. `None` means
    /// [`DEFAULT_USER_AGENT`].
    pub user_agent: Option<String>,
    /// Largest decoded response body accepted, in bytes.
    pub max_body_bytes: u64,
}

impl Default for DirectConfig {
    fn default() -> Self {
        Self {
            user_agent: None,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }
}

/// Sends [`SendMode::Direct`] requests with a pooled reqwest client.
///
/// Cloning is cheap and shares the connection pool.
#[derive(Debug, Clone)]
pub struct DirectTransport {
    /// `Err` holds the message of a client build failure, reported on send.
    client: Result<reqwest::Client, String>,
    user_agent: HeaderValue,
    max_body_bytes: u64,
}

impl Default for DirectTransport {
    fn default() -> Self {
        Self::new(DirectConfig::default())
    }
}

impl DirectTransport {
    /// Builds the transport. If the HTTP client can't be built (for example
    /// the TLS backend fails to initialize), every send returns that error;
    /// use [`try_new`](Self::try_new) to find out up front.
    pub fn new(config: DirectConfig) -> Self {
        let client = build_client().map_err(|e| format!("cannot build HTTP client: {e}"));
        let user_agent = config
            .user_agent
            .as_deref()
            .and_then(|ua| HeaderValue::from_str(ua).ok())
            .unwrap_or_else(|| HeaderValue::from_static(DEFAULT_USER_AGENT));
        Self {
            client,
            user_agent,
            max_body_bytes: config.max_body_bytes,
        }
    }

    /// Like [`new`](Self::new), but fails if the client can't be built or the
    /// configured user agent isn't a valid header value.
    pub fn try_new(config: DirectConfig) -> Result<Self, TransportError> {
        if let Some(ua) = &config.user_agent {
            HeaderValue::from_str(ua).map_err(|e| {
                TransportError::new(
                    TransportErrorKind::InvalidRequest,
                    format!("invalid user agent: {e}"),
                )
            })?;
        }
        let transport = Self::new(config);
        if let Err(message) = &transport.client {
            return Err(TransportError::new(
                TransportErrorKind::Other,
                message.clone(),
            ));
        }
        Ok(transport)
    }
}

fn build_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        // Redirects are followed by `execute` so hops are recorded per request.
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

impl Transport for DirectTransport {
    fn mode(&self) -> SendMode {
        SendMode::Direct
    }

    fn send(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<TransportResponse, TransportError>> {
        let this = self.clone();
        let secrets: Vec<String> = request
            .secret_values
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        async move {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            let work = this.execute(request).boxed();
            let cancelled_fut = Box::pin(cancel.cancelled());
            // Dropping `work` aborts the in-flight request or body read.
            let result = match futures::future::select(work, cancelled_fut).await {
                Either::Left((result, _)) => result,
                Either::Right(((), _)) => Err(cancelled()),
            };
            // reqwest error messages include the URL, which may hold secrets.
            result.map_err(|mut e| {
                for secret in &secrets {
                    e.message = e.message.replace(secret.as_str(), "••••");
                }
                e
            })
        }
        .boxed()
    }
}

fn cancelled() -> TransportError {
    TransportError::new(TransportErrorKind::Cancelled, "request cancelled")
}

fn invalid(message: impl Into<String>) -> TransportError {
    TransportError::new(TransportErrorKind::InvalidRequest, message)
}

impl DirectTransport {
    async fn execute(self, request: PreparedRequest) -> Result<TransportResponse, TransportError> {
        let client = self
            .client
            .as_ref()
            .map_err(|m| TransportError::new(TransportErrorKind::Other, m.clone()))?;

        let mut method = Method::from_bytes(request.method.as_str().as_bytes())
            .map_err(|e| invalid(format!("invalid method {}: {e}", request.method)))?;
        let mut url = Url::parse(&request.url).map_err(|e| {
            invalid(format!(
                "invalid URL {:?}: {e}",
                request.redact(&request.url)
            ))
        })?;
        check_scheme(&url)?;
        let mut headers = build_headers(&request, &self.user_agent)?;
        let mut body = match request.body {
            PreparedBody::None => None,
            PreparedBody::Bytes(b) => Some(b),
        };

        let start = Instant::now();
        let deadline = request
            .timeout_ms
            .map(|ms| start + Duration::from_millis(ms));
        let mut redirects = Vec::new();

        let response = loop {
            let mut builder = client
                .request(method.clone(), url.clone())
                .headers(headers.clone());
            if let Some(b) = &body {
                builder = builder.body(b.clone());
            }
            if let Some(deadline) = deadline {
                builder = builder.timeout(remaining(deadline)?);
            }
            let response = builder.send().await.map_err(|e| map_error(&e))?;

            let status = response.status();
            if !request.follow_redirects || !is_followed_redirect(status) {
                break response;
            }
            let Some(location) = response.headers().get(header::LOCATION) else {
                break response;
            };
            let location = std::str::from_utf8(location.as_bytes())
                .map_err(|_| other("redirect Location header is not valid UTF-8"))?;
            let next = url
                .join(location)
                .map_err(|e| other(format!("invalid redirect Location {location:?}: {e}")))?;
            check_scheme(&next)?;

            if redirects.len() >= MAX_REDIRECTS {
                return Err(TransportError::new(
                    TransportErrorKind::TooManyRedirects,
                    format!("stopped after {MAX_REDIRECTS} redirects"),
                ));
            }
            redirects.push(RedirectHop {
                status: status.as_u16(),
                url: url.to_string(),
                location: next.to_string(),
            });

            if matches!(
                status,
                StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND | StatusCode::SEE_OTHER
            ) {
                if method != Method::HEAD {
                    method = Method::GET;
                }
                body = None;
                for name in [
                    header::CONTENT_TYPE,
                    header::CONTENT_LENGTH,
                    header::CONTENT_ENCODING,
                    header::TRANSFER_ENCODING,
                ] {
                    headers.remove(name);
                }
            }
            if !same_origin(&url, &next) {
                for name in [
                    header::AUTHORIZATION,
                    header::PROXY_AUTHORIZATION,
                    header::COOKIE,
                    header::WWW_AUTHENTICATE,
                ] {
                    headers.remove(name);
                }
                headers.remove("cookie2");
            }
            url = next;
        };

        let headers_at = Instant::now();
        let status = response.status().as_u16();
        let http_version = version_str(response.version());
        let final_url = response.url().to_string();
        let remote_addr = response.remote_addr().map(|a| a.to_string());
        let response_headers = response
            .headers()
            .iter()
            .map(|(name, value)| Header {
                name: name.as_str().to_owned(),
                value: String::from_utf8_lossy(value.as_bytes()).into_owned(),
            })
            .collect();

        let body = read_body(response, self.max_body_bytes).await?;
        let end = Instant::now();

        Ok(TransportResponse {
            status,
            http_version,
            url: final_url,
            headers: response_headers,
            body,
            timing: Timing {
                total_ms: millis(end - start),
                ttfb_ms: Some(millis(headers_at - start)),
                download_ms: Some(millis(end - headers_at)),
                ..Timing::default()
            },
            redirects,
            remote_addr,
        })
    }
}

fn other(message: impl Into<String>) -> TransportError {
    TransportError::new(TransportErrorKind::Other, message)
}

fn check_scheme(url: &Url) -> Result<(), TransportError> {
    match url.scheme() {
        "http" | "https" => Ok(()),
        s => Err(invalid(format!("unsupported URL scheme {s:?}"))),
    }
}

fn remaining(deadline: Instant) -> Result<Duration, TransportError> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(TransportError::new(
            TransportErrorKind::Timeout,
            "request timed out",
        ))
    } else {
        Ok(left)
    }
}

/// Converts the prepared headers, keeping order and duplicates, and adds the
/// default `User-Agent` if the request has none.
///
/// `HeaderMap` groups values by name, so headers with the same name stay in
/// order relative to each other, but each name is written once, at its first
/// position.
fn build_headers(
    request: &PreparedRequest,
    user_agent: &HeaderValue,
) -> Result<HeaderMap, TransportError> {
    let mut map = HeaderMap::with_capacity(request.headers.len() + 1);
    for h in &request.headers {
        let name = HeaderName::from_bytes(h.name.as_bytes())
            .map_err(|e| invalid(format!("invalid header name {:?}: {e}", h.name)))?;
        let value = HeaderValue::from_bytes(h.value.as_bytes())
            .map_err(|e| invalid(format!("invalid value for header {}: {e}", h.name)))?;
        map.append(name, value);
    }
    if !map.contains_key(header::USER_AGENT) {
        map.insert(header::USER_AGENT, user_agent.clone());
    }
    Ok(map)
}

fn is_followed_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

async fn read_body(mut response: reqwest::Response, max: u64) -> Result<Bytes, TransportError> {
    let too_large = || {
        other(format!(
            "response body exceeds the {max}-byte limit; stopped reading"
        ))
    };
    // `content_length` is `None` for compressed bodies, which are decoded on
    // the fly, so the running total below is the real check.
    if response.content_length().is_some_and(|len| len > max) {
        return Err(too_large());
    }
    let mut buf = BytesMut::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| map_error(&e))? {
        if (buf.len() + chunk.len()) as u64 > max {
            return Err(too_large());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf.freeze())
}

fn version_str(version: Version) -> String {
    match version {
        Version::HTTP_09 => "HTTP/0.9".into(),
        Version::HTTP_10 => "HTTP/1.0".into(),
        Version::HTTP_11 => "HTTP/1.1".into(),
        Version::HTTP_2 => "HTTP/2".into(),
        Version::HTTP_3 => "HTTP/3".into(),
        other => format!("{other:?}"),
    }
}

fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Maps a reqwest error to a transport error kind. Order matters: a TLS or
/// DNS failure is also a connect error, and a timeout can wrap anything.
fn map_error(e: &reqwest::Error) -> TransportError {
    let kind = if e.is_timeout() {
        TransportErrorKind::Timeout
    } else if e.is_builder() {
        TransportErrorKind::InvalidRequest
    } else if e.is_dns() {
        TransportErrorKind::Dns
    } else if is_tls(e) {
        TransportErrorKind::Tls
    } else if e.is_connect() {
        TransportErrorKind::Connect
    } else if e.is_redirect() {
        TransportErrorKind::TooManyRedirects
    } else {
        TransportErrorKind::Other
    };
    TransportError::new(kind, error_chain(e))
}

/// Whether a TLS failure is in the source chain.
///
/// tokio-rustls reports handshake failures as an `io::Error` wrapping a
/// `rustls::Error`, which reqwest wraps in another `io::Error`.
/// `io::Error::source` skips the wrapped error, so [`causes`] descends with
/// `get_ref`. As a fallback (other TLS stacks, future wrappers), the innermost
/// message is matched against "tls", "certificate" and "handshake"; outer
/// messages are skipped because reqwest's name the URL.
fn is_tls(e: &reqwest::Error) -> bool {
    let mut innermost = None;
    for err in causes(e).skip(1) {
        if err.is::<rustls::Error>() {
            return true;
        }
        innermost = Some(err);
    }
    innermost.is_some_and(|err| mentions_tls(&err.to_string()))
}

/// `e` and its causes, looking inside `io::Error`s.
fn causes<'a>(
    e: &'a (dyn StdError + 'static),
) -> impl Iterator<Item = &'a (dyn StdError + 'static)> {
    std::iter::successors(Some(e), |&err: &&'a (dyn StdError + 'static)| match err
        .downcast_ref::<io::Error>()
    {
        Some(io) => io.get_ref().map(|inner| inner as &(dyn StdError + 'static)),
        None => err.source(),
    })
}

fn mentions_tls(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("tls") || m.contains("certificate") || m.contains("handshake")
}

/// `outer: inner: innermost`, without repeating identical messages.
fn error_chain(e: &reqwest::Error) -> String {
    let mut parts: Vec<String> = vec![e.to_string()];
    let mut source = e.source();
    while let Some(err) = source {
        let s = err.to_string();
        if parts.last() != Some(&s) {
            parts.push(s);
        }
        source = err.source();
    }
    parts.join(": ")
}
