//! What every transport of this crate shares: the redirect loop, timeouts,
//! the body cap, timing, cancellation and secret masking. A transport only
//! supplies an [`Engine`] that sends one hop.
//!
//! # Redirects
//!
//! Clients' automatic redirects are disabled and redirects are followed here,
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
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use dispatcher_core::action::CancellationToken;
use dispatcher_core::transport::{
    Header, PreparedBody, PreparedRequest, RedirectHop, Timing, TransportError, TransportErrorKind,
    TransportResponse,
};
use futures::future::{BoxFuture, Either};
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Method, StatusCode, Version};
use url::Url;

/// Most redirects followed before failing with `TooManyRedirects`.
pub const MAX_REDIRECTS: usize = 10;

/// Default response body cap: 512 MiB.
pub const DEFAULT_MAX_BODY_BYTES: u64 = 512 * 1024 * 1024;

/// One request on the wire: a single hop of a send.
#[derive(Debug)]
pub(crate) struct Hop<'a> {
    pub method: &'a Method,
    pub url: &'a Url,
    pub headers: &'a HeaderMap,
    pub body: Option<&'a Bytes>,
    /// What is left of the send's `timeout_ms`.
    pub timeout: Option<Duration>,
}

/// A hop's response, before its body is read.
pub(crate) trait HopResponse: Send + 'static {
    fn status(&self) -> StatusCode;
    fn version(&self) -> Version;
    fn headers(&self) -> &HeaderMap;
    fn url(&self) -> String;
    fn remote_addr(&self) -> Option<SocketAddr>;
    /// The length announced by the server, when the body is not decoded on
    /// the fly.
    fn content_length(&self) -> Option<u64>;
    /// The (decoded) body.
    fn into_chunks(self) -> BoxStream<'static, Result<Bytes, TransportError>>;
    /// The hop's connection phases, when it opened and timed its own
    /// connection (the trace path).
    fn phases(&self) -> Option<Phases> {
        None
    }
}

/// When a traced hop's connection phases ended. The engine turns them into
/// back-to-back durations, so the phases cover the whole send.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Phases {
    /// When the hop started (before DNS).
    pub started: Instant,
    /// DNS done.
    pub resolved: Instant,
    /// TCP connected.
    pub connected: Instant,
    /// TLS handshake done; `None` for plain HTTP.
    pub secured: Option<Instant>,
}

/// An HTTP client that sends one hop with redirects off.
pub(crate) trait Engine: Send + Sync + 'static {
    type Response: HopResponse;

    fn send_hop(
        &self,
        hop: Hop<'_>,
    ) -> impl Future<Output = Result<Self::Response, TransportError>> + Send;
}

/// Races `work` against `cancel` and masks `request`'s secret values in the
/// error message (client errors name the URL, which may hold secrets).
pub(crate) fn guarded(
    request: &PreparedRequest,
    cancel: CancellationToken,
    work: BoxFuture<'static, Result<TransportResponse, TransportError>>,
) -> BoxFuture<'static, Result<TransportResponse, TransportError>> {
    let secrets = request.secret_values.clone();
    async move {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let cancelled_fut = Box::pin(cancel.cancelled());
        // Dropping `work` aborts the in-flight request or body read.
        let result = match futures::future::select(work, cancelled_fut).await {
            Either::Left((result, _)) => result,
            Either::Right(((), _)) => Err(cancelled()),
        };
        result.map_err(|mut e| {
            // Raw and encoded: client errors quote the percent-encoded URL.
            e.message = dispatcher_core::mask::redact_message(&secrets, &e.message);
            e
        })
    }
    .boxed()
}

/// Sends `request` through `engine`, following redirects by hand.
/// `user_agent` is added when the request has no `User-Agent`; `None` leaves
/// it to the engine (an impersonated browser brings its own).
pub(crate) async fn execute<E: Engine>(
    engine: &E,
    request: PreparedRequest,
    user_agent: Option<&HeaderValue>,
    max_body_bytes: u64,
) -> Result<TransportResponse, TransportError> {
    let mut method = Method::from_bytes(request.method.as_str().as_bytes())
        .map_err(|e| invalid(format!("invalid method {}: {e}", request.method)))?;
    let mut url = Url::parse(&request.url).map_err(|e| {
        invalid(format!(
            "invalid URL {:?}: {e}",
            request.redact(&request.url)
        ))
    })?;
    check_scheme(&url)?;
    let mut headers = build_headers(&request, user_agent)?;
    let secrets = request.secret_values.clone();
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
        let timeout = deadline.map(remaining).transpose()?;
        let send = engine.send_hop(Hop {
            method: &method,
            url: &url,
            headers: &headers,
            body: body.as_ref(),
            timeout,
        });
        // The engine's timeout covers the hop and, for the last one, the
        // body read.
        let response = send.await?;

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

        // A redirect to another host is a new destination: the approval
        // policy decides whether it may be followed (agents and MCP
        // clients); if not, the redirect response is returned as is.
        if let Some(guard) = &request.redirect_guard
            && url.host_str() != next.host_str()
        {
            let next_method = if matches!(
                status,
                StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND | StatusCode::SEE_OTHER
            ) && method != Method::HEAD
            {
                Method::GET
            } else {
                method.clone()
            };
            if guard.check(next_method.as_str(), next.as_str()).is_err() {
                break response;
            }
        }

        // A 307/308 re-sends the body; one carrying a secret doesn't go to
        // another origin: stop here and return the redirect.
        let keeps_body = !matches!(
            status,
            StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND | StatusCode::SEE_OTHER
        );
        if keeps_body
            && !same_origin(&url, &next)
            && body
                .as_ref()
                .is_some_and(|b| carries_secret(&secrets, b.as_ref()))
        {
            break response;
        }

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
            // Any other header carrying a secret stays with its origin too.
            let leaking: Vec<_> = headers
                .iter()
                .filter(|(_, value)| carries_secret(&secrets, value.as_bytes()))
                .map(|(name, _)| name.clone())
                .collect();
            for name in leaking {
                headers.remove(name);
            }
        }
        url = next;
    };

    let headers_at = Instant::now();
    let phases = response.phases();
    let status = response.status().as_u16();
    let http_version = version_str(response.version());
    let final_url = response.url();
    let remote_addr = response.remote_addr().map(|a| a.to_string());
    let response_headers = response
        .headers()
        .iter()
        .map(|(name, value)| Header {
            name: name.as_str().to_owned(),
            value: String::from_utf8_lossy(value.as_bytes()).into_owned(),
        })
        .collect();

    let body = read_body(response, max_body_bytes).await?;
    let end = Instant::now();

    Ok(TransportResponse {
        status,
        http_version,
        url: final_url,
        headers: response_headers,
        body,
        timing: match phases {
            // A trace: each phase starts where the previous one ended, so
            // they add up to the total (ARCHITECTURE.md §6). `dns` starts at
            // the send's start when no redirect came first (the sliver of
            // hop setup before the lookup), `ttfb` where the connection
            // setup ended (the HTTP handshake and writing the request
            // included).
            Some(p) => {
                let since = |from: Instant, to: Instant| millis(to.saturating_duration_since(from));
                let connection_done = p.secured.unwrap_or(p.connected);
                let redirected = !redirects.is_empty();
                Timing {
                    total_ms: since(start, end),
                    ttfb_ms: Some(since(connection_done, headers_at)),
                    download_ms: Some(since(headers_at, end)),
                    dns_ms: Some(since(
                        if redirected { p.started } else { start },
                        p.resolved,
                    )),
                    connect_ms: Some(since(p.resolved, p.connected)),
                    tls_ms: p.secured.map(|at| since(p.connected, at)),
                    redirect_ms: redirected.then(|| since(start, p.started)),
                }
            }
            None => Timing {
                total_ms: millis(end - start),
                ttfb_ms: Some(millis(headers_at - start)),
                download_ms: Some(millis(end - headers_at)),
                ..Timing::default()
            },
        },
        redirects,
        remote_addr,
        secret_values: Vec::new(),
    })
}

pub(crate) fn cancelled() -> TransportError {
    TransportError::new(TransportErrorKind::Cancelled, "request cancelled")
}

pub(crate) fn invalid(message: impl Into<String>) -> TransportError {
    TransportError::new(TransportErrorKind::InvalidRequest, message)
}

pub(crate) fn other(message: impl Into<String>) -> TransportError {
    TransportError::new(TransportErrorKind::Other, message)
}

pub(crate) fn timed_out() -> TransportError {
    TransportError::new(TransportErrorKind::Timeout, "request timed out")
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
        Err(timed_out())
    } else {
        Ok(left)
    }
}

/// Converts the prepared headers, keeping order and duplicates, and adds
/// `user_agent` if the request has none.
///
/// `HeaderMap` groups values by name, so headers with the same name stay in
/// order relative to each other, but each name is written once, at its first
/// position.
fn build_headers(
    request: &PreparedRequest,
    user_agent: Option<&HeaderValue>,
) -> Result<HeaderMap, TransportError> {
    let mut map = HeaderMap::with_capacity(request.headers.len() + 1);
    for h in &request.headers {
        let name = HeaderName::from_bytes(h.name.as_bytes())
            .map_err(|e| invalid(format!("invalid header name {:?}: {e}", h.name)))?;
        let value = HeaderValue::from_bytes(h.value.as_bytes())
            .map_err(|e| invalid(format!("invalid value for header {}: {e}", h.name)))?;
        map.append(name, value);
    }
    if let Some(user_agent) = user_agent
        && !map.contains_key(header::USER_AGENT)
    {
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

/// Whether `bytes` contain one of `secrets`, raw or encoded.
fn carries_secret(secrets: &[String], bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    dispatcher_core::mask::redact_message(secrets, &text) != text
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

async fn read_body(response: impl HopResponse, max: u64) -> Result<Bytes, TransportError> {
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
    let mut chunks = response.into_chunks();
    let mut buf = BytesMut::new();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk?;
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

/// `e` and its causes, looking inside `io::Error`s (whose `source` skips the
/// error they wrap).
pub(crate) fn causes<'a>(
    e: &'a (dyn StdError + 'static),
) -> impl Iterator<Item = &'a (dyn StdError + 'static)> {
    std::iter::successors(Some(e), |&err: &&'a (dyn StdError + 'static)| match err
        .downcast_ref::<io::Error>()
    {
        Some(io) => io.get_ref().map(|inner| inner as &(dyn StdError + 'static)),
        None => err.source(),
    })
}

/// Whether an error message reads like a TLS failure.
pub(crate) fn mentions_tls(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("tls") || m.contains("certificate") || m.contains("handshake")
}

/// `outer: inner: innermost`, without repeating identical messages.
pub(crate) fn error_chain(e: &(dyn StdError + 'static)) -> String {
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
