//! `DirectTransport` against local wiremock servers.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod suite;

use dispatcher_core::transport::Transports;
use dispatcher_http::{DEFAULT_USER_AGENT, DirectConfig, DirectTransport};
use suite::*;

transport_suite!(DirectTransport::default(), SendMode::Direct);

#[tokio::test]
async fn duplicate_headers_in_order_and_default_user_agent() {
    let server = MockServer::start().await;
    ok(&server, 200, "/h").await;
    let mut r = req("GET", format!("{}/h", server.uri()));
    r.headers = vec![h("X-Dup", "first"), h("X-Other", "o"), h("x-dup", "second")];
    send(r).await.unwrap();

    let got = &requests_to(&server, "/h").await[0];
    let dup: Vec<_> = got
        .headers
        .get_all("x-dup")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(dup, ["first", "second"]);
    assert_eq!(got.headers.get("x-other").unwrap(), "o");
    assert_eq!(got.headers.get("user-agent").unwrap(), DEFAULT_USER_AGENT);
}

#[tokio::test]
async fn request_user_agent_wins() {
    let server = MockServer::start().await;
    ok(&server, 200, "/ua").await;
    let mut r = req("GET", format!("{}/ua", server.uri()));
    r.headers = vec![h("user-agent", "mine/1")];
    send(r).await.unwrap();
    let t = DirectTransport::new(DirectConfig {
        user_agent: Some("configured/2".into()),
        ..DirectConfig::default()
    });
    t.send(
        req("GET", format!("{}/ua", server.uri())),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    let got = requests_to(&server, "/ua").await;
    assert_eq!(got[0].headers.get("user-agent").unwrap(), "mine/1");
    assert_eq!(got[1].headers.get("user-agent").unwrap(), "configured/2");
}

#[tokio::test]
async fn body_size_cap() {
    let server = MockServer::start().await;
    Mock::given(path("/big"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; 100]))
        .mount(&server)
        .await;
    let t = DirectTransport::new(DirectConfig {
        max_body_bytes: 10,
        ..DirectConfig::default()
    });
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
fn install_registers_direct() {
    let transports = Transports::new();
    dispatcher_http::install(&transports);
    assert_eq!(
        transports.get(SendMode::Direct).unwrap().mode(),
        SendMode::Direct
    );
    assert!(transports.get(SendMode::InPage).is_err());
    assert_eq!(
        transports.get(SendMode::Impersonated).is_ok(),
        dispatcher_http::IMPERSONATE
    );
}
