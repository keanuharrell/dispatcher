//! `ImpersonatedTransport` against local wiremock servers: the shared suite
//! (same semantics as the direct transport), plus what impersonation adds.
//! wiremock speaks plain HTTP, so the TLS fingerprint itself is checked by
//! the ignored `fingerprint_matches_the_profile` test against a public echo
//! service.

#![cfg(feature = "impersonate")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod suite;

use dispatcher_http::{ImpersonateConfig, ImpersonatedTransport, profiles};
use suite::*;

transport_suite!(ImpersonatedTransport::default(), SendMode::Impersonated);

fn with_profile(mut r: PreparedRequest, profile: &str) -> PreparedRequest {
    r.profile = Some(profile.into());
    r
}

#[tokio::test]
async fn browser_headers_and_request_headers_win() {
    let server = MockServer::start().await;
    ok(&server, 200, "/h").await;
    let url = format!("{}/h", server.uri());

    send(req("GET", &url)).await.unwrap();
    send(with_profile(req("GET", &url), "firefox"))
        .await
        .unwrap();
    let mut r = with_profile(req("GET", &url), "chrome_149");
    r.headers = vec![h("User-Agent", "mine/1"), h("Accept", "application/json")];
    send(r).await.unwrap();

    let got = requests_to(&server, "/h").await;
    let ua = |i: usize| got[i].headers.get("user-agent").unwrap().to_str().unwrap();
    // The default profile is Chrome: its user agent and client hints.
    assert!(ua(0).contains("Chrome/"), "{}", ua(0));
    assert!(got[0].headers.get("sec-ch-ua").is_some());
    assert!(!ua(0).contains("dispatcher"), "no Dispatcher user agent");
    assert!(ua(1).contains("Firefox/"), "{}", ua(1));
    // The request's own headers replace the profile's by name.
    assert_eq!(ua(2), "mine/1");
    assert_eq!(got[2].headers.get("accept").unwrap(), "application/json");
}

#[tokio::test]
async fn unknown_profile_is_invalid_request() {
    let r = with_profile(req("GET", "http://127.0.0.1:1/"), "netscape_4");
    let err = send(r).await.unwrap_err();
    assert_eq!(err.kind, TransportErrorKind::InvalidRequest, "{err}");
    assert!(err.message.contains("netscape_4"), "{err}");
}

#[tokio::test]
async fn body_size_cap() {
    let server = MockServer::start().await;
    Mock::given(path("/big"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; 100]))
        .mount(&server)
        .await;
    let t = ImpersonatedTransport::new(ImpersonateConfig { max_body_bytes: 10 });
    let err = t
        .send(
            req("GET", format!("{}/big", server.uri())),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, TransportErrorKind::Other);
    assert!(err.message.contains("limit"), "{err}");
}

#[test]
fn transport_lists_its_profiles() {
    let t = ImpersonatedTransport::default();
    assert_eq!(t.default_profile().as_deref(), Some("chrome"));
    let listed = t.profiles();
    assert_eq!(listed, profiles());
    assert_eq!(listed[0].name, "chrome");
}

/// Checks the TLS and HTTP/2 fingerprint against a public echo service.
/// Real network: run with
/// `DISPATCHER_FINGERPRINT_URL=https://tls.peet.ws/api/all cargo test -p dispatcher-http --features impersonate -- --ignored`.
#[tokio::test]
#[ignore = "real network; set DISPATCHER_FINGERPRINT_URL"]
async fn fingerprint_matches_the_profile() {
    let Ok(url) = std::env::var("DISPATCHER_FINGERPRINT_URL") else {
        eprintln!("DISPATCHER_FINGERPRINT_URL is not set; skipping");
        return;
    };
    let res = send(with_profile(req("GET", &url), "chrome"))
        .await
        .unwrap();
    assert_eq!(res.status, 200);
    assert_eq!(res.http_version, "HTTP/2");
    let body = String::from_utf8_lossy(&res.body).to_lowercase();
    // tls.peet.ws reports the JA4 and the HTTP/2 Akamai fingerprint; any
    // echo service names the client hello's GREASE and ALPN values.
    assert!(body.contains("chrome"), "{body}");
    assert!(body.contains("h2"), "{body}");
}
