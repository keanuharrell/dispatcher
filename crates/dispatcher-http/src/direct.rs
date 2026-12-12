//! [`DirectTransport`]: plain HTTP(S) requests from Dispatcher, on reqwest.
//!
//! Redirects, timeouts, the body cap and timing are the shared
//! [`engine`](crate::engine)'s; this module sends one hop with reqwest and
//! maps its errors.

use std::error::Error as StdError;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use dispatcher_core::action::CancellationToken;
use dispatcher_core::model::SendMode;
use dispatcher_core::network::Diagnosis;
use dispatcher_core::transport::{
    PreparedRequest, Transport, TransportError, TransportErrorKind, TransportResponse,
};
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use http::header::{HeaderMap, HeaderValue};
use http::{StatusCode, Version};

use crate::engine::{
    self, DEFAULT_MAX_BODY_BYTES, Engine, Hop, HopResponse, causes, error_chain, mentions_tls,
};
use crate::network::NetClients;
use crate::trace::{TraceEngine, Tracer};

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
    /// Extra trusted root certificates (DER), on top of the platform's, for
    /// both the pooled client and the trace path, in every environment
    /// (an environment's `ca_file` adds to them). Empty by default; tests
    /// use it for a local CA.
    pub extra_root_certs: Vec<Vec<u8>>,
}

impl Default for DirectConfig {
    fn default() -> Self {
        Self {
            user_agent: None,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            extra_root_certs: Vec::new(),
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
    extra_root_certs: Arc<Vec<Vec<u8>>>,
    /// The trace path's TLS config and proxy matcher, built on the first
    /// traced send (`Err`: why it can't be built).
    tracer: Arc<OnceLock<Result<Arc<Tracer>, String>>>,
    /// Clients for requests with `[network]` settings (proxy, `ca_file`,
    /// client certificate), by configuration.
    nets: Arc<NetClients>,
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
        let client = build_client(&config.extra_root_certs)
            .map_err(|e| format!("cannot build HTTP client: {e}"));
        let user_agent = config
            .user_agent
            .as_deref()
            .and_then(|ua| HeaderValue::from_str(ua).ok())
            .unwrap_or_else(|| HeaderValue::from_static(DEFAULT_USER_AGENT));
        Self {
            client,
            user_agent,
            max_body_bytes: config.max_body_bytes,
            extra_root_certs: Arc::new(config.extra_root_certs),
            tracer: Arc::new(OnceLock::new()),
            nets: Arc::new(NetClients::default()),
        }
    }

    /// The transport's own extra roots (DER).
    pub(crate) fn extra_root_certs(&self) -> &[Vec<u8>] {
        &self.extra_root_certs
    }

    fn tracer(&self) -> Result<Arc<Tracer>, TransportError> {
        self.tracer
            .get_or_init(|| Tracer::new(&self.extra_root_certs).map(Arc::new))
            .clone()
            .map_err(|m| TransportError::new(TransportErrorKind::Other, m))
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

fn build_client(extra_roots: &[Vec<u8>]) -> reqwest::Result<reqwest::Client> {
    let roots = extra_roots
        .iter()
        .map(|der| reqwest::Certificate::from_der(der))
        .collect::<reqwest::Result<Vec<_>>>()?;
    let builder = reqwest::Client::builder()
        // Redirects are followed by the engine so hops are recorded per request.
        .redirect(reqwest::redirect::Policy::none());
    if roots.is_empty() {
        builder.build()
    } else {
        builder.tls_certs_merge(roots).build()
    }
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
        let work = {
            let request = request.clone();
            async move {
                // The environment's `[network]` settings get a client of
                // their own; without them, the shared default client.
                let (direct, tracer) = if request.network.is_default() {
                    let client = this
                        .client
                        .as_ref()
                        .map_err(|m| TransportError::new(TransportErrorKind::Other, m.clone()))?;
                    (ReqwestEngine(client.clone()), None)
                } else {
                    let net = this.nets.get(&request.network, &this.extra_root_certs)?;
                    (
                        ReqwestEngine(net.client.clone()),
                        Some(Arc::clone(&net.tracer)),
                    )
                };
                if request.trace {
                    let tracer = match tracer {
                        Some(tracer) => tracer,
                        None => this.tracer()?,
                    };
                    let engine = TraceEngine { tracer, direct };
                    engine::execute(
                        &engine,
                        request,
                        Some(&this.user_agent),
                        this.max_body_bytes,
                    )
                    .await
                } else {
                    engine::execute(
                        &direct,
                        request,
                        Some(&this.user_agent),
                        this.max_body_bytes,
                    )
                    .await
                }
            }
            .boxed()
        };
        engine::guarded(&request, cancel, work)
    }

    fn diagnose(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<Diagnosis, TransportError>> {
        crate::diagnose::run(self.clone(), request, cancel).boxed()
    }
}

/// One hop with reqwest.
pub(crate) struct ReqwestEngine(pub reqwest::Client);

impl Engine for ReqwestEngine {
    type Response = reqwest::Response;

    async fn send_hop(&self, hop: Hop<'_>) -> Result<reqwest::Response, TransportError> {
        let mut builder = self
            .0
            .request(hop.method.clone(), hop.url.clone())
            .headers(hop.headers.clone());
        if let Some(body) = hop.body {
            builder = builder.body(body.clone());
        }
        if let Some(timeout) = hop.timeout {
            builder = builder.timeout(timeout);
        }
        builder.send().await.map_err(|e| map_error(&e))
    }
}

impl HopResponse for reqwest::Response {
    fn status(&self) -> StatusCode {
        self.status()
    }

    fn version(&self) -> Version {
        self.version()
    }

    fn headers(&self) -> &HeaderMap {
        self.headers()
    }

    fn url(&self) -> String {
        self.url().to_string()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.remote_addr()
    }

    fn content_length(&self) -> Option<u64> {
        self.content_length()
    }

    fn into_chunks(self) -> BoxStream<'static, Result<Bytes, TransportError>> {
        let chunks = futures::stream::unfold(Some(self), |response| async move {
            let mut response = response?;
            match response.chunk().await {
                Ok(Some(chunk)) => Some((Ok(chunk), Some(response))),
                Ok(None) => None,
                Err(e) => Some((Err(map_error(&e)), None)),
            }
        });
        futures::StreamExt::boxed(chunks)
    }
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
    let mut message = error_chain(e);
    if kind == TransportErrorKind::Tls
        && let Some(hint) = causes(e)
            .find_map(|err| err.downcast_ref::<rustls::Error>())
            .and_then(tls_hint)
    {
        message.push_str(&hint);
    }
    TransportError::new(kind, message)
}

/// A short hint appended to TLS errors whose cause users can fix: an
/// unknown certificate authority (TLS inspection, an internal CA) or a
/// server that wants a client certificate.
pub(crate) fn tls_hint(error: &rustls::Error) -> Option<String> {
    use rustls::{AlertDescription as A, CertificateError as C};
    let hint = match error {
        rustls::Error::InvalidCertificate(C::UnknownIssuer) => {
            "certificate signed by an unknown authority: is your company's root CA installed \
             (Keychain Access, System, Always Trust) or set as the environment's ca_file?"
        }
        rustls::Error::AlertReceived(
            A::CertificateRequired | A::BadCertificate | A::CertificateUnknown | A::UnknownCA,
        ) => {
            "the server wants a client certificate it trusts: set client_cert + client_key or client_pkcs12 in the environment's [network]"
        }
        _ => return None,
    };
    Some(format!(
        " (hint: {hint}; `dispatch doctor URL` checks the connection, see {})",
        dispatcher_core::network::WORK_GUIDE_URL
    ))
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
    innermost.is_some_and(|err: &(dyn StdError + 'static)| mentions_tls(&err.to_string()))
}
