//! The trace path of [`DirectTransport`](crate::DirectTransport)
//! (`settings.trace = true`, ARCHITECTURE.md §6): each hop opens a fresh
//! connection by hand so its phases can be timed.
//!
//! - DNS: `tokio::net::lookup_host` (getaddrinfo on tokio's blocking pool,
//!   like reqwest's default resolver). IP literals skip it (0 ms).
//! - TCP: the resolved addresses are tried in order (no Happy Eyeballs
//!   racing, unlike reqwest), with `TCP_NODELAY` like reqwest.
//! - TLS: tokio-rustls with the same client config reqwest builds by
//!   default: the installed (else aws-lc-rs) crypto provider, TLS 1.2 and
//!   1.3, `rustls-platform-verifier` with the same extra roots, ALPN
//!   `h2, http/1.1`.
//! - HTTP: hyper 1.x's conn handshake, HTTP/2 when ALPN picked `h2`, else
//!   HTTP/1.1, wrapped in tower-http's `Decompression` exactly like
//!   reqwest's client (same `Accept-Encoding`, same decoding). `Accept: */*`
//!   is added when missing, like reqwest.
//!
//! Redirects, the body cap, cancellation and secret masking stay the
//! shared engine's. A hop whose URL the system proxy settings (`HTTP(S)_PROXY`,
//! `NO_PROXY`, macOS/Windows system proxies: the same matcher reqwest uses)
//! send through a proxy goes through the pooled reqwest client instead, and
//! reports no phases.

use std::net::SocketAddr;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use bytes::Bytes;
use dispatcher_core::transport::{TransportError, TransportErrorKind};
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use http::header::{self, HeaderMap, HeaderValue};
use http::{Request, Response, StatusCode, Uri, Version};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body as _, Incoming};
use hyper_util::client::proxy::matcher::Matcher;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tower_http::decompression::{Decompression, DecompressionBody};
use tower_service::Service;
use url::{Host, Url};

use crate::direct::ReqwestEngine;
use crate::engine::{Engine, Hop, HopResponse, Phases, error_chain, invalid, timed_out};

/// What the trace path keeps between sends: the TLS config and the proxy
/// matcher, both built once on the first traced send.
pub(crate) struct Tracer {
    tls: tokio_rustls::TlsConnector,
    proxies: Matcher,
}

impl std::fmt::Debug for Tracer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tracer").finish_non_exhaustive()
    }
}

impl Tracer {
    /// Builds the TLS config as reqwest does by default, trusting
    /// `extra_roots` (DER) on top of the platform's roots.
    pub(crate) fn new(extra_roots: &[Vec<u8>]) -> Result<Self, String> {
        let provider = rustls::crypto::CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
        let verifier = if extra_roots.is_empty() {
            rustls_platform_verifier::Verifier::new(provider.clone())
        } else {
            let roots = extra_roots
                .iter()
                .map(|der| CertificateDer::from(der.clone()));
            rustls_platform_verifier::Verifier::new_with_extra_roots(roots, provider.clone())
        }
        .map_err(|e| format!("cannot set up certificate verification: {e}"))?;
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("cannot set up TLS: {e}"))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Self {
            tls: tokio_rustls::TlsConnector::from(Arc::new(config)),
            proxies: Matcher::from_system(),
        })
    }
}

/// One hop on a fresh, timed connection; a proxied hop falls back to the
/// pooled reqwest client.
pub(crate) struct TraceEngine {
    pub tracer: Arc<Tracer>,
    pub direct: ReqwestEngine,
}

impl Engine for TraceEngine {
    type Response = TraceResponse;

    async fn send_hop(&self, hop: Hop<'_>) -> Result<TraceResponse, TransportError> {
        let uri: Uri = hop
            .url
            .as_str()
            .parse()
            .map_err(|e| invalid(format!("invalid URL: {e}")))?;
        if self.tracer.proxies.intercept(&uri).is_some() {
            return self.direct.send_hop(hop).await.map(TraceResponse::Direct);
        }
        let deadline = hop.timeout.map(|t| tokio::time::Instant::now() + t);
        let traced = traced_hop(&self.tracer, &hop, uri, deadline);
        let traced = match deadline {
            Some(at) => tokio::time::timeout_at(at, traced)
                .await
                .map_err(|_| timed_out())??,
            None => traced.await?,
        };
        Ok(TraceResponse::Traced(Box::new(traced)))
    }
}

/// A traced hop's response, or a proxied hop's.
pub(crate) enum TraceResponse {
    Traced(Box<Traced>),
    Direct(reqwest::Response),
}

pub(crate) struct Traced {
    response: Response<DecompressionBody<Incoming>>,
    url: String,
    remote_addr: SocketAddr,
    phases: Phases,
    deadline: Option<tokio::time::Instant>,
    /// Drives the connection; aborted when the response (or its body
    /// stream) is dropped, so cancelling closes the socket.
    connection: AbortOnDrop,
}

impl HopResponse for TraceResponse {
    fn status(&self) -> StatusCode {
        match self {
            Self::Traced(t) => t.response.status(),
            Self::Direct(r) => r.status(),
        }
    }

    fn version(&self) -> Version {
        match self {
            Self::Traced(t) => t.response.version(),
            Self::Direct(r) => r.version(),
        }
    }

    fn headers(&self) -> &HeaderMap {
        match self {
            Self::Traced(t) => t.response.headers(),
            Self::Direct(r) => r.headers(),
        }
    }

    fn url(&self) -> String {
        match self {
            Self::Traced(t) => t.url.clone(),
            Self::Direct(r) => HopResponse::url(r),
        }
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        match self {
            Self::Traced(t) => Some(t.remote_addr),
            Self::Direct(r) => r.remote_addr(),
        }
    }

    fn content_length(&self) -> Option<u64> {
        match self {
            // Like reqwest: the body's exact size (none for decoded bodies,
            // 0 for HEAD), not the raw header.
            Self::Traced(t) => t.response.body().size_hint().exact(),
            Self::Direct(r) => r.content_length(),
        }
    }

    fn phases(&self) -> Option<Phases> {
        match self {
            Self::Traced(t) => Some(t.phases),
            Self::Direct(_) => None,
        }
    }

    fn into_chunks(self) -> BoxStream<'static, Result<Bytes, TransportError>> {
        match self {
            Self::Direct(r) => r.into_chunks(),
            Self::Traced(t) => {
                let Traced {
                    response,
                    deadline,
                    connection,
                    ..
                } = *t;
                let state = (response.into_body(), deadline, connection);
                futures::stream::unfold(Some(state), |state| async move {
                    let (mut body, deadline, connection) = state?;
                    loop {
                        let frame = match deadline {
                            Some(at) => match tokio::time::timeout_at(at, body.frame()).await {
                                Ok(frame) => frame,
                                Err(_) => return Some((Err(timed_out()), None)),
                            },
                            None => body.frame().await,
                        };
                        match frame {
                            None => return None,
                            Some(Err(e)) => {
                                let message =
                                    format!("error decoding response body: {}", error_chain(&*e));
                                return Some((
                                    Err(TransportError::new(TransportErrorKind::Other, message)),
                                    None,
                                ));
                            }
                            Some(Ok(frame)) => {
                                if let Ok(data) = frame.into_data() {
                                    return Some((Ok(data), Some((body, deadline, connection))));
                                }
                                // Trailers: skipped.
                            }
                        }
                    }
                })
                .boxed()
            }
        }
    }
}

/// Aborts a spawned task when dropped.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn traced_hop(
    tracer: &Tracer,
    hop: &Hop<'_>,
    uri: Uri,
    deadline: Option<tokio::time::Instant>,
) -> Result<Traced, TransportError> {
    let url = hop.url;
    let started = Instant::now();
    let https = url.scheme() == "https";
    let port = url
        .port_or_known_default()
        .unwrap_or(if https { 443 } else { 80 });

    // DNS.
    let addrs: Vec<SocketAddr> = match url.host() {
        Some(Host::Ipv4(ip)) => vec![SocketAddr::new(ip.into(), port)],
        Some(Host::Ipv6(ip)) => vec![SocketAddr::new(ip.into(), port)],
        Some(Host::Domain(domain)) => tokio::net::lookup_host((domain, port))
            .await
            .map_err(|e| hop_error(TransportErrorKind::Dns, url, "dns error", &e))?
            .collect(),
        None => return Err(invalid("URL has no host")),
    };
    if addrs.is_empty() {
        return Err(TransportError::new(
            TransportErrorKind::Dns,
            format!("error sending request for url ({url}): dns error: no addresses found"),
        ));
    }
    let resolved = Instant::now();

    // TCP: each address in turn; the last error is reported.
    let mut stream = None;
    let mut last_error = None;
    for addr in &addrs {
        match TcpStream::connect(addr).await {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_error = Some(e),
        }
    }
    let Some(stream) = stream else {
        let e = last_error.unwrap_or_else(|| std::io::Error::other("no address to connect to"));
        return Err(hop_error(
            TransportErrorKind::Connect,
            url,
            "tcp connect error",
            &e,
        ));
    };
    let _ = stream.set_nodelay(true);
    let remote_addr = stream.peer_addr().unwrap_or_else(|_| {
        addrs
            .first()
            .copied()
            .unwrap_or(SocketAddr::from(([0; 4], port)))
    });
    let connected = Instant::now();

    // TLS, then the HTTP handshake on whatever ALPN picked.
    let (sender, connection, tls) = if https {
        let name = match url.host() {
            Some(Host::Domain(d)) => ServerName::try_from(d.to_owned()),
            Some(Host::Ipv4(ip)) => Ok(ServerName::from(std::net::IpAddr::from(ip))),
            Some(Host::Ipv6(ip)) => Ok(ServerName::from(std::net::IpAddr::from(ip))),
            None => return Err(invalid("URL has no host")),
        }
        .map_err(|e| invalid(format!("invalid TLS server name: {e}")))?;
        let tls = tracer
            .tls
            .connect(name, stream)
            .await
            .map_err(|e| hop_error(TransportErrorKind::Tls, url, "tls handshake error", &e))?;
        let h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
        let handshaken = Instant::now();
        let (sender, connection) = handshake(tls, h2, url).await?;
        (sender, connection, Some(handshaken - connected))
    } else {
        let (sender, connection) = handshake(stream, false, url).await?;
        (sender, connection, None)
    };
    let ready = Instant::now();

    let request = build_request(hop, uri, sender.is_h2())?;
    let mut service = Decompression::new(sender);
    futures::future::poll_fn(|cx| service.poll_ready(cx))
        .await
        .map_err(|e| send_error(url, &e))?;
    let response = service
        .call(request)
        .await
        .map_err(|e| send_error(url, &e))?;

    Ok(Traced {
        response,
        url: url.to_string(),
        remote_addr,
        phases: Phases {
            started,
            dns: resolved - started,
            connect: connected - resolved,
            tls,
            ready,
        },
        deadline,
        connection,
    })
}

/// The request as hyper's client would send it: origin-form with a `Host`
/// header over HTTP/1.1, absolute-form (`:authority`) over HTTP/2.
fn build_request(
    hop: &Hop<'_>,
    uri: Uri,
    h2: bool,
) -> Result<Request<Full<Bytes>>, TransportError> {
    let mut headers = hop.headers.clone();
    if !headers.contains_key(header::ACCEPT) {
        headers.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
    }
    let (uri, version) = if h2 {
        (uri, Version::HTTP_2)
    } else {
        if !headers.contains_key(header::HOST) {
            let host = match hop.url.port() {
                Some(port) => format!("{}:{port}", hop.url.host_str().unwrap_or_default()),
                None => hop.url.host_str().unwrap_or_default().to_owned(),
            };
            let value = HeaderValue::from_str(&host)
                .map_err(|e| invalid(format!("invalid Host header: {e}")))?;
            headers.insert(header::HOST, value);
        }
        let origin_form: Uri = uri
            .path_and_query()
            .map_or("/", |pq| pq.as_str())
            .parse()
            .map_err(|e| invalid(format!("invalid URL path: {e}")))?;
        (origin_form, Version::HTTP_11)
    };
    let mut request = Request::new(Full::new(hop.body.cloned().unwrap_or_default()));
    *request.method_mut() = hop.method.clone();
    *request.uri_mut() = uri;
    *request.version_mut() = version;
    *request.headers_mut() = headers;
    Ok(request)
}

/// hyper's two `SendRequest`s as one tower service, for tower-http's
/// `Decompression`.
enum Sender {
    H1(hyper::client::conn::http1::SendRequest<Full<Bytes>>),
    H2(hyper::client::conn::http2::SendRequest<Full<Bytes>>),
}

impl Sender {
    fn is_h2(&self) -> bool {
        matches!(self, Self::H2(_))
    }
}

impl Service<Request<Full<Bytes>>> for Sender {
    type Response = Response<Incoming>;
    type Error = hyper::Error;
    type Future = BoxFuture<'static, Result<Response<Incoming>, hyper::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), hyper::Error>> {
        match self {
            Self::H1(s) => s.poll_ready(cx),
            Self::H2(s) => s.poll_ready(cx),
        }
    }

    fn call(&mut self, request: Request<Full<Bytes>>) -> Self::Future {
        match self {
            Self::H1(s) => s.send_request(request).boxed(),
            Self::H2(s) => s.send_request(request).boxed(),
        }
    }
}

async fn handshake<I>(io: I, h2: bool, url: &Url) -> Result<(Sender, AbortOnDrop), TransportError>
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(io);
    if h2 {
        let (sender, connection) = hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
            .await
            .map_err(|e| send_error(url, &e))?;
        let task = tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok((Sender::H2(sender), AbortOnDrop(task)))
    } else {
        let (sender, connection) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| send_error(url, &e))?;
        let task = tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok((Sender::H1(sender), AbortOnDrop(task)))
    }
}

/// `error sending request for url (URL): WHAT: cause: ...`, like reqwest's
/// messages (the engine masks secrets in the URL).
fn hop_error(
    kind: TransportErrorKind,
    url: &Url,
    what: &str,
    e: &(dyn std::error::Error + 'static),
) -> TransportError {
    TransportError::new(
        kind,
        format!(
            "error sending request for url ({url}): {what}: {}",
            error_chain(e)
        ),
    )
}

fn send_error(url: &Url, e: &(dyn std::error::Error + 'static)) -> TransportError {
    hop_error(TransportErrorKind::Other, url, "connection error", e)
}
