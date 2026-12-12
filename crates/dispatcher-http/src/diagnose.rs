//! `network.diagnose` on the direct transport (`dispatch doctor`,
//! ARCHITECTURE.md §6 "Networks at work"): walks the way to a URL one step
//! at a time, with the same proxy decision, trust store and client
//! certificate as a real send, and explains what failed in plain words.
//!
//! 1. Configuration: the proxy that applies (and where it comes from), the
//!    macOS settings reqwest doesn't use (a PAC file, the bypass list), the
//!    environment's `ca_file` and client certificate.
//! 2. With a URL: DNS and TCP to the server, or to the proxy followed by a
//!    `CONNECT`; the TLS handshake, recording the server's chain even when
//!    verification fails; then a `HEAD` through the transport itself.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use dispatcher_core::action::CancellationToken;
use dispatcher_core::model::Method;
use dispatcher_core::network::{
    CheckStatus, ClientIdentity, Diagnosis, DiagnosisCheck, NetworkConfig, ProxyConfig,
    WORK_GUIDE_URL, proxy_env_vars, without_credentials,
};
use dispatcher_core::transport::{
    PreparedBody, PreparedRequest, Transport, TransportError, TransportErrorKind,
};
use futures::future::Either;
use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use url::Url;

use crate::DirectTransport;
use crate::network::{matcher, roots};
use crate::tls::{self, ClientCert};

/// Warn about certificates expiring within this many days.
const EXPIRY_WARNING_DAYS: i64 = 14;

/// Runs the diagnosis, stopping early when `cancel` fires.
pub(crate) async fn run(
    transport: DirectTransport,
    request: PreparedRequest,
    cancel: CancellationToken,
) -> Result<Diagnosis, TransportError> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let work = Box::pin(diagnose(transport, request));
    let stop = Box::pin(cancel.cancelled());
    match futures::future::select(work, stop).await {
        Either::Left((diagnosis, _)) => Ok(diagnosis),
        Either::Right(((), _)) => Err(cancelled()),
    }
}

fn cancelled() -> TransportError {
    TransportError::new(TransportErrorKind::Cancelled, "cancelled")
}

async fn diagnose(transport: DirectTransport, request: PreparedRequest) -> Diagnosis {
    let mut d = Diagnosis {
        ok: true,
        proxy_env: proxy_env_vars(),
        ..Diagnosis::default()
    };
    let network = request.network.clone();
    let timeout = Duration::from_millis(request.timeout_ms.unwrap_or(10_000));

    // Configuration.
    if network.proxy == ProxyConfig::System
        && let Some(check) = system_proxy_check()
    {
        d.push(check);
    }
    let roots = match roots(&network, transport.extra_root_certs()) {
        Ok(roots) => {
            if let Some(path) = &network.ca_file {
                d.push(ca_file_check(
                    path,
                    &roots[transport.extra_root_certs().len()..],
                ));
            }
            Some(roots)
        }
        Err(message) => {
            d.push(DiagnosisCheck::new("ca_file", CheckStatus::Fail, message).hint(format!(
                "ca_file must be a PEM file of the root certificates to trust (paths are relative \
                 to the workspace). See {WORK_GUIDE_URL}"
            )));
            None
        }
    };
    let identity = match &network.client_identity {
        None => Ok(None),
        Some(identity) => match tls::load_identity(identity) {
            Ok(key) => {
                d.push(client_cert_check(identity, &key));
                Ok(Some(key))
            }
            Err(message) => {
                d.push(DiagnosisCheck::new(
                    "client_cert",
                    CheckStatus::Fail,
                    message,
                ));
                Err(())
            }
        },
    };

    if request.url.is_empty() {
        d.push(proxy_summary(&network, None));
        return d;
    }
    let url = match Url::parse(&request.url) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host().is_some() => url,
        _ => {
            d.push(DiagnosisCheck::new(
                "url",
                CheckStatus::Fail,
                format!("{} is not an http(s) URL with a host", request.url),
            ));
            return d;
        }
    };
    let https = url.scheme() == "https";
    let Some(host) = url
        .host_str()
        .map(|h| h.trim_matches(['[', ']']).to_owned())
    else {
        return d;
    };
    let port = url
        .port_or_known_default()
        .unwrap_or(if https { 443 } else { 80 });

    // Which proxy, then DNS and TCP to whatever we connect to first.
    let proxies = matcher(&network.proxy);
    let intercept = url
        .as_str()
        .parse::<http::Uri>()
        .ok()
        .and_then(|uri| proxies.intercept(&uri));
    d.push(proxy_summary(&network, Some((&url, intercept.as_ref()))));
    let no_proxy_set = intercept.is_none() && d.proxy_env.is_empty();
    let proxy_note = if no_proxy_set {
        " Does your network require a proxy? HTTPS_PROXY is not set."
    } else {
        ""
    };

    let (connect_host, connect_port, via_proxy) = match &intercept {
        Some(i) => {
            let uri = i.uri();
            let Some(proxy_host) = uri.host() else {
                return d;
            };
            if uri.scheme_str() == Some("https") {
                // A TLS connection to the proxy itself: not taken apart here;
                // the request at the end goes through it.
                d.push(DiagnosisCheck::new(
                    "proxy_connect",
                    CheckStatus::Skipped,
                    "https:// proxies aren't checked step by step; see the request below",
                ));
                d.push(http_check(&transport, &request, timeout).await);
                return d;
            }
            (
                proxy_host.trim_matches(['[', ']']).to_owned(),
                uri.port_u16().unwrap_or(80),
                true,
            )
        }
        None => (host.clone(), port, false),
    };
    let what = if via_proxy { "the proxy" } else { "the server" };

    // DNS.
    let started = Instant::now();
    let addrs: Vec<SocketAddr> = match connect_host.parse::<std::net::IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, connect_port)],
        Err(_) => {
            let lookup = tokio::net::lookup_host((connect_host.as_str(), connect_port));
            match tokio::time::timeout(timeout, lookup).await {
                Ok(Ok(addrs)) => addrs.collect(),
                Ok(Err(e)) => {
                    d.push(
                        DiagnosisCheck::new(
                            "dns",
                            CheckStatus::Fail,
                            format!("can't resolve {connect_host} ({what}): {e}"),
                        )
                        .hint(format!(
                            "Check the spelling. Internal host names usually resolve only on the \
                             company network: is the VPN on?{proxy_note}"
                        ))
                        .ms(ms(started)),
                    );
                    return skip_rest(d);
                }
                Err(_) => {
                    d.push(
                        DiagnosisCheck::new(
                            "dns",
                            CheckStatus::Fail,
                            format!(
                                "looking up {connect_host} took over {} s",
                                timeout.as_secs()
                            ),
                        )
                        .hint("Your DNS server isn't answering: is the VPN connected properly?")
                        .ms(ms(started)),
                    );
                    return skip_rest(d);
                }
            }
        }
    };
    if addrs.is_empty() {
        d.push(DiagnosisCheck::new(
            "dns",
            CheckStatus::Fail,
            format!("{connect_host} has no addresses"),
        ));
        return skip_rest(d);
    }
    let shown: Vec<String> = addrs.iter().map(|a| a.ip().to_string()).collect();
    d.push(
        DiagnosisCheck::new(
            "dns",
            CheckStatus::Ok,
            format!("{connect_host} → {}", shown.join(", ")),
        )
        .ms(ms(started)),
    );

    // TCP.
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut stream = None;
    let mut last_error = None;
    for addr in &addrs {
        match tokio::time::timeout_at(deadline, TcpStream::connect(addr)).await {
            Ok(Ok(s)) => {
                stream = Some((s, *addr));
                break;
            }
            Ok(Err(e)) => last_error = Some(e),
            Err(_) => break,
        }
    }
    let Some((mut stream, addr)) = stream else {
        let (summary, hint) = match &last_error {
            Some(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => (
                format!("connection refused by {connect_host}:{connect_port}"),
                if via_proxy {
                    "Nothing listens there: check the proxy's address and port.".to_owned()
                } else {
                    format!(
                        "Nothing listens on port {connect_port}: wrong port, or the service is \
                         down. Is the VPN on?"
                    )
                },
            ),
            Some(e) => (
                format!("can't connect to {connect_host}:{connect_port}: {e}"),
                format!("No route to {what}: is the VPN on?{proxy_note}"),
            ),
            None => (
                format!(
                    "no answer from {connect_host}:{connect_port} within {} s",
                    timeout.as_secs()
                ),
                format!("A firewall may be dropping the traffic. Is the VPN on?{proxy_note}"),
            ),
        };
        d.push(
            DiagnosisCheck::new("tcp", CheckStatus::Fail, summary)
                .hint(hint)
                .ms(ms(started)),
        );
        return skip_rest(d);
    };
    let _ = stream.set_nodelay(true);
    d.push(
        DiagnosisCheck::new("tcp", CheckStatus::Ok, format!("connected to {addr}")).ms(ms(started)),
    );

    // Through the proxy: CONNECT for https; plain http goes as one request.
    if via_proxy {
        if !https {
            d.push(http_check(&transport, &request, timeout).await);
            return d;
        }
        let auth = intercept.as_ref().and_then(Intercept::basic_auth).cloned();
        let started = Instant::now();
        match tokio::time::timeout(
            timeout,
            connect_tunnel(&mut stream, &host, port, auth.as_ref()),
        )
        .await
        {
            Ok(Ok(200..=299)) => d.push(
                DiagnosisCheck::new(
                    "proxy_connect",
                    CheckStatus::Ok,
                    format!("the proxy opened a tunnel to {host}:{port}"),
                )
                .ms(ms(started)),
            ),
            Ok(Ok(status)) => {
                let (summary, hint) = proxy_status(status, auth.is_some(), &host);
                d.push(
                    DiagnosisCheck::new("proxy_connect", CheckStatus::Fail, summary)
                        .hint(hint)
                        .ms(ms(started)),
                );
                return skip_rest(d);
            }
            Ok(Err(e)) => {
                d.push(
                    DiagnosisCheck::new(
                        "proxy_connect",
                        CheckStatus::Fail,
                        format!("the proxy connection failed: {e}"),
                    )
                    .hint("Is that address really an HTTP proxy?")
                    .ms(ms(started)),
                );
                return skip_rest(d);
            }
            Err(_) => {
                d.push(
                    DiagnosisCheck::new(
                        "proxy_connect",
                        CheckStatus::Fail,
                        format!(
                            "the proxy didn't answer CONNECT within {} s",
                            timeout.as_secs()
                        ),
                    )
                    .ms(ms(started)),
                );
                return skip_rest(d);
            }
        }
    }

    // TLS.
    if https {
        let (Some(roots), Ok(identity)) = (roots, identity) else {
            d.push(DiagnosisCheck::new(
                "tls",
                CheckStatus::Skipped,
                "the environment's certificate settings must be fixed first",
            ));
            return skip_rest(d);
        };
        let has_identity = identity.is_some();
        let started = Instant::now();
        let result =
            tokio::time::timeout(timeout, handshake(stream, &host, &roots, identity)).await;
        let Ok(result) = result else {
            d.push(
                DiagnosisCheck::new(
                    "tls",
                    CheckStatus::Fail,
                    format!("no TLS handshake within {} s", timeout.as_secs()),
                )
                .hint("Is this port really TLS (https)? A proxy or firewall may be holding the connection.")
                .ms(ms(started)),
            );
            return skip_rest(d);
        };
        d.chain = result
            .chain
            .iter()
            .filter_map(|der| tls::summarize(der))
            .collect();
        match result.outcome {
            Ok(info) => {
                let leaf = d.chain.first().map(|c| {
                    format!(
                        "; certificate {} issued by {}, valid until {}",
                        c.subject, c.issuer, c.not_after
                    )
                });
                let summary = format!(
                    "{}{}{}",
                    info,
                    if result.asked {
                        "; the server asked for a client certificate"
                    } else {
                        ""
                    },
                    leaf.unwrap_or_default()
                );
                let mut check =
                    DiagnosisCheck::new("tls", CheckStatus::Ok, summary).ms(ms(started));
                if result.asked && !has_identity {
                    check.status = CheckStatus::Warn;
                    check.hint = Some(format!(
                        "The server asked for a client certificate and none is configured. If it \
                         requires one (mTLS), set client_cert + client_key, or client_pkcs12, in the \
                         environment's [network]. See {WORK_GUIDE_URL}"
                    ));
                } else if let Some(days) = result
                    .chain
                    .first()
                    .and_then(|c| tls::expires_in(c))
                    .map(|s| s / 86_400)
                    && days < EXPIRY_WARNING_DAYS
                {
                    check.status = CheckStatus::Warn;
                    check.hint = Some(format!("The server's certificate expires in {days} days."));
                }
                d.push(check);
            }
            Err(error) => {
                let issuer = d.chain.last().map(|c| c.issuer.clone());
                let (summary, hint) = match &error {
                    HandshakeError::Tls(e) => tls::explain(e, issuer.as_deref()),
                    HandshakeError::Io(e) => (
                        format!("the TLS handshake failed: {e}"),
                        "The connection was closed during the handshake: is this port really TLS \
                         (https)? A firewall or proxy may be interfering."
                            .to_owned(),
                    ),
                };
                let mut check =
                    DiagnosisCheck::new("tls", CheckStatus::Fail, summary).ms(ms(started));
                if !hint.is_empty() {
                    check.hint = Some(hint);
                }
                d.push(check);
                return skip_rest(d);
            }
        }
    }

    d.push(http_check(&transport, &request, timeout).await);
    d
}

fn ms(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0
}

/// Marks the request as skipped after a failed step.
fn skip_rest(mut d: Diagnosis) -> Diagnosis {
    d.push(DiagnosisCheck::new(
        "http",
        CheckStatus::Skipped,
        "not sent: an earlier step failed",
    ));
    d
}

/// Which proxy applies, and where that comes from.
fn proxy_summary(
    network: &NetworkConfig,
    target: Option<(&Url, Option<&Intercept>)>,
) -> DiagnosisCheck {
    let source = match &network.proxy {
        ProxyConfig::Off => "the environment's proxy = \"none\"".to_owned(),
        ProxyConfig::Url { .. } => "the environment's [network] proxy".to_owned(),
        ProxyConfig::System => {
            let vars: Vec<String> = proxy_env_vars().into_iter().map(|v| v.name).collect();
            if vars.is_empty() {
                "no proxy variables are set; OS proxy settings".to_owned()
            } else {
                format!("from {}", vars.join(", "))
            }
        }
    };
    let Some((url, intercept)) = target else {
        let summary = match &network.proxy {
            ProxyConfig::Off => "always direct (proxy = \"none\")".to_owned(),
            ProxyConfig::Url { url, no_proxy } if no_proxy.is_empty() => {
                format!(
                    "{} for every request (the environment's [network])",
                    without_credentials(url)
                )
            }
            ProxyConfig::Url { url, no_proxy } => format!(
                "{} except {} (the environment's [network])",
                without_credentials(url),
                no_proxy.join(", ")
            ),
            ProxyConfig::System => format!("system default ({source})"),
        };
        return DiagnosisCheck::new("proxy", CheckStatus::Ok, summary);
    };
    let host = url.host_str().unwrap_or_default();
    match intercept {
        None => DiagnosisCheck::new(
            "proxy",
            CheckStatus::Ok,
            format!("direct: no proxy applies to {host} ({source})"),
        ),
        Some(i) => {
            let mut source = source;
            if network.proxy == ProxyConfig::System {
                let uri: Option<http::Uri> = url.as_str().parse().ok();
                let from_env = uri.as_ref().and_then(|u| Matcher::from_env().intercept(u));
                if from_env.is_none() {
                    source = "the OS proxy settings".to_owned();
                }
            }
            let auth = if i.basic_auth().is_some() {
                ", with credentials"
            } else {
                ""
            };
            DiagnosisCheck::new(
                "proxy",
                CheckStatus::Ok,
                format!(
                    "via {}{auth} ({source})",
                    without_credentials(&i.uri().to_string())
                ),
            )
        }
    }
}

fn ca_file_check(path: &std::path::Path, certs: &[CertificateDer<'static>]) -> DiagnosisCheck {
    let summaries: Vec<_> = certs.iter().filter_map(|c| tls::summarize(c)).collect();
    let names: Vec<&str> = summaries
        .iter()
        .take(3)
        .map(|s| s.subject.as_str())
        .collect();
    let more = if summaries.len() > 3 { ", …" } else { "" };
    let mut check = DiagnosisCheck::new(
        "ca_file",
        CheckStatus::Ok,
        format!(
            "{}: {} certificate{} ({}{more})",
            path.display(),
            certs.len(),
            if certs.len() == 1 { "" } else { "s" },
            names.join("; ")
        ),
    );
    let expired = certs
        .iter()
        .filter(|c| tls::expires_in(c).is_some_and(|s| s < 0))
        .count();
    if expired > 0 {
        check.status = CheckStatus::Warn;
        check.hint = Some(format!(
            "{expired} of them expired; get a current copy of the CA certificate."
        ));
    }
    check
}

fn client_cert_check(
    identity: &ClientIdentity,
    key: &rustls::sign::CertifiedKey,
) -> DiagnosisCheck {
    let path = match identity {
        ClientIdentity::Pem { cert, .. } => cert.display().to_string(),
        ClientIdentity::Pkcs12 { file, .. } => file.display().to_string(),
    };
    let leaf = key.cert.first();
    let summary = leaf.and_then(|c| tls::summarize(c));
    let mut check = DiagnosisCheck::new(
        "client_cert",
        CheckStatus::Ok,
        match &summary {
            Some(s) => format!(
                "{path}: {} (issued by {}, valid until {})",
                s.subject, s.issuer, s.not_after
            ),
            None => format!("{path}: loaded"),
        },
    );
    match leaf.and_then(|c| tls::expires_in(c)) {
        Some(secs) if secs < 0 => {
            check.status = CheckStatus::Fail;
            check.hint = Some("The client certificate has expired: get a new one.".to_owned());
        }
        Some(secs) if secs / 86_400 < EXPIRY_WARNING_DAYS => {
            check.status = CheckStatus::Warn;
            check.hint = Some(format!(
                "The client certificate expires in {} days.",
                secs / 86_400
            ));
        }
        _ => {}
    }
    check
}

/// `CONNECT host:port` on `stream`; the proxy's status code.
async fn connect_tunnel(
    stream: &mut TcpStream,
    host: &str,
    port: u16,
    auth: Option<&http::HeaderValue>,
) -> std::io::Result<u16> {
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let mut head = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = auth.and_then(|a| a.to_str().ok()) {
        head.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    // Byte by byte, so nothing after the header (the TLS stream) is eaten.
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() > 16 * 1024 {
            return Err(std::io::Error::other("the proxy's answer is too long"));
        }
        if stream.read(&mut byte).await? == 0 {
            return Err(std::io::Error::other("the proxy closed the connection"));
        }
        buf.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&buf);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|_| text.starts_with("HTTP/"))
        .ok_or_else(|| std::io::Error::other("the answer isn't HTTP"))?;
    Ok(status)
}

/// A proxy's refusal in words.
fn proxy_status(status: u16, sent_credentials: bool, host: &str) -> (String, String) {
    match status {
        407 if sent_credentials => (
            "the proxy rejected the credentials (407)".to_owned(),
            "Check the user name and the password secret in the proxy URL.".to_owned(),
        ),
        407 => (
            "the proxy wants credentials (407 Proxy Authentication Required)".to_owned(),
            "Put them in the proxy URL with the password as a secret: proxy = \
             \"http://user:{{proxy_password}}@host:port\" in the environment's [network], then \
             `dispatch secret set proxy_password`. Proxies that only take Kerberos/NTLM need a \
             local helper such as cntlm or px."
                .to_owned(),
        ),
        403 => (
            format!("the proxy refused to connect to {host} (403)"),
            "The proxy's policy blocks this destination: ask IT, or add the host to no_proxy if it \
             is reachable directly."
                .to_owned(),
        ),
        other => (
            format!("the proxy answered {other} to CONNECT"),
            "The proxy couldn't reach the server, or doesn't allow tunnels to this port.".to_owned(),
        ),
    }
}

enum HandshakeError {
    Tls(rustls::Error),
    Io(std::io::Error),
}

struct HandshakeResult {
    /// `TLS 1.3, ALPN h2` on success.
    outcome: Result<String, HandshakeError>,
    /// The server's chain as sent (DER), leaf first.
    chain: Vec<Vec<u8>>,
    /// Whether the server asked for a client certificate.
    asked: bool,
}

async fn handshake(
    stream: TcpStream,
    host: &str,
    roots: &[CertificateDer<'static>],
    identity: Option<Arc<rustls::sign::CertifiedKey>>,
) -> HandshakeResult {
    let failed = |e: HandshakeError| HandshakeResult {
        outcome: Err(e),
        chain: Vec::new(),
        asked: false,
    };
    let verifier = match tls::platform_verifier(roots) {
        Ok(v) => v,
        Err(m) => return failed(HandshakeError::Io(std::io::Error::other(m))),
    };
    let capture = Arc::new(Capture {
        inner: verifier,
        chain: Mutex::new(Vec::new()),
    });
    let client = Arc::new(ClientCert::new(identity));
    let config = match tls::client_config(capture.clone(), Some(client.clone())) {
        Ok(c) => c,
        Err(m) => return failed(HandshakeError::Io(std::io::Error::other(m))),
    };
    let name = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ServerName::from(ip),
        Err(_) => match ServerName::try_from(host.to_owned()) {
            Ok(n) => n,
            Err(e) => return failed(HandshakeError::Io(std::io::Error::other(e.to_string()))),
        },
    };
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let outcome = match connector.connect(name, stream).await {
        Ok(tls) => {
            let conn = tls.get_ref().1;
            let version = match conn.protocol_version() {
                Some(rustls::ProtocolVersion::TLSv1_3) => "TLS 1.3",
                Some(rustls::ProtocolVersion::TLSv1_2) => "TLS 1.2",
                _ => "TLS",
            };
            let alpn = conn
                .alpn_protocol()
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .unwrap_or_else(|| "http/1.1".to_owned());
            let mut tls = tls;
            // TLS 1.3 servers check a client certificate after the
            // handshake; a short read surfaces their refusal.
            if client.asked() {
                let mut probe = [0u8; 1];
                if let Ok(Err(e)) =
                    tokio::time::timeout(Duration::from_millis(300), tls.read(&mut probe)).await
                    && let Some(rustls) = tls::rustls_error(&e)
                {
                    return HandshakeResult {
                        outcome: Err(HandshakeError::Tls(rustls.clone())),
                        chain: capture.take(),
                        asked: true,
                    };
                }
            }
            Ok(format!("{version}, ALPN {alpn}"))
        }
        Err(e) => match tls::rustls_error(&e) {
            Some(rustls) => Err(HandshakeError::Tls(rustls.clone())),
            None => Err(HandshakeError::Io(e)),
        },
    };
    HandshakeResult {
        outcome,
        chain: capture.take(),
        asked: client.asked(),
    }
}

/// Records the server's chain, then verifies it with the real verifier.
#[derive(Debug)]
struct Capture {
    inner: Arc<dyn ServerCertVerifier>,
    chain: Mutex<Vec<Vec<u8>>>,
}

impl Capture {
    fn take(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut *self.chain.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl ServerCertVerifier for Capture {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let mut chain = vec![end_entity.as_ref().to_vec()];
        chain.extend(intermediates.iter().map(|c| c.as_ref().to_vec()));
        *self.chain.lock().unwrap_or_else(PoisonError::into_inner) = chain;
        self.inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// A `HEAD` through the transport itself, as a real send would go.
async fn http_check(
    transport: &DirectTransport,
    request: &PreparedRequest,
    timeout: Duration,
) -> DiagnosisCheck {
    let mut head = request.clone();
    head.method = Method::head();
    head.headers.clear();
    head.body = PreparedBody::None;
    head.follow_redirects = false;
    head.trace = false;
    head.redirect_guard = None;
    head.timeout_ms = Some(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX));
    let started = Instant::now();
    match transport.send(head, CancellationToken::new()).await {
        Ok(response) => {
            let mut check = DiagnosisCheck::new(
                "http",
                CheckStatus::Ok,
                format!(
                    "HEAD answered {} ({})",
                    response.status, response.http_version
                ),
            )
            .ms(ms(started));
            if response.status == 407 {
                let (summary, hint) = proxy_status(407, false, "");
                check.status = CheckStatus::Fail;
                check.summary = summary;
                check.hint = Some(hint);
            }
            check
        }
        Err(e) => {
            let hint = match e.kind {
                TransportErrorKind::Tls => format!(
                    "A TLS problem the handshake check didn't show: often a server that refuses \
                     the client certificate (mTLS). See {WORK_GUIDE_URL}"
                ),
                TransportErrorKind::Timeout => {
                    "The server accepted the connection but didn't answer in time.".to_owned()
                }
                _ => String::new(),
            };
            let mut check = DiagnosisCheck::new(
                "http",
                CheckStatus::Fail,
                format!("{}: {}", e.kind, e.message),
            )
            .ms(ms(started));
            if !hint.is_empty() {
                check.hint = Some(hint);
            }
            check
        }
    }
}

/// The macOS proxy settings reqwest doesn't use (a PAC file, automatic
/// discovery, the bypass list), when any is set. `None` elsewhere.
#[cfg(target_os = "macos")]
fn system_proxy_check() -> Option<DiagnosisCheck> {
    use system_configuration::core_foundation::array::CFArray;
    use system_configuration::core_foundation::number::CFNumber;
    use system_configuration::core_foundation::string::CFString;
    use system_configuration::dynamic_store::SCDynamicStoreBuilder;

    // The values of the framework's `kSCPropNetProxies*` keys, spelled out
    // (reading the exported constants would need `unsafe`).
    let store = SCDynamicStoreBuilder::new("dispatcher").build()?;
    let proxies = store.get_proxies()?;
    let number = |k: &'static str| {
        proxies
            .find(CFString::from_static_string(k))
            .and_then(|v| v.downcast::<CFNumber>())
            .and_then(|n| n.to_i32())
    };
    let string = |k: &'static str| {
        proxies
            .find(CFString::from_static_string(k))
            .and_then(|v| v.downcast::<CFString>())
            .map(|s| s.to_string())
    };
    let pac = (number("ProxyAutoConfigEnable") == Some(1))
        .then(|| string("ProxyAutoConfigURLString").unwrap_or_default());
    let wpad = number("ProxyAutoDiscoveryEnable") == Some(1);
    let https = (number("HTTPSEnable") == Some(1))
        .then(|| string("HTTPSProxy"))
        .flatten()
        .map(|host| match number("HTTPSPort") {
            Some(port) => format!("{host}:{port}"),
            None => host,
        });
    // The bypass list is an untyped CFArray; its description, which is
    // only shown in a hint, avoids walking raw pointers.
    let exceptions: Vec<String> = proxies
        .find(CFString::from_static_string("ExceptionsList"))
        .and_then(|v| v.downcast::<CFArray>())
        .map(|list| {
            format!("{list:?}")
                .trim_matches(|c: char| c == '(' || c == ')' || c.is_whitespace())
                .split(',')
                .map(|entry| entry.trim().trim_matches('"').to_owned())
                .filter(|entry| !entry.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let env_set =
        std::env::var_os("HTTPS_PROXY").is_some() || std::env::var_os("https_proxy").is_some();
    if let Some(url) = pac.filter(|_| !env_set) {
        return Some(
            DiagnosisCheck::new(
                "system_proxy",
                CheckStatus::Warn,
                format!("macOS uses a proxy auto-config (PAC) file ({url}), which Dispatcher doesn't run"),
            )
            .hint(
                "If requests need the proxy, set proxy = \"http://host:port\" in the environment's \
                 [network], or export HTTPS_PROXY (the proxy's address is in the PAC file, or ask \
                 IT). Hosts the PAC sends direct go in no_proxy.",
            ),
        );
    }
    if wpad && !env_set {
        return Some(
            DiagnosisCheck::new(
                "system_proxy",
                CheckStatus::Warn,
                "macOS discovers its proxy automatically (WPAD), which Dispatcher doesn't do",
            )
            .hint("If requests need the proxy, set proxy = \"http://host:port\" in the environment's [network] or export HTTPS_PROXY."),
        );
    }
    let https = https?;
    let mut check = DiagnosisCheck::new(
        "system_proxy",
        CheckStatus::Ok,
        format!("macOS HTTPS proxy {https} (used when HTTPS_PROXY is unset)"),
    );
    let no_proxy_set =
        std::env::var_os("NO_PROXY").is_some() || std::env::var_os("no_proxy").is_some();
    if !exceptions.is_empty() && !no_proxy_set && !env_set {
        check.status = CheckStatus::Warn;
        check.hint = Some(format!(
            "macOS' bypass list ({}) isn't used by Dispatcher: put those hosts in NO_PROXY.",
            exceptions.join(", ")
        ));
    }
    Some(check)
}

#[cfg(not(target_os = "macos"))]
fn system_proxy_check() -> Option<DiagnosisCheck> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_refusals_are_explained() {
        assert!(
            proxy_status(407, false, "h")
                .1
                .contains("{{proxy_password}}")
        );
        assert!(proxy_status(407, true, "h").0.contains("rejected"));
        assert!(
            proxy_status(403, false, "api.example.com")
                .0
                .contains("api.example.com")
        );
    }

    #[test]
    fn handshake_errors_read_plainly() {
        let (summary, hint) = tls::explain(
            &rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
            Some("CN=Corp Root"),
        );
        assert!(summary.contains("unknown authority"), "{summary}");
        assert!(summary.contains("CN=Corp Root"), "{summary}");
        assert!(hint.contains("root CA installed"), "{hint}");
    }
}
