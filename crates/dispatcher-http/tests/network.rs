//! An environment's `[network]` settings on the direct transport and its
//! trace path, and `network.diagnose`, all against local servers: a small
//! HTTP proxy (CONNECT tunnels, plain requests, Basic credentials), a
//! rustls server under a throwaway CA (`ca_file`) and one that requires a
//! client certificate (mTLS, PEM and PKCS#12). No external network.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use bytes::Bytes;
use dispatcher_core::Secret;
use dispatcher_core::action::CancellationToken;
use dispatcher_core::model::{Method, SendMode};
use dispatcher_core::network::{
    CheckStatus, ClientIdentity, Diagnosis, NetworkConfig, ProxyConfig,
};
use dispatcher_core::transport::{PreparedBody, PreparedRequest, Transport, TransportErrorKind};
use dispatcher_http::DirectTransport;
use http_body_util::Full;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn req(url: impl Into<String>, network: NetworkConfig) -> PreparedRequest {
    PreparedRequest {
        method: Method::get(),
        url: url.into(),
        headers: Vec::new(),
        body: PreparedBody::None,
        timeout_ms: Some(10_000),
        follow_redirects: true,
        trace: false,
        mode: SendMode::Direct,
        profile: None,
        secret_values: Vec::new(),
        redirect_guard: None,
        network,
    }
}

fn traced(mut r: PreparedRequest) -> PreparedRequest {
    r.trace = true;
    r
}

fn with_ca(pki: &Pki) -> NetworkConfig {
    NetworkConfig {
        ca_file: Some(pki.ca_file.clone()),
        ..NetworkConfig::default()
    }
}

async fn body(r: PreparedRequest) -> String {
    let res = DirectTransport::default()
        .send(r, CancellationToken::new())
        .await
        .unwrap();
    String::from_utf8_lossy(&res.body).into_owned()
}

// ---- ca_file ---------------------------------------------------------------

#[tokio::test]
async fn ca_file_is_trusted_direct_and_traced() {
    let pki = Pki::new();
    let addr = tls_server(&pki, false).await;
    let url = format!("https://localhost:{}/ca", addr.port());
    assert!(body(req(&url, with_ca(&pki))).await.ends_with("/ca"));
    let res = DirectTransport::default()
        .send(traced(req(&url, with_ca(&pki))), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(res.status, 200);
    assert!(
        res.timing.tls_ms.is_some(),
        "traced over TLS: {:?}",
        res.timing
    );
}

#[tokio::test]
async fn an_unknown_authority_explains_itself() {
    let pki = Pki::new();
    let addr = tls_server(&pki, false).await;
    let url = format!("https://localhost:{}/", addr.port());
    for r in [
        req(&url, NetworkConfig::default()),
        traced(req(&url, NetworkConfig::default())),
    ] {
        let err = DirectTransport::default()
            .send(r, CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err.kind, TransportErrorKind::Tls, "{err}");
        assert!(err.message.contains("unknown authority"), "{err}");
        assert!(err.message.contains("dispatch doctor"), "{err}");
    }
}

#[tokio::test]
async fn a_missing_ca_file_is_invalid_request() {
    let network = NetworkConfig {
        ca_file: Some("/nonexistent/corp-root.pem".into()),
        ..NetworkConfig::default()
    };
    let err = DirectTransport::default()
        .send(
            req("https://localhost:1/", network),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, TransportErrorKind::InvalidRequest, "{err}");
    assert!(
        err.message.contains("ca_file /nonexistent/corp-root.pem"),
        "{err}"
    );
}

// ---- proxies ---------------------------------------------------------------

fn via(proxy: &TestProxy, user: Option<(&str, &str)>, no_proxy: &[&str]) -> NetworkConfig {
    let creds = user.map(|(u, p)| format!("{u}:{p}@")).unwrap_or_default();
    NetworkConfig {
        proxy: ProxyConfig::Url {
            url: format!("http://{creds}{}", proxy.addr),
            no_proxy: no_proxy.iter().map(|s| (*s).to_owned()).collect(),
        },
        ..NetworkConfig::default()
    }
}

#[tokio::test]
async fn plain_http_goes_through_the_proxy() {
    let proxy = TestProxy::start(None).await;
    let text = body(req(
        "http://api.example.invalid/x?y=1",
        via(&proxy, None, &[]),
    ))
    .await;
    assert_eq!(text, "proxied");
    assert_eq!(
        proxy.seen(),
        ["GET http://api.example.invalid/x?y=1 HTTP/1.1"]
    );
    // The trace path hands proxied hops to the pooled client.
    let res = DirectTransport::default()
        .send(
            traced(req("http://api.example.invalid/t", via(&proxy, None, &[]))),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res.status, 200);
    assert!(!res.timing.has_phases(), "{:?}", res.timing);
}

#[tokio::test]
async fn proxy_credentials_come_from_the_url() {
    let proxy = TestProxy::start(Some(("me", "s3cret-pw"))).await;
    let res = DirectTransport::default()
        .send(
            req("http://api.example.invalid/", via(&proxy, None, &[])),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res.status, 407);
    let res = DirectTransport::default()
        .send(
            req(
                "http://api.example.invalid/",
                via(&proxy, Some(("me", "s3cret-pw")), &[]),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res.status, 200);
}

#[tokio::test]
async fn https_tunnels_through_connect_with_the_ca_file() {
    let pki = Pki::new();
    let addr = tls_server(&pki, false).await;
    let proxy = TestProxy::start(Some(("me", "pw"))).await;
    let url = format!("https://localhost:{}/tunnel", addr.port());
    let network = NetworkConfig {
        ca_file: Some(pki.ca_file.clone()),
        ..via(&proxy, Some(("me", "pw")), &[])
    };
    assert!(body(req(&url, network.clone())).await.ends_with("/tunnel"));
    assert_eq!(
        proxy.seen(),
        [format!("CONNECT localhost:{} HTTP/1.1", addr.port())]
    );
    let res = DirectTransport::default()
        .send(traced(req(&url, network)), CancellationToken::new())
        .await
        .unwrap();
    assert!(!res.timing.has_phases(), "proxied: {:?}", res.timing);
}

#[tokio::test]
async fn no_proxy_and_none_go_direct() {
    let server = MockServer::start().await;
    Mock::given(path("/direct"))
        .respond_with(ResponseTemplate::new(200).set_body_string("direct"))
        .mount(&server)
        .await;
    let url = format!("{}/direct", server.uri());
    // A proxy that isn't listening: only a bypass gets through.
    let dead = TestProxy {
        addr: "127.0.0.1:9".parse().unwrap(),
        seen: Arc::default(),
    };
    assert_eq!(
        body(req(&url, via(&dead, None, &["127.0.0.1"]))).await,
        "direct"
    );
    let err = DirectTransport::default()
        .send(
            req(&url, via(&dead, None, &["other.example"])),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, TransportErrorKind::Connect, "{err}");
    let off = NetworkConfig {
        proxy: ProxyConfig::Off,
        ..NetworkConfig::default()
    };
    assert_eq!(body(req(&url, off.clone())).await, "direct");
    let res = DirectTransport::default()
        .send(traced(req(&url, off)), CancellationToken::new())
        .await
        .unwrap();
    assert!(
        res.timing.has_phases(),
        "not proxied, so traced: {:?}",
        res.timing
    );
}

// ---- client certificates ---------------------------------------------------

#[tokio::test]
async fn mtls_with_pem_files() {
    let pki = Pki::new();
    let addr = tls_server(&pki, true).await;
    let url = format!("https://localhost:{}/m", addr.port());
    let network = NetworkConfig {
        client_identity: Some(ClientIdentity::Pem {
            cert: pki.client_cert.clone(),
            key: pki.client_key.clone(),
        }),
        ..with_ca(&pki)
    };
    assert_eq!(
        body(req(&url, network.clone())).await,
        "client=dispatcher-client /m"
    );
    let res = DirectTransport::default()
        .send(traced(req(&url, network)), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&res.body),
        "client=dispatcher-client /m"
    );
}

#[tokio::test]
async fn mtls_with_pkcs12_and_a_password_secret() {
    let pki = Pki::new();
    let addr = tls_server(&pki, true).await;
    let url = format!("https://localhost:{}/p12", addr.port());
    let p12 = pki.pkcs12("p12-pass");
    let network = |password: &str| NetworkConfig {
        client_identity: Some(ClientIdentity::Pkcs12 {
            file: p12.clone(),
            password: Some(Secret::new(password)),
        }),
        ..with_ca(&pki)
    };
    assert_eq!(
        body(req(&url, network("p12-pass"))).await,
        "client=dispatcher-client /p12"
    );
    let err = DirectTransport::default()
        .send(
            req(&url, network("bad-p12-guess")),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, TransportErrorKind::InvalidRequest, "{err}");
    assert!(err.message.contains("client_pkcs12"), "{err}");
    assert!(
        !err.message.contains("bad-p12-guess"),
        "no password in errors: {err}"
    );
}

#[tokio::test]
async fn mtls_without_a_certificate_explains_itself() {
    let pki = Pki::new();
    let addr = tls_server(&pki, true).await;
    let url = format!("https://localhost:{}/", addr.port());
    let err = DirectTransport::default()
        .send(req(&url, with_ca(&pki)), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(err.kind, TransportErrorKind::Tls, "{err}");
    assert!(err.message.contains("client certificate"), "{err}");
}

#[tokio::test]
async fn a_key_for_another_certificate_is_refused() {
    let pki = Pki::new();
    let network = NetworkConfig {
        client_identity: Some(ClientIdentity::Pem {
            cert: pki.client_cert.clone(),
            // The server's key, not the client's.
            key: pki.dir.path().join("server-key.pem"),
        }),
        ..with_ca(&pki)
    };
    let err = DirectTransport::default()
        .send(
            req("https://localhost:1/", network),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, TransportErrorKind::InvalidRequest, "{err}");
    assert!(err.message.contains("doesn't match"), "{err}");
}

// ---- network.diagnose ------------------------------------------------------

async fn diagnose(r: PreparedRequest) -> Diagnosis {
    DirectTransport::default()
        .diagnose(r, CancellationToken::new())
        .await
        .unwrap()
}

fn check<'a>(d: &'a Diagnosis, name: &str) -> &'a dispatcher_core::network::DiagnosisCheck {
    d.checks
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no {name} check in {d:#?}"))
}

#[tokio::test]
async fn diagnose_explains_an_unknown_authority_and_shows_the_chain() {
    let pki = Pki::new();
    let addr = tls_server(&pki, false).await;
    let url = format!("https://localhost:{}/", addr.port());
    let off = NetworkConfig {
        proxy: ProxyConfig::Off,
        ..NetworkConfig::default()
    };
    let d = diagnose(req(&url, off.clone())).await;
    assert!(!d.ok);
    assert_eq!(check(&d, "dns").status, CheckStatus::Ok);
    assert_eq!(check(&d, "tcp").status, CheckStatus::Ok);
    let tls = check(&d, "tls");
    assert_eq!(tls.status, CheckStatus::Fail);
    assert!(tls.summary.contains("unknown authority"), "{tls:?}");
    assert!(
        tls.summary.contains("Dispatcher network test CA"),
        "{tls:?}"
    );
    assert!(
        tls.hint.as_deref().unwrap().contains("root CA installed"),
        "{tls:?}"
    );
    assert_eq!(check(&d, "http").status, CheckStatus::Skipped);
    assert_eq!(d.chain.len(), 1);
    assert!(d.chain[0].subject.contains("localhost"), "{:?}", d.chain);

    // With the CA file, everything passes.
    let d = diagnose(req(
        &url,
        NetworkConfig {
            ca_file: Some(pki.ca_file.clone()),
            ..off
        },
    ))
    .await;
    assert!(d.ok, "{d:#?}");
    assert!(
        check(&d, "ca_file").summary.contains("1 certificate"),
        "{d:#?}"
    );
    assert!(check(&d, "tls").summary.contains("TLS 1.3"), "{d:#?}");
    assert!(check(&d, "http").summary.contains("200"), "{d:#?}");
}

#[tokio::test]
async fn diagnose_a_refused_connection() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let off = NetworkConfig {
        proxy: ProxyConfig::Off,
        ..NetworkConfig::default()
    };
    let d = diagnose(req(format!("http://127.0.0.1:{port}/"), off)).await;
    let tcp = check(&d, "tcp");
    assert_eq!(tcp.status, CheckStatus::Fail);
    assert!(tcp.summary.contains("refused"), "{tcp:?}");
    assert!(tcp.hint.as_deref().unwrap().contains("VPN"), "{tcp:?}");
    assert!(!d.ok);
}

#[tokio::test]
async fn diagnose_a_proxy_asking_for_credentials() {
    let pki = Pki::new();
    let addr = tls_server(&pki, false).await;
    let proxy = TestProxy::start(Some(("me", "pw"))).await;
    let url = format!("https://localhost:{}/", addr.port());
    let d = diagnose(req(&url, via(&proxy, None, &[]))).await;
    assert!(
        check(&d, "proxy").summary.contains(&proxy.addr.to_string()),
        "{d:#?}"
    );
    let connect = check(&d, "proxy_connect");
    assert_eq!(connect.status, CheckStatus::Fail);
    assert!(connect.summary.contains("407"), "{connect:?}");
    assert!(
        connect
            .hint
            .as_deref()
            .unwrap()
            .contains("{{proxy_password}}"),
        "{connect:?}"
    );

    let network = NetworkConfig {
        ca_file: Some(pki.ca_file.clone()),
        ..via(&proxy, Some(("me", "pw")), &[])
    };
    let d = diagnose(req(&url, network)).await;
    assert!(d.ok, "{d:#?}");
    assert!(
        check(&d, "proxy").summary.contains("with credentials"),
        "{d:#?}"
    );
    assert!(
        !format!("{d:?}").contains(":pw@"),
        "no password in the report"
    );
}

#[tokio::test]
async fn diagnose_a_server_wanting_a_client_certificate() {
    let pki = Pki::new();
    let addr = tls_server(&pki, true).await;
    let url = format!("https://localhost:{}/", addr.port());
    let d = diagnose(req(&url, with_ca(&pki))).await;
    assert!(!d.ok, "{d:#?}");
    let tls = check(&d, "tls");
    let text = format!(
        "{} {}",
        tls.summary,
        tls.hint.as_deref().unwrap_or_default()
    );
    assert!(text.contains("client certificate"), "{d:#?}");

    let network = NetworkConfig {
        client_identity: Some(ClientIdentity::Pem {
            cert: pki.client_cert.clone(),
            key: pki.client_key.clone(),
        }),
        ..with_ca(&pki)
    };
    let d = diagnose(req(&url, network)).await;
    assert!(d.ok, "{d:#?}");
    assert!(
        check(&d, "client_cert")
            .summary
            .contains("dispatcher-client"),
        "{d:#?}"
    );
}

#[tokio::test]
async fn diagnose_without_a_url_checks_the_files() {
    let d = diagnose(req(
        "",
        NetworkConfig {
            ca_file: Some("/nonexistent/root.pem".into()),
            ..NetworkConfig::default()
        },
    ))
    .await;
    assert!(!d.ok);
    assert_eq!(check(&d, "ca_file").status, CheckStatus::Fail);
    assert!(
        check(&d, "proxy").summary.contains("system default"),
        "{d:#?}"
    );
    assert!(d.checks.iter().all(|c| c.name != "dns"), "{d:#?}");
}

// ---- servers ---------------------------------------------------------------

/// A tiny HTTP proxy: tunnels `CONNECT`s, answers plain requests itself
/// with `proxied`, and requires Basic credentials when given some.
struct TestProxy {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
}

impl TestProxy {
    async fn start(credentials: Option<(&str, &str)>) -> Self {
        let expected = credentials.map(|(u, p)| {
            format!(
                "basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"))
            )
            .to_ascii_lowercase()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let expected = expected.clone();
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if tcp.read(&mut byte).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(byte[0]);
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let mut lines = head.split("\r\n");
                    let request_line = lines.next().unwrap_or_default().to_owned();
                    let auth = lines
                        .filter_map(|l| l.split_once(':'))
                        .find(|(n, _)| n.eq_ignore_ascii_case("proxy-authorization"))
                        .map(|(_, v)| v.trim().to_ascii_lowercase());
                    if expected.is_some() && auth != expected {
                        let _ = tcp
                            .write_all(
                                b"HTTP/1.1 407 Proxy Authentication Required\r\n\
                                  Proxy-Authenticate: Basic realm=\"test\"\r\n\
                                  Content-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    log.lock().unwrap().push(request_line.clone());
                    if let Some(target) = request_line
                        .strip_prefix("CONNECT ")
                        .and_then(|rest| rest.split(' ').next())
                    {
                        let Ok(mut upstream) = tokio::net::TcpStream::connect(target).await else {
                            let _ = tcp.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                            return;
                        };
                        let _ = tcp
                            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                            .await;
                        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut upstream).await;
                    } else {
                        let _ = tcp
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nproxied",
                            )
                            .await;
                    }
                });
            }
        });
        Self { addr, seen }
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

/// A throwaway CA, a server certificate for `localhost` and a client
/// certificate (`CN=dispatcher-client`), written as PEM files (and a
/// PKCS#12 on demand) in a temp directory. Valid from yesterday for 30
/// days (macOS refuses longer-lived server certificates).
struct Pki {
    dir: tempfile::TempDir,
    ca_der: CertificateDer<'static>,
    ca_file: PathBuf,
    leaf_der: CertificateDer<'static>,
    leaf_key: Vec<u8>,
    client_der: CertificateDer<'static>,
    client_key_der: Vec<u8>,
    client_cert: PathBuf,
    client_key: PathBuf,
}

fn pem(label: &str, der: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let lines: Vec<&str> = b64
        .as_bytes()
        .chunks(64)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect();
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        lines.join("\n")
    )
}

fn write(dir: &Path, name: &str, contents: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, contents).unwrap();
    path
}

impl Pki {
    fn new() -> Self {
        let date = |offset: i64| {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let days = i64::try_from(secs / 86_400).unwrap() + offset;
            let (y, m, d) = civil_from_days(days);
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
            .push(DnType::CommonName, "Dispatcher network test CA");
        ca_params.not_before = yesterday;
        ca_params.not_after = next_month;
        let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();

        let leaf = |names: Vec<String>, cn: &str, purpose: ExtendedKeyUsagePurpose| {
            let mut params = CertificateParams::new(names).unwrap();
            params.distinguished_name.push(DnType::CommonName, cn);
            params.extended_key_usages = vec![purpose];
            params.key_usages = vec![
                KeyUsagePurpose::DigitalSignature,
                KeyUsagePurpose::KeyEncipherment,
            ];
            params.not_before = yesterday;
            params.not_after = next_month;
            let key = KeyPair::generate().unwrap();
            let cert = params.signed_by(&key, &ca).unwrap();
            (cert.der().clone(), key.serialize_der())
        };
        let (leaf_der, leaf_key) = leaf(
            vec!["localhost".into(), "127.0.0.1".into()],
            "localhost",
            ExtendedKeyUsagePurpose::ServerAuth,
        );
        let (client_der, client_key_der) = leaf(
            Vec::new(),
            "dispatcher-client",
            ExtendedKeyUsagePurpose::ClientAuth,
        );

        let dir = tempfile::tempdir().unwrap();
        let ca_file = write(dir.path(), "ca.pem", &pem("CERTIFICATE", ca.der()));
        let client_cert = write(dir.path(), "client.pem", &pem("CERTIFICATE", &client_der));
        let client_key = write(
            dir.path(),
            "client-key.pem",
            &pem("PRIVATE KEY", &client_key_der),
        );
        write(dir.path(), "server-key.pem", &pem("PRIVATE KEY", &leaf_key));
        Self {
            dir,
            ca_der: ca.der().clone(),
            ca_file,
            leaf_der,
            leaf_key,
            client_der,
            client_key_der,
            client_cert,
            client_key,
        }
    }

    /// The client certificate and key as a PKCS#12 file.
    fn pkcs12(&self, password: &str) -> PathBuf {
        let chain = p12_keystore::PrivateKeyChain::new(
            p12_keystore::LocalKeyId(vec![1]),
            p12_keystore::PrivateKey::from_der(&self.client_key_der).unwrap(),
            [p12_keystore::Certificate::from_der(&self.client_der).unwrap()],
        );
        let mut store = p12_keystore::KeyStore::new();
        store.add_entry(
            "client",
            p12_keystore::KeyStoreEntry::PrivateKeyChain(chain),
        );
        let bytes = store.writer(password).write().unwrap();
        let path = self.dir.path().join("client.p12");
        std::fs::write(&path, bytes).unwrap();
        path
    }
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

/// A TLS server (HTTP/1.1) answering `<path>`, or with `mtls`, requiring a
/// client certificate from the CA and answering `client=<CN> <path>`.
async fn tls_server(pki: &Pki, mtls: bool) -> SocketAddr {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap();
    let builder = if mtls {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(pki.ca_der.clone()).unwrap();
        let verifier =
            rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .unwrap();
        builder.with_client_cert_verifier(verifier)
    } else {
        builder.with_no_client_auth()
    };
    let mut config = builder
        .with_single_cert(
            vec![pki.leaf_der.clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pki.leaf_key.clone())),
        )
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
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
                let client = tls
                    .get_ref()
                    .1
                    .peer_certificates()
                    .and_then(|c| c.first())
                    .map(|_| "client=dispatcher-client ".to_owned())
                    .unwrap_or_default();
                let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let body = format!("{client}{}", req.uri().path());
                    async move {
                        Ok::<_, Infallible>(hyper::Response::new(Full::new(Bytes::from(body))))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
                let _ = TokioExecutor::new();
            });
        }
    });
    addr
}
