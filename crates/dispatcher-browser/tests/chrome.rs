//! Agent browsing against a real headless Chrome. Ignored by default; run
//! with `DISPATCHER_TEST_CHROME=1 cargo test -p dispatcher-browser --test
//! chrome -- --ignored` (`$DISPATCHER_CHROME` picks the executable). It
//! serves a page on 127.0.0.1 and checks that no Chrome is left behind.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use dispatcher_browser::{BrowserOptions, BrowserPolicy};
use dispatcher_core::action::{
    ActionError, ApprovalBroker, Caller, ErrorCode, InteractivePolicy, Invocation, Registry,
};
use dispatcher_core::secrets::{MemorySecretStore, SecretStore};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PAGE: &str = r#"<!doctype html><html><head><title>Fixture</title></head><body>
<h1>Hello fixture</h1>
<p>Some text for the snapshot.</p>
<label>Email <input id="email" type="email" autocomplete="email"></label>
<label>Password <input id="pw" type="password" autocomplete="current-password"></label>
<a href="/second">Second page</a>
<script>fetch('/api/items', {method: 'POST', headers: {'Content-Type': 'application/json'}, body: '{"q":1}'});</script>
</body></html>"#;

/// A tiny HTTP server: `/` the page, `/second` another, `/api/*` JSON.
async fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let (ct, body) = if path.starts_with("/api/") {
                    (
                        "application/json",
                        r#"{"items":[1,2],"token":"s3cret"}"#.to_owned(),
                    )
                } else if path == "/second" {
                    (
                        "text/html",
                        "<title>Second</title><h1>Second page</h1>".to_owned(),
                    )
                } else {
                    ("text/html", PAGE.to_owned())
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

fn cli() -> Caller {
    Caller::Cli {
        client: "test".into(),
    }
}

async fn call(registry: &Registry, action: &str, input: Value) -> Result<Value, ActionError> {
    registry.invoke(Invocation::new(action, input, cli())).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "starts a real Chrome; set DISPATCHER_TEST_CHROME=1 and pass --ignored"]
async fn drives_a_real_headless_chrome() {
    if std::env::var_os("DISPATCHER_TEST_CHROME").is_none() {
        eprintln!("DISPATCHER_TEST_CHROME is not set; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut builder = Registry::builder().approvals(ApprovalBroker::interactive());
    builder.insert_service::<Arc<dyn SecretStore>>(Arc::new(MemorySecretStore::new()));
    dispatcher_core::actions::register(&mut builder).unwrap();
    let bridge = dispatcher_browser::register(
        &mut builder,
        BrowserOptions {
            config_path: Some(dir.path().join("browser.toml")),
            audit: None,
            native_host: Default::default(),
            agent_browsing: Some(true),
        },
    )
    .unwrap();
    let policy = BrowserPolicy::new(Arc::new(InteractivePolicy::new()), Arc::clone(&bridge));
    let registry = builder.policy(policy).build();
    dispatcher_browser::bind(&registry, tokio::runtime::Handle::current());
    let data = dir.path().join("dispatcher-test-data");
    bridge.cdp().set_data_dir(Some(data.clone()));

    let port = serve().await;
    let base = format!("http://127.0.0.1:{port}");
    let started = call(
        &registry,
        "browser.session.start",
        json!({"headless": true}),
    )
    .await
    .unwrap();
    assert!(started["browser_version"].as_str().unwrap().contains('/'));
    call(&registry, "browser.capture.start", json!({}))
        .await
        .unwrap();

    let nav = call(
        &registry,
        "browser.navigate",
        json!({"url": format!("{base}/")}),
    )
    .await
    .unwrap();
    assert_eq!(nav["title"], "Fixture");
    assert_eq!(nav["status"], 200);

    let snap = call(&registry, "browser.snapshot", json!({}))
        .await
        .unwrap();
    let text = snap["snapshot"].as_str().unwrap().to_owned();
    eprintln!("{text}");
    assert!(text.contains("Hello fixture"), "{text}");
    let find_ref = |needle: &str| -> String {
        let line = text
            .lines()
            .find(|l| l.contains(needle) && l.contains("[ref="))
            .unwrap_or_else(|| panic!("no {needle} in {text}"));
        let start = line.find("[ref=").unwrap() + 5;
        line[start..].split(']').next().unwrap().to_owned()
    };

    let email = find_ref("Email");
    call(
        &registry,
        "browser.type",
        json!({"ref": email, "text": "ada@example.com"}),
    )
    .await
    .unwrap();
    let password = find_ref("Password");
    let err = call(
        &registry,
        "browser.type",
        json!({"ref": password, "text": "hunter2"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    let value = call(
        &registry,
        "browser.eval",
        json!({"expression": "document.getElementById('email').value"}),
    )
    .await
    .unwrap();
    assert_eq!(value["value"], "ada@example.com");

    let shot = call(&registry, "browser.screenshot", json!({}))
        .await
        .unwrap();
    assert!(shot["bytes"].as_u64().unwrap() > 100);

    // The page's own fetch was captured with its response body, masked.
    let captures = call(&registry, "browser.captures", json!({}))
        .await
        .unwrap();
    let c = captures["captures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["url"].as_str().unwrap().ends_with("/api/items"))
        .unwrap_or_else(|| panic!("no capture: {captures}"));
    assert_eq!(c["source"], "cdp:s1");
    assert!(c["response_body"].as_str().unwrap().contains("items"));
    assert!(!captures.to_string().contains("s3cret"));

    let link = find_ref("Second page");
    let clicked = call(&registry, "browser.click", json!({"ref": link}))
        .await
        .unwrap();
    assert_eq!(clicked["navigated"], true);
    call(
        &registry,
        "browser.wait_for",
        json!({"text": "Second page"}),
    )
    .await
    .unwrap();

    call(&registry, "browser.session.stop", json!({}))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let left = std::process::Command::new("pgrep")
        .args(["-f", &data.display().to_string()])
        .output()
        .unwrap();
    assert!(
        left.stdout.is_empty(),
        "Chrome left behind: {}",
        String::from_utf8_lossy(&left.stdout)
    );
}
