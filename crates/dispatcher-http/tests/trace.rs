//! The trace path (`PreparedRequest.trace`, `settings.trace`): the shared
//! suite through it, the phases it records over plain HTTP (wiremock) and
//! over TLS (a local rustls server with a throwaway CA), and HTTP/2 via ALPN.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod suite;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use dispatcher_core::transport::Timing;
use dispatcher_http::{DirectConfig, DirectTransport};
use futures::future::BoxFuture;
use http_body_util::Full;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use suite::*;

/// `DirectTransport` with every request traced.
struct Traced(DirectTransport);

impl Transport for Traced {
    fn mode(&self) -> SendMode {
        SendMode::Direct
    }

    fn send(
        &self,
        mut request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<TransportResponse, TransportError>> {
        request.trace = true;
        self.0.send(request, cancel)
    }
}

// Redirects, timeouts, cancellation, decompression, errors: same as direct.
transport_suite!(Traced(DirectTransport::default()), SendMode::Direct);

fn traced(m: &str, url: impl Into<String>) -> PreparedRequest {
    let mut r = req(m, url);
    r.trace = true;
    r
}

/// The phases are present, non-negative and back to back, so they add up
/// to the total. The engine derives them from consecutive instants, so this
/// holds exactly (up to float rounding) however loaded the machine is.
fn assert_adds_up(t: &Timing) {
    assert!(t.has_phases(), "{t:?}");
    let phases = [
        t.redirect_ms,
        t.dns_ms,
        t.connect_ms,
        t.tls_ms,
        t.ttfb_ms,
        t.download_ms,
    ];
    for (name, phase) in ["redirect", "dns", "connect", "tls", "ttfb", "download"]
        .iter()
        .zip(phases)
    {
        assert!(phase.is_none_or(|ms| ms >= 0.0), "{name} < 0: {t:?}");
    }
    for phase in [t.dns_ms, t.connect_ms, t.ttfb_ms, t.download_ms] {
        assert!(phase.is_some(), "missing phase: {t:?}");
    }
    let sum: f64 = phases.iter().flatten().sum();
    assert!(
        (t.total_ms - sum).abs() < 1e-6,
        "phases leave a gap of {} ms: {t:?}",
        t.total_ms - sum
    );
}

#[tokio::test]
async fn plain_http_phases() {
    let server = MockServer::start().await;
    Mock::given(path("/t"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("x")
                .set_delay(Duration::from_millis(30)),
        )
        .mount(&server)
        .await;
    let res = DirectTransport::default()
        .send(
            traced("GET", format!("{}/t", server.uri())),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let t = res.timing;
    assert!(t.has_phases(), "{t:?}");
    assert_eq!(t.tls_ms, None, "no TLS over http: {t:?}");
    assert_eq!(t.redirect_ms, None);
    assert!(t.ttfb_ms.unwrap() >= 30.0, "{t:?}");
    assert_adds_up(&t);
    assert_eq!(res.remote_addr, Some(server.address().to_string()));
}

#[tokio::test]
async fn hostname_is_resolved() {
    let server = MockServer::start().await;
    ok(&server, 200, "/dns").await;
    // `localhost` may resolve to ::1 first; the next address is tried.
    let url = format!("http://localhost:{}/dns", server.address().port());
    let res = DirectTransport::default()
        .send(traced("GET", url), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(res.status, 200);
    let got = &requests_to(&server, "/dns").await[0];
    assert_eq!(
        got.headers.get("host").unwrap(),
        &format!("localhost:{}", server.address().port())
    );
    assert_eq!(got.headers.get("accept").unwrap(), "*/*");
    assert_adds_up(&res.timing);
}

#[tokio::test]
async fn redirects_are_a_phase() {
    let server = MockServer::start().await;
    Mock::given(path("/b"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(20)))
        .mount(&server)
        .await;
    Mock::given(path("/a"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", "/b")
                .set_delay(Duration::from_millis(20)),
        )
        .mount(&server)
        .await;
    let res = DirectTransport::default()
        .send(
            traced("GET", format!("{}/a", server.uri())),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res.redirects.len(), 1);
    let t = &res.timing;
    assert!(t.redirect_ms.unwrap() >= 20.0, "{t:?}");
    assert!(t.ttfb_ms.unwrap() >= 20.0, "{t:?}");
    assert_adds_up(t);
}

#[tokio::test]
async fn untraced_sends_have_no_phases() {
    let server = MockServer::start().await;
    ok(&server, 200, "/n").await;
    let res = DirectTransport::default()
        .send(
            req("GET", format!("{}/n", server.uri())),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(!res.timing.has_phases());
    assert_eq!(res.timing.tls_ms, None);
}

#[tokio::test]
async fn body_read_honours_the_timeout() {
    // Headers arrive at once; the body never ends.
    let addr = slow_body_server().await;
    let mut r = traced("GET", format!("http://{addr}/"));
    r.timeout_ms = Some(300);
    let started = Instant::now();
    let err = DirectTransport::default()
        .send(r, CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(err.kind, TransportErrorKind::Timeout, "{err}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

// ---------------------------------------------------------------------------
// TLS

#[tokio::test]
async fn tls_phases_over_http2() {
    let pki = Pki::new();
    let addr = tls_server(&pki, &[b"h2", b"http/1.1"]).await;
    let res = pki
        .transport()
        .send(
            traced("GET", format!("https://localhost:{}/hello", addr.port())),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res.status, 200);
    assert_eq!(res.http_version, "HTTP/2");
    assert_eq!(&res.body[..], b"HTTP/2.0 /hello");
    let t = &res.timing;
    assert!(t.tls_ms.unwrap() > 0.0, "{t:?}");
    assert_adds_up(t);
}

#[tokio::test]
async fn tls_phases_over_http1() {
    let pki = Pki::new();
    let addr = tls_server(&pki, &[b"http/1.1"]).await;
    let res = pki
        .transport()
        .send(
            traced("GET", format!("https://127.0.0.1:{}/one", addr.port())),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res.http_version, "HTTP/1.1");
    assert_eq!(&res.body[..], b"HTTP/1.1 /one");
    assert!(res.timing.tls_ms.is_some());
    assert_adds_up(&res.timing);
}

#[tokio::test]
async fn direct_and_trace_trust_the_same_roots() {
    let pki = Pki::new();
    let addr = tls_server(&pki, &[b"h2", b"http/1.1"]).await;
    let url = format!("https://localhost:{}/same", addr.port());
    // The pooled client trusts the extra root too, and negotiates the same.
    let res = pki
        .transport()
        .send(req("GET", url.clone()), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(res.http_version, "HTTP/2");
    // Without the root, both refuse the certificate.
    for r in [req("GET", url.clone()), traced("GET", url.clone())] {
        let err = DirectTransport::default()
            .send(r, CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err.kind, TransportErrorKind::Tls, "{err}");
    }
}

#[tokio::test]
async fn wrong_host_name_is_tls() {
    // A trusted certificate, but for another name.
    let pki = Pki::for_names(&["other.test"]);
    let addr = tls_server(&pki, &[b"http/1.1"]).await;
    let url = format!("https://localhost:{}/", addr.port());
    let err = pki
        .transport()
        .send(traced("GET", url), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(err.kind, TransportErrorKind::Tls, "{err}");
}

/// A throwaway CA and a server certificate (by default for `localhost`
/// and `127.0.0.1`), valid from yesterday for 30 days (macOS refuses server
/// certificates valid for more than 825 days, even under a custom root).
struct Pki {
    ca_der: CertificateDer<'static>,
    leaf_der: CertificateDer<'static>,
    leaf_key: Vec<u8>,
}

impl Pki {
    fn new() -> Self {
        Self::for_names(&["localhost", "127.0.0.1"])
    }

    fn for_names(names: &[&str]) -> Self {
        let date = |offset: i64| {
            let (y, m, d) = civil_from_days(days_since_epoch() + offset);
            rcgen::date_time_ymd(y, m, d)
        };
        let (yesterday, next_month) = (date(-1), date(30));
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "Dispatcher trace test CA");
        ca_params.not_before = yesterday;
        ca_params.not_after = next_month;
        let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();

        let mut leaf_params =
            CertificateParams::new(names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>())
                .unwrap();
        leaf_params
            .distinguished_name
            .push(DnType::CommonName, "localhost");
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        leaf_params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
        leaf_params.not_before = yesterday;
        leaf_params.not_after = next_month;
        let leaf_key = KeyPair::generate().unwrap();
        let leaf = leaf_params.signed_by(&leaf_key, &ca).unwrap();
        Self {
            ca_der: ca.der().clone(),
            leaf_der: leaf.der().clone(),
            leaf_key: leaf_key.serialize_der(),
        }
    }

    /// A direct transport that trusts the CA.
    fn transport(&self) -> DirectTransport {
        DirectTransport::try_new(DirectConfig {
            extra_root_certs: vec![self.ca_der.to_vec()],
            ..DirectConfig::default()
        })
        .unwrap()
    }
}

fn days_since_epoch() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    i64::try_from(secs / 86_400).unwrap()
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to a date.
fn civil_from_days(z: i64) -> (i32, u8, u8) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (
        i32::try_from(y).unwrap(),
        u8::try_from(m).unwrap(),
        u8::try_from(d).unwrap(),
    )
}

/// A TLS server offering `alpn`, answering every request with
/// `<version> <path>`.
async fn tls_server(pki: &Pki, alpn: &[&[u8]]) -> SocketAddr {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![pki.leaf_der.clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pki.leaf_key.clone())),
        )
        .unwrap();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
                let service = service_fn(|req: hyper::Request<hyper::body::Incoming>| async move {
                    let body = format!("{:?} {}", req.version(), req.uri().path());
                    Ok::<_, Infallible>(hyper::Response::new(Full::new(Bytes::from(body))))
                });
                let io = TokioIo::new(tls);
                if h2 {
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(io, service)
                        .await;
                } else {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, service)
                        .await;
                }
            });
        }
    });
    addr
}

/// A plain-HTTP server whose response headers promise a body that never
/// comes.
async fn slow_body_server() -> SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = tcp.read(&mut buf).await;
                let _ = tcp
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\npartial")
                    .await;
                tokio::time::sleep(Duration::from_secs(10)).await;
            });
        }
    });
    addr
}
