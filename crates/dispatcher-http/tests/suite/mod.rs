//! The tests every transport of this crate must pass: the shared engine's
//! semantics (redirects, timeouts, errors, bodies, timing) seen through
//! each client. `transport_suite!(make, mode)` expands to the tests.

#![allow(dead_code)]

pub use std::io::Write;
pub use std::time::{Duration, Instant};

pub use dispatcher_core::action::CancellationToken;
pub use dispatcher_core::model::{Method, SendMode};
pub use dispatcher_core::transport::{
    Header, PreparedBody, PreparedRequest, Transport, TransportError, TransportErrorKind,
    TransportResponse,
};
pub use dispatcher_http::MAX_REDIRECTS;
pub use wiremock::matchers::{method, path};
pub use wiremock::{Mock, MockServer, ResponseTemplate};

pub fn req_in(mode: SendMode, m: &str, url: impl Into<String>) -> PreparedRequest {
    PreparedRequest {
        method: Method::new(m).unwrap(),
        url: url.into(),
        headers: Vec::new(),
        body: PreparedBody::None,
        timeout_ms: None,
        follow_redirects: true,
        trace: false,
        mode,
        profile: None,
        secret_values: Vec::new(),
        redirect_guard: None,
        network: Default::default(),
    }
}

pub fn h(name: &str, value: &str) -> Header {
    Header {
        name: name.into(),
        value: value.into(),
    }
}

pub fn with_body(
    mut r: PreparedRequest,
    content_type: &str,
    body: &'static [u8],
) -> PreparedRequest {
    r.headers.push(h("Content-Type", content_type));
    r.body = PreparedBody::Bytes(bytes::Bytes::from_static(body));
    r
}

pub async fn ok(server: &MockServer, status: u16, route: &str) {
    Mock::given(path(route))
        .respond_with(ResponseTemplate::new(status).set_body_string("ok"))
        .mount(server)
        .await;
}

pub async fn redirect(server: &MockServer, status: u16, route: &str, location: &str) {
    Mock::given(path(route))
        .respond_with(ResponseTemplate::new(status).insert_header("location", location))
        .mount(server)
        .await;
}

pub async fn requests_to(server: &MockServer, route: &str) -> Vec<wiremock::Request> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path() == route)
        .collect()
}

/// The shared tests, for the transport `$make` builds and the mode it sends.
/// Expects `use suite::*;` in the calling file.
#[macro_export]
macro_rules! transport_suite {
    ($make:expr, $mode:expr) => {
        fn transport() -> impl Transport {
            $make
        }

        fn req(m: &str, url: impl Into<String>) -> PreparedRequest {
            req_in($mode, m, url)
        }

        async fn send(r: PreparedRequest) -> Result<TransportResponse, TransportError> {
            transport().send(r, CancellationToken::new()).await
        }

        #[tokio::test]
        async fn sends_each_method() {
            let server = MockServer::start().await;
            for m in ["GET", "POST", "PUT", "PATCH", "DELETE", "PURGE"] {
                Mock::given(method(m))
                    .and(path("/m"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(m))
                    .mount(&server)
                    .await;
            }
            for m in ["GET", "POST", "PUT", "PATCH", "DELETE", "PURGE"] {
                let res = send(req(m, format!("{}/m", server.uri()))).await.unwrap();
                assert_eq!(res.status, 200, "{m}");
                assert_eq!(&res.body[..], m.as_bytes());
            }
        }

        #[tokio::test]
        async fn response_fields() {
            let server = MockServer::start().await;
            Mock::given(path("/r"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .append_header("x-multi", "1")
                        .append_header("x-multi", "2")
                        .set_body_string("hello"),
                )
                .mount(&server)
                .await;
            let res = send(req("GET", format!("{}/r", server.uri())))
                .await
                .unwrap();
            assert_eq!(res.http_version, "HTTP/1.1");
            assert_eq!(res.url, format!("{}/r", server.uri()));
            assert_eq!(
                res.remote_addr.as_deref(),
                Some(server.address().to_string().as_str())
            );
            let multi: Vec<_> = res
                .headers
                .iter()
                .filter(|h| h.name == "x-multi")
                .map(|h| h.value.as_str())
                .collect();
            assert_eq!(multi, ["1", "2"]);
            assert_eq!(&res.body[..], b"hello");
            assert!(res.redirects.is_empty());
        }

        #[tokio::test]
        async fn query_in_url_is_preserved() {
            let server = MockServer::start().await;
            ok(&server, 200, "/q").await;
            let url = format!("{}/q?a=1&b=two%20words&a=3", server.uri());
            send(req("GET", url)).await.unwrap();
            let got = requests_to(&server, "/q").await;
            assert_eq!(got[0].url.query(), Some("a=1&b=two%20words&a=3"));
        }

        #[tokio::test]
        async fn bodies_arrive_byte_exact() {
            let server = MockServer::start().await;
            ok(&server, 200, "/b").await;
            let cases: [(&str, &str, &'static [u8]); 3] = [
                (
                    "POST",
                    "application/json",
                    br#"{"name":"Ada","tags":["x","y"],"n":1.50}"#,
                ),
                (
                    "PUT",
                    "text/plain; charset=utf-8",
                    "héllo\r\nworld ✓".as_bytes(),
                ),
                (
                    "PATCH",
                    "application/x-www-form-urlencoded",
                    b"a=1&b=x+y&c=%26%3D",
                ),
            ];
            for (m, ct, body) in cases {
                let r = with_body(req(m, format!("{}/b", server.uri())), ct, body);
                send(r).await.unwrap();
            }
            let got = requests_to(&server, "/b").await;
            assert_eq!(got.len(), 3);
            for ((m, ct, body), got) in cases.iter().zip(&got) {
                assert_eq!(got.method.as_str(), *m);
                assert_eq!(got.headers.get("content-type").unwrap(), ct);
                assert_eq!(&got.body[..], *body);
            }
        }

        #[tokio::test]
        async fn error_statuses_are_responses() {
            let server = MockServer::start().await;
            ok(&server, 404, "/404").await;
            ok(&server, 503, "/503").await;
            let a = send(req("GET", format!("{}/404", server.uri()))).await;
            let b = send(req("GET", format!("{}/503", server.uri()))).await;
            assert_eq!(a.unwrap().status, 404);
            assert_eq!(b.unwrap().status, 503);
        }

        #[tokio::test]
        async fn redirect_chain_recorded() {
            let server = MockServer::start().await;
            let base = server.uri();
            redirect(&server, 302, "/a", "/b").await;
            redirect(&server, 301, "/b", &format!("{base}/c?x=1")).await;
            redirect(&server, 308, "/c", "d").await;
            ok(&server, 200, "/d").await;

            let res = send(req("GET", format!("{base}/a"))).await.unwrap();
            assert_eq!(res.status, 200);
            assert_eq!(res.url, format!("{base}/d"));
            let hops: Vec<_> = res
                .redirects
                .iter()
                .map(|h| (h.status, h.url.clone(), h.location.clone()))
                .collect();
            let expected = [
                (302, format!("{base}/a"), format!("{base}/b")),
                (301, format!("{base}/b"), format!("{base}/c?x=1")),
                (308, format!("{base}/c?x=1"), format!("{base}/d")),
            ];
            assert_eq!(hops, expected);
        }

        #[tokio::test]
        async fn redirects_off_returns_the_redirect() {
            let server = MockServer::start().await;
            redirect(&server, 302, "/a", "/b").await;
            ok(&server, 200, "/b").await;
            let mut r = req("GET", format!("{}/a", server.uri()));
            r.follow_redirects = false;
            let res = send(r).await.unwrap();
            assert_eq!(res.status, 302);
            assert!(res.redirects.is_empty());
            assert!(
                res.headers
                    .iter()
                    .any(|h| h.name == "location" && h.value == "/b")
            );
            assert!(requests_to(&server, "/b").await.is_empty());
        }

        #[tokio::test]
        async fn see_other_switches_to_get_without_body() {
            let server = MockServer::start().await;
            redirect(&server, 303, "/submit", "/result").await;
            ok(&server, 200, "/result").await;
            let r = with_body(
                req("POST", format!("{}/submit", server.uri())),
                "application/json",
                b"{\"a\":1}",
            );
            let res = send(r).await.unwrap();
            assert_eq!(res.status, 200);
            let got = &requests_to(&server, "/result").await[0];
            assert_eq!(got.method.as_str(), "GET");
            assert!(got.body.is_empty());
            assert!(got.headers.get("content-type").is_none());
        }

        #[tokio::test]
        async fn temporary_redirect_keeps_method_and_body() {
            let server = MockServer::start().await;
            redirect(&server, 307, "/submit", "/again").await;
            ok(&server, 200, "/again").await;
            let r = with_body(
                req("PUT", format!("{}/submit", server.uri())),
                "text/plain",
                b"payload",
            );
            send(r).await.unwrap();
            let got = &requests_to(&server, "/again").await[0];
            assert_eq!(got.method.as_str(), "PUT");
            assert_eq!(&got.body[..], b"payload");
            assert_eq!(got.headers.get("content-type").unwrap(), "text/plain");
        }

        #[tokio::test]
        async fn authorization_stripped_cross_origin_only() {
            let a = MockServer::start().await;
            let b = MockServer::start().await;
            redirect(&a, 302, "/same", "/same-final").await;
            ok(&a, 200, "/same-final").await;
            redirect(&a, 307, "/cross", &format!("{}/land", b.uri())).await;
            ok(&b, 200, "/land").await;

            for p in ["/same", "/cross"] {
                let mut r = req("GET", format!("{}{p}", a.uri()));
                r.headers = vec![h("Authorization", "Bearer t0ken"), h("X-Keep", "yes")];
                assert_eq!(send(r).await.unwrap().status, 200);
            }

            let same = &requests_to(&a, "/same-final").await[0];
            assert_eq!(same.headers.get("authorization").unwrap(), "Bearer t0ken");
            let cross = &requests_to(&b, "/land").await[0];
            assert!(cross.headers.get("authorization").is_none());
            assert_eq!(cross.headers.get("x-keep").unwrap(), "yes");
        }

        #[tokio::test]
        async fn secret_headers_stay_with_their_origin() {
            let a = MockServer::start().await;
            let b = MockServer::start().await;
            redirect(&a, 307, "/cross", &format!("{}/land", b.uri())).await;
            ok(&b, 200, "/land").await;
            let mut r = req("GET", format!("{}/cross", a.uri()));
            r.headers = vec![h("X-Api-Key", "k-secret-value-123"), h("X-Keep", "yes")];
            r.secret_values = vec!["secret-value-123".into()];
            assert_eq!(send(r).await.unwrap().status, 200);
            let cross = &requests_to(&b, "/land").await[0];
            assert!(cross.headers.get("x-api-key").is_none());
            assert_eq!(cross.headers.get("x-keep").unwrap(), "yes");
        }

        #[tokio::test]
        async fn bodies_with_secrets_dont_follow_307_cross_origin() {
            let a = MockServer::start().await;
            let b = MockServer::start().await;
            redirect(&a, 307, "/cross", &format!("{}/land", b.uri())).await;
            redirect(&a, 307, "/same", "/same-land").await;
            ok(&b, 200, "/land").await;
            ok(&a, 200, "/same-land").await;
            let secret_body = |p: &str| {
                let mut r = with_body(
                    req("POST", format!("{}{p}", a.uri())),
                    "application/json",
                    b"{\"token\":\"secret-value-123\"}",
                );
                r.secret_values = vec!["secret-value-123".into()];
                r
            };
            let res = send(secret_body("/cross")).await.unwrap();
            assert_eq!(res.status, 307);
            assert!(requests_to(&b, "/land").await.is_empty());
            // Same origin: followed.
            assert_eq!(send(secret_body("/same")).await.unwrap().status, 200);
            // No secret in the body: followed cross-origin.
            let r = with_body(
                req("POST", format!("{}/cross", a.uri())),
                "text/plain",
                b"hello",
            );
            assert_eq!(send(r).await.unwrap().status, 200);
        }

        #[tokio::test]
        async fn redirect_guard_stops_at_another_host() {
            let a = MockServer::start().await;
            let b = MockServer::start().await;
            // Another host name for b (both listen on 127.0.0.1).
            let other = format!("http://localhost:{}/land", b.address().port());
            redirect(&a, 302, "/go", &other).await;
            ok(&b, 200, "/land").await;

            let mut r = req("GET", format!("{}/go", a.uri()));
            r.redirect_guard = Some(dispatcher_core::transport::RedirectGuard::new(|_, url| {
                if url.starts_with("http://localhost:") {
                    Err("needs approval".into())
                } else {
                    Ok(())
                }
            }));
            let res = send(r).await.unwrap();
            assert_eq!(res.status, 302);
            assert!(res.redirects.is_empty());
            assert!(requests_to(&b, "/land").await.is_empty());

            let mut r = req("GET", format!("{}/go", a.uri()));
            r.redirect_guard = Some(dispatcher_core::transport::RedirectGuard::new(
                |_, _| Ok(()),
            ));
            assert_eq!(send(r).await.unwrap().status, 200);
        }

        #[tokio::test]
        async fn redirect_loop_is_too_many_redirects() {
            let server = MockServer::start().await;
            redirect(&server, 302, "/loop", "/loop").await;
            let err = send(req("GET", format!("{}/loop", server.uri())))
                .await
                .unwrap_err();
            assert_eq!(err.kind, TransportErrorKind::TooManyRedirects);
            assert_eq!(requests_to(&server, "/loop").await.len(), MAX_REDIRECTS + 1);
        }

        #[tokio::test]
        async fn concurrent_redirect_chains_keep_their_own_hops() {
            let server = MockServer::start().await;
            for chain in 0..8usize {
                for step in 0..chain {
                    redirect(
                        &server,
                        302,
                        &format!("/c{chain}/{step}"),
                        &format!("/c{chain}/{}", step + 1),
                    )
                    .await;
                }
                Mock::given(path(format!("/c{chain}/{chain}")))
                    .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(20)))
                    .mount(&server)
                    .await;
            }
            let transport = transport();
            let sends = (0..8usize).map(|chain| {
                let url = format!("{}/c{chain}/0", server.uri());
                transport.send(req("GET", url), CancellationToken::new())
            });
            let results = futures::future::join_all(sends).await;
            for (chain, res) in results.into_iter().enumerate() {
                let res = res.unwrap();
                assert_eq!(res.redirects.len(), chain);
                for (step, hop) in res.redirects.iter().enumerate() {
                    assert!(hop.url.ends_with(&format!("/c{chain}/{step}")), "{hop:?}");
                    assert!(
                        hop.location.ends_with(&format!("/c{chain}/{}", step + 1)),
                        "{hop:?}"
                    );
                }
            }
        }

        #[tokio::test]
        async fn timeout() {
            let server = MockServer::start().await;
            Mock::given(path("/slow"))
                .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
                .mount(&server)
                .await;
            let mut r = req("GET", format!("{}/slow", server.uri()));
            r.timeout_ms = Some(200);
            let started = Instant::now();
            let err = send(r).await.unwrap_err();
            assert_eq!(err.kind, TransportErrorKind::Timeout, "{err}");
            assert!(started.elapsed() < Duration::from_secs(3));
        }

        #[tokio::test]
        async fn connection_refused_is_connect() {
            let port = {
                let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                l.local_addr().unwrap().port()
            };
            let mut r = req("GET", format!("http://127.0.0.1:{port}/?key=hunter2"));
            r.secret_values = vec!["hunter2".into()];
            let err = send(r).await.unwrap_err();
            assert_eq!(err.kind, TransportErrorKind::Connect, "{err}");
            assert!(!err.message.contains("hunter2"), "{err}");
        }

        #[tokio::test]
        async fn unresolvable_host_is_dns() {
            let err = send(req("GET", "http://dispatcher-test.invalid/"))
                .await
                .unwrap_err();
            assert_eq!(err.kind, TransportErrorKind::Dns, "{err}");
        }

        #[tokio::test]
        async fn tls_handshake_failure_is_tls() {
            // A plain-HTTP server can't complete a TLS handshake.
            let server = MockServer::start().await;
            let url = format!("https://{}/", server.address());
            let err = send(req("GET", url)).await.unwrap_err();
            assert_eq!(err.kind, TransportErrorKind::Tls, "{err}");
        }

        #[tokio::test]
        async fn invalid_requests() {
            let err = send(req("GET", "not a url")).await.unwrap_err();
            assert_eq!(err.kind, TransportErrorKind::InvalidRequest);
            let err = send(req("GET", "ftp://example.com/")).await.unwrap_err();
            assert_eq!(err.kind, TransportErrorKind::InvalidRequest);
            let mut r = req("GET", "http://127.0.0.1:1/");
            r.headers = vec![h("bad header", "x")];
            let err = send(r).await.unwrap_err();
            assert_eq!(err.kind, TransportErrorKind::InvalidRequest);
        }

        #[tokio::test]
        async fn cancellation() {
            let server = MockServer::start().await;
            Mock::given(path("/slow"))
                .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
                .mount(&server)
                .await;
            let cancel = CancellationToken::new();
            let trigger = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                trigger.cancel();
            });
            let started = Instant::now();
            let err = transport()
                .send(req("GET", format!("{}/slow", server.uri())), cancel)
                .await
                .unwrap_err();
            assert_eq!(err.kind, TransportErrorKind::Cancelled);
            assert!(started.elapsed() < Duration::from_secs(2));
        }

        #[tokio::test]
        async fn gzip_body_is_decoded() {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(b"hello, compressed world").unwrap();
            let gz = enc.finish().unwrap();
            let server = MockServer::start().await;
            Mock::given(path("/gz"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-encoding", "gzip")
                        .set_body_raw(gz, "text/plain"),
                )
                .mount(&server)
                .await;
            let res = send(req("GET", format!("{}/gz", server.uri())))
                .await
                .unwrap();
            assert_eq!(&res.body[..], b"hello, compressed world");
        }

        #[tokio::test]
        async fn timing_is_ordered() {
            let server = MockServer::start().await;
            Mock::given(path("/t"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string("x")
                        .set_delay(Duration::from_millis(30)),
                )
                .mount(&server)
                .await;
            let res = send(req("GET", format!("{}/t", server.uri())))
                .await
                .unwrap();
            let t = res.timing;
            let ttfb = t.ttfb_ms.unwrap();
            let download = t.download_ms.unwrap();
            assert!(ttfb >= 30.0, "{t:?}");
            assert!(ttfb <= t.total_ms && download <= t.total_ms, "{t:?}");
            assert!(download >= 0.0);
        }
    };
}
