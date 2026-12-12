//! `request.send` end to end: core's action and registry, this crate's
//! `DirectTransport`, a temp copy of the shared fixture and a wiremock server.
//!
//! It lives here rather than in core because core can't dev-depend on this
//! crate (it would be a dependency cycle).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dispatcher_core::action::{ActionError, Caller, ErrorCode, Invocation, JobState, Registry};
use dispatcher_core::actions::register;
use dispatcher_core::events::Event;
use dispatcher_core::session::{BrowserSession, DomainUse, SessionCookie, SessionError};
use dispatcher_core::transport::Transports;
use dispatcher_core::{MemorySecretStore, Secret, SecretKey, SecretStore};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const FIXTURE_ID: &str = "6f1c2d7e-3b4a-4c5d-8e9f-0a1b2c3d4e5f";
const TOKEN: &str = "tok-S3cr3t-value-42";
const COOKIE: &str = "sid-C00kie-value-7";

/// A browser session that enables `hosts` for impersonation and cookies,
/// whose jar holds `sid` and `theme`, and that records who asked.
#[derive(Default)]
struct FakeSession {
    impersonate: Vec<&'static str>,
    cookies: Vec<&'static str>,
    callers: Arc<std::sync::Mutex<Vec<Caller>>>,
}

fn host_of(url: &str) -> String {
    url::Url::parse(url).unwrap().host_str().unwrap().to_owned()
}

impl BrowserSession for FakeSession {
    fn check(&self, host: &str, what: DomainUse) -> Result<(), SessionError> {
        let list = match what {
            DomainUse::Impersonate => &self.impersonate,
            DomainUse::Cookies => &self.cookies,
        };
        if list.contains(&host) {
            Ok(())
        } else {
            Err(SessionError::NotEnabled {
                host: host.to_owned(),
                message: format!("{what:?} is not enabled for {host}"),
            })
        }
    }

    fn cookies(
        &self,
        url: &str,
        caller: &Caller,
    ) -> BoxFuture<'static, Result<Vec<SessionCookie>, SessionError>> {
        self.callers.lock().unwrap().push(caller.clone());
        let result = self.check(&host_of(url), DomainUse::Cookies).map(|()| {
            vec![
                SessionCookie {
                    name: "sid".into(),
                    value: Secret::new(COOKIE),
                },
                SessionCookie {
                    name: "theme".into(),
                    value: Secret::new("dark"),
                },
            ]
        });
        Box::pin(async move { result })
    }
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic")
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A registry with the core actions, the direct transport, a secret store
/// holding `token` for `dev`, and the fixture copy open.
struct Harness {
    _dir: tempfile::TempDir,
    root: PathBuf,
    registry: Arc<Registry>,
    events: broadcast::Receiver<Event>,
    /// Every output and error JSON seen, for the secret leak check.
    seen: Vec<String>,
}

impl Harness {
    async fn new(with_token: bool) -> Self {
        Self::with_session(with_token, None).await
    }

    async fn with_session(with_token: bool, session: Option<FakeSession>) -> Self {
        Self::build(with_token.then_some(TOKEN), session).await
    }

    /// A harness whose `dev` `token` secret is `token`, if any.
    async fn build(token: Option<&str>, session: Option<FakeSession>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(&fixture(), dir.path());
        let root = fs::canonicalize(dir.path()).unwrap();

        let mut builder = Registry::builder();
        if let Some(token) = token {
            let store =
                MemorySecretStore::new().with(SecretKey::new(FIXTURE_ID, "dev", "token"), token);
            builder.insert_service::<Arc<dyn SecretStore>>(Arc::new(store));
        }
        if let Some(session) = session {
            builder.insert_service::<Arc<dyn BrowserSession>>(Arc::new(session));
        }
        register(&mut builder).unwrap();
        dispatcher_http::install(&builder.get_service::<Transports>().unwrap());
        let registry = builder.build();
        let events = registry.events().subscribe();
        let mut h = Self {
            _dir: dir,
            root,
            registry,
            events,
            seen: Vec::new(),
        };
        let root = h.root.clone();
        h.ok("workspace.open", json!({ "path": root })).await;
        h
    }

    async fn call(&mut self, action: &str, input: Value) -> Result<Value, ActionError> {
        let result = self
            .registry
            .invoke(Invocation::new(action, input, cli()))
            .await;
        self.seen.push(match &result {
            Ok(v) => v.to_string(),
            Err(e) => serde_json::to_string(e).unwrap(),
        });
        result
    }

    async fn send(&mut self, input: Value) -> Result<Value, ActionError> {
        self.call("request.send", input).await
    }

    async fn send_ok(&mut self, input: Value) -> Value {
        self.send(input.clone())
            .await
            .unwrap_or_else(|e| panic!("send {input} failed: {e:?}"))
    }

    async fn send_err(&mut self, input: Value) -> ActionError {
        match self.send(input.clone()).await {
            Ok(v) => panic!("send {input} unexpectedly succeeded: {v}"),
            Err(e) => e,
        }
    }

    /// Asserts the token and the browser cookie appear in no output, error
    /// or event so far.
    fn assert_no_leak(&mut self) {
        let mut all = self.seen.join("\n");
        while let Ok(event) = self.events.try_recv() {
            all.push('\n');
            all.push_str(&serde_json::to_string(&event).unwrap());
        }
        assert!(!all.contains(TOKEN), "token leaked:\n{all}");
        assert!(!all.contains(COOKIE), "cookie leaked:\n{all}");
    }
}

impl Harness {
    async fn ok(&mut self, action: &str, input: Value) -> Value {
        self.call(action, input.clone())
            .await
            .unwrap_or_else(|e| panic!("{action} {input} failed: {e:?}"))
    }
}

fn cli() -> Caller {
    Caller::Cli {
        client: "test".into(),
    }
}

fn vars(server: &MockServer) -> Value {
    json!({ "base_url": server.uri() })
}

async fn mock(server: &MockServer, m: &str, route: &str, template: ResponseTemplate) {
    Mock::given(method(m))
        .and(path(route))
        .respond_with(template)
        .mount(server)
        .await;
}

#[tokio::test]
async fn sends_saved_requests_and_stores_responses() {
    let server = MockServer::start().await;
    mock(
        &server,
        "GET",
        "/users",
        ResponseTemplate::new(200).set_body_json(json!([{ "id": 1 }])),
    )
    .await;
    mock(
        &server,
        "POST",
        "/users",
        ResponseTemplate::new(201).set_body_string("created"),
    )
    .await;
    let mut h = Harness::new(true).await;

    let list = h
        .send_ok(json!({ "id": "users/list-users", "vars": vars(&server) }))
        .await;
    assert_eq!(list["status"], 200);
    assert_eq!(list["http_version"], "HTTP/1.1");
    assert_eq!(
        list["url"],
        format!("{}/users?page=1&per_page=20", server.uri())
    );
    assert_eq!(list["redirects"], 0);
    assert_eq!(list["body_size"], 10);
    assert!(list["timing"]["total_ms"].as_f64().unwrap() >= 0.0);
    assert!(list["duration_ms"].is_u64());

    let created = h
        .send_ok(json!({ "id": "users/create-user", "env": "dev", "vars": vars(&server) }))
        .await;
    assert_eq!(created["status"], 201);

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    let get = &received[0];
    assert_eq!(get.url.query(), Some("page=1&per_page=20"));
    assert_eq!(
        get.headers.get("authorization").unwrap(),
        &format!("Bearer {TOKEN}")
    );
    assert!(get.headers.get("x-debug").is_none(), "disabled header sent");
    let post = &received[1];
    assert_eq!(
        post.headers.get("authorization").unwrap(),
        &format!("Bearer {TOKEN}")
    );
    assert_eq!(
        post.headers.get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(
        post.body_json::<Value>().unwrap(),
        json!({ "name": "Ada", "email": "ada@example.com", "admin": null })
    );

    let stored = h
        .ok(
            "response.get",
            json!({ "response_id": created["response_id"] }),
        )
        .await;
    assert_eq!(stored["status"], 201);
    assert_eq!(stored["body"], "created");
    assert_eq!(stored["request_id"], "users/create-user");
    assert_eq!(stored["workspace_id"], FIXTURE_ID);
    let latest = h
        .ok("response.get", json!({ "request_id": "users/list-users" }))
        .await;
    assert_eq!(latest["id"], list["response_id"]);
    assert_eq!(latest["body"], r#"[{"id":1}]"#);

    let mut received_events = Vec::new();
    while let Ok(event) = h.events.try_recv() {
        if let Event::ResponseReceived { .. } = event {
            received_events.push(event);
        }
    }
    assert_eq!(
        received_events,
        [
            Event::ResponseReceived {
                workspace_id: FIXTURE_ID.into(),
                request_id: "users/list-users".into(),
                response_id: list["response_id"].as_str().unwrap().into(),
            },
            Event::ResponseReceived {
                workspace_id: FIXTURE_ID.into(),
                request_id: "users/create-user".into(),
                response_id: created["response_id"].as_str().unwrap().into(),
            },
        ]
    );
    h.assert_no_leak();
}

#[tokio::test]
async fn send_rereads_the_environment_file_before_sending() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mock(
        &first,
        "GET",
        "/users",
        ResponseTemplate::new(200).set_body_string("first"),
    )
    .await;
    mock(
        &second,
        "GET",
        "/users",
        ResponseTemplate::new(200).set_body_string("second"),
    )
    .await;
    let mut h = Harness::new(true).await;

    // Point dev at the first mock through its file, then send.
    let env_path = h.root.join("environments/dev.toml");
    let original = fs::read_to_string(&env_path).unwrap();
    fs::write(
        &env_path,
        original.replace("http://localhost:8080", &first.uri()),
    )
    .unwrap();
    let one = h.send_ok(json!({ "id": "users/list-users" })).await;
    assert!(
        one["url"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{}/users", first.uri()))
    );

    // Rewrite the environment file; the next send picks it up without
    // reopening the workspace, and reports the change like the watcher.
    while h.events.try_recv().is_ok() {}
    fs::write(
        &env_path,
        original.replace("http://localhost:8080", &second.uri()),
    )
    .unwrap();
    let two = h.send_ok(json!({ "id": "users/list-users" })).await;
    assert!(
        two["url"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{}/users", second.uri()))
    );
    let mut changed = Vec::new();
    while let Ok(event) = h.events.try_recv() {
        if let Event::WorkspaceChanged { path, .. } = event {
            changed.push(path);
        }
    }
    assert_eq!(changed, ["environments/dev.toml"]);

    // A broken environment file fails the send cleanly, never panics.
    fs::write(&env_path, "this is not [valid toml").unwrap();
    assert!(h.send(json!({ "id": "users/list-users" })).await.is_err());
}

#[tokio::test]
async fn missing_variables_are_listed() {
    let mut h = Harness::new(false).await;
    // The default store is empty, so the declared `token` doesn't resolve.
    let err = h.send_err(json!({ "id": "users/list-users" })).await;
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert_eq!(err.details, Some(json!({ "missing": ["token"] })));
    assert!(err.message.contains("token"), "{}", err.message);

    // Every missing name is reported at once, in order of appearance, and
    // `token` stays missing in prod, which doesn't declare it.
    let err = h
        .send_err(json!({
            "id": "users/list-users",
            "env": "prod",
            "overrides": { "url": "{{base_url}}/{{api_version}}/users" }
        }))
        .await;
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert_eq!(
        err.details,
        Some(json!({ "missing": ["api_version", "token"] }))
    );
}

#[tokio::test]
async fn unknown_environment_lists_the_available_ones() {
    let mut h = Harness::new(true).await;
    let err = h
        .send_err(json!({ "id": "health", "env": "staging" }))
        .await;
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert_eq!(
        err.details,
        Some(json!({ "environment": "staging", "available": ["dev", "prod"] }))
    );
}

#[tokio::test]
async fn overrides_apply_without_saving() {
    let server = MockServer::start().await;
    mock(&server, "PUT", "/users/7", ResponseTemplate::new(200)).await;
    let mut h = Harness::new(true).await;
    let file = h.root.join("requests/users/create-user.toml");
    let before = fs::read(&file).unwrap();

    let out = h
        .send_ok(json!({
            "id": "users/create-user",
            "vars": vars(&server),
            "overrides": {
                "method": "PUT",
                "url": "{{base_url}}/users/7",
                "headers": [{ "op": "set", "name": "X-Trace", "value": "abc" }],
                "body": { "type": "json", "content": "{\"name\": \"Grace\"}" }
            }
        }))
        .await;
    assert_eq!(out["status"], 200);

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].method.as_str(), "PUT");
    assert_eq!(received[0].headers.get("x-trace").unwrap(), "abc");
    assert_eq!(
        received[0].headers.get("authorization").unwrap(),
        &format!("Bearer {TOKEN}")
    );
    assert_eq!(
        received[0].body_json::<Value>().unwrap(),
        json!({ "name": "Grace" })
    );

    assert_eq!(fs::read(&file).unwrap(), before, "the file was modified");
    let saved = h
        .ok("request.get", json!({ "id": "users/create-user" }))
        .await;
    assert_eq!(saved["request"]["method"], "POST");
    h.assert_no_leak();
}

#[tokio::test]
async fn error_status_is_a_successful_send() {
    let server = MockServer::start().await;
    mock(
        &server,
        "GET",
        "/health",
        ResponseTemplate::new(500).set_body_string("boom"),
    )
    .await;
    let mut h = Harness::new(true).await;
    let out = h
        .send_ok(json!({ "id": "health", "vars": vars(&server) }))
        .await;
    assert_eq!(out["status"], 500);
    assert_eq!(out["body_size"], 4);
}

#[tokio::test]
async fn returns_headers_and_body_inline() {
    let server = MockServer::start().await;
    let long = "x".repeat(40 * 1024);
    mock(
        &server,
        "GET",
        "/users",
        ResponseTemplate::new(200)
            .set_body_json(json!([{ "id": 1 }]))
            .insert_header("x-request-id", "abc")
            .insert_header("strict-transport-security", "max-age=1"),
    )
    .await;
    mock(
        &server,
        "GET",
        "/long",
        ResponseTemplate::new(200).set_body_string(long.clone()),
    )
    .await;
    mock(
        &server,
        "GET",
        "/bin",
        ResponseTemplate::new(200).set_body_bytes(vec![0xff, 0xfe, 0x00]),
    )
    .await;
    let mut h = Harness::new(true).await;

    let out = h
        .send_ok(json!({ "id": "users/list-users", "vars": vars(&server) }))
        .await;
    assert_eq!(out["body"], r#"[{"id":1}]"#);
    assert!(out.get("body_truncated").is_none(), "{out}");
    let names: Vec<&str> = out["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"x-request-id"), "{names:?}");
    assert!(names.contains(&"content-type"), "{names:?}");
    assert!(!names.contains(&"strict-transport-security"), "{names:?}");
    assert!(!names.contains(&"date"), "{names:?}");

    // Over the default 32 KiB: cut, and response.get pages on.
    let url = format!("{}/long", server.uri());
    let out = h.send_ok(json!({ "request": { "url": url } })).await;
    assert_eq!(out["body"].as_str().unwrap().len(), 32 * 1024);
    assert_eq!(out["body_truncated"], true);
    assert_eq!(out["body_size"], 40 * 1024);
    let rest = h
        .ok(
            "response.get",
            json!({ "response_id": out["response_id"], "offset": 32 * 1024 }),
        )
        .await;
    assert_eq!(rest["body"].as_str().unwrap().len(), 8 * 1024);
    assert_eq!(rest["body_truncated"], false);

    let out = h
        .send_ok(json!({ "request": { "url": url }, "max_body_bytes": 10 }))
        .await;
    assert_eq!(out["body"], "xxxxxxxxxx");
    assert_eq!(out["body_truncated"], true);

    // 0: the summary only.
    let out = h
        .send_ok(json!({ "request": { "url": url }, "max_body_bytes": 0 }))
        .await;
    assert!(
        out.get("body").is_none() && out.get("headers").is_none(),
        "{out}"
    );

    // Binary bodies are left to response.get (base64).
    let url = format!("{}/bin", server.uri());
    let out = h.send_ok(json!({ "request": { "url": url } })).await;
    assert!(out.get("body").is_none(), "{out}");
    assert_eq!(out["body_size"], 3);
    h.assert_no_leak();
}

#[tokio::test]
async fn sends_inline_requests_with_and_without_a_workspace() {
    let server = MockServer::start().await;
    mock(
        &server,
        "POST",
        "/users",
        ResponseTemplate::new(201).set_body_json(json!({ "id": 7 })),
    )
    .await;
    mock(&server, "GET", "/health", ResponseTemplate::new(204)).await;
    let mut h = Harness::new(true).await;
    // Drain the workspace.open events.
    while h.events.try_recv().is_ok() {}

    // Outside any workspace: only `vars` interpolate, nothing is saved.
    let out = h
        .send_ok(json!({
            "request": {
                "method": "POST",
                "url": format!("{}/users", server.uri()),
                "headers": [{ "name": "X-Who", "value": "{{who}}" }],
                "body": { "type": "json", "content": "{\"name\":\"ada\"}" }
            },
            "vars": { "who": "cli" }
        }))
        .await;
    assert_eq!(out["status"], 201);
    let stored = h
        .ok("response.get", json!({ "response_id": out["response_id"] }))
        .await;
    assert_eq!(stored["workspace_id"], "");
    assert!(stored.get("request_id").is_none(), "{stored}");
    assert_eq!(stored["body"], r#"{"id":7}"#);

    // In the workspace: its environment and secrets apply; method defaults
    // to GET.
    let root = h.root.display().to_string();
    let out = h
        .send_ok(json!({
            "workspace": root,
            "env": "dev",
            "request": {
                "url": "{{base_url}}/health",
                "headers": [{ "name": "Authorization", "value": "Bearer {{token}}" }]
            },
            "vars": vars(&server)
        }))
        .await;
    assert_eq!(out["status"], 204);
    let stored = h
        .ok("response.get", json!({ "response_id": out["response_id"] }))
        .await;
    assert_eq!(stored["workspace_id"], FIXTURE_ID);

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    assert_eq!(received[0].headers.get("x-who").unwrap(), "cli");
    assert_eq!(
        received[0].headers.get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(
        received[0].body_json::<Value>().unwrap(),
        json!({ "name": "ada" })
    );
    assert_eq!(received[1].method.as_str(), "GET");
    assert_eq!(
        received[1].headers.get("authorization").unwrap(),
        &format!("Bearer {TOKEN}")
    );

    // Inline sends announce no ResponseReceived (there is no request id)
    // and save no file.
    while let Ok(event) = h.events.try_recv() {
        assert!(
            !matches!(event, Event::ResponseReceived { .. }),
            "unexpected {event:?}"
        );
    }
    assert!(!h.root.join("requests/health-2.toml").exists());
    h.assert_no_leak();
}

#[tokio::test]
async fn inline_request_input_errors() {
    let mut h = Harness::new(true).await;
    let err = h.send_err(json!({})).await;
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert!(err.message.contains("`id`"), "{err:?}");

    let err = h
        .send_err(json!({ "id": "health", "request": { "url": "http://x" } }))
        .await;
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert!(err.message.contains("not both"), "{err:?}");

    let err = h
        .send_err(json!({ "request": { "url": "http://x" }, "env": "dev" }))
        .await;
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert!(err.message.contains("needs a workspace"), "{err:?}");

    // Outside a workspace, workspace variables are not in scope.
    let err = h
        .send_err(json!({ "request": { "url": "{{base_url}}/health" } }))
        .await;
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert_eq!(err.details, Some(json!({ "missing": ["base_url"] })));

    // The schema rejects fields a request doesn't have.
    let err = h
        .send_err(json!({ "request": { "url": "http://x", "verb": "GET" } }))
        .await;
    assert_eq!(err.code, ErrorCode::InvalidInput);
}

#[tokio::test]
async fn unsupported_mode_and_transport_errors() {
    let mut h = Harness::new(true).await;
    let err = h
        .send_err(json!({
            "id": "health",
            "vars": { "base_url": "http://127.0.0.1:9" },
            "overrides": { "mode": "in_page" }
        }))
        .await;
    assert_eq!(err.code, ErrorCode::Unsupported);

    // Nothing listens on port 1. The token is in the URL, so the transport's
    // message would carry it if it weren't masked.
    let err = h
        .send_err(json!({
            "id": "health",
            "overrides": { "url": "http://127.0.0.1:1/health?key={{token}}" }
        }))
        .await;
    assert_eq!(err.code, ErrorCode::Transport, "{err:?}");
    assert_eq!(err.details, Some(json!({ "kind": "connect" })));
    h.assert_no_leak();
}

#[tokio::test]
async fn secrets_in_the_url_are_masked() {
    let server = MockServer::start().await;
    mock(&server, "GET", "/health", ResponseTemplate::new(200)).await;
    let mut h = Harness::new(true).await;
    let out = h
        .send_ok(json!({
            "id": "health",
            "vars": vars(&server),
            "overrides": { "url": "{{base_url}}/health?key={{token}}" }
        }))
        .await;
    assert_eq!(out["url"], format!("{}/health?key=••••", server.uri()));
    let received = server.received_requests().await.unwrap();
    assert_eq!(
        received[0].url.query(),
        Some(format!("key={TOKEN}").as_str())
    );
    // The stored response is redacted too.
    h.ok("response.get", json!({ "response_id": out["response_id"] }))
        .await;
    h.assert_no_leak();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_send_job() {
    let server = MockServer::start().await;
    mock(
        &server,
        "GET",
        "/health",
        ResponseTemplate::new(200).set_delay(Duration::from_secs(30)),
    )
    .await;
    let mut h = Harness::new(true).await;
    let spawner = |future: BoxFuture<'static, ()>| {
        tokio::spawn(future);
    };
    let job = h.registry.spawn_job(
        Invocation::new(
            "request.send",
            json!({ "id": "health", "vars": vars(&server) }),
            cli(),
        ),
        &spawner,
    );

    // Wait until the handler reports it is sending.
    let mut events = h.registry.events().subscribe();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if h.registry.job_manager().job(&job).unwrap().state == JobState::Running
                && !server.received_requests().await.unwrap().is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the request never reached the server");

    h.registry.job_manager().cancel(&job);
    let finished = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::JobFinished {
                job_id, error_code, ..
            } = events.recv().await.unwrap()
                && job_id == job
            {
                return error_code;
            }
        }
    })
    .await
    .expect("the job did not finish after cancel");
    assert_eq!(finished, Some(ErrorCode::Cancelled));
    assert_eq!(
        h.registry.job_manager().job(&job).unwrap().state,
        JobState::Cancelled
    );
    h.seen
        .push(serde_json::to_string(&h.registry.job_manager().job(&job).unwrap()).unwrap());
    h.assert_no_leak();
}

#[tokio::test]
async fn browser_cookies_are_added_and_masked() {
    let server = MockServer::start().await;
    mock(&server, "GET", "/health", ResponseTemplate::new(200)).await;
    let session = FakeSession {
        cookies: vec!["127.0.0.1"],
        ..FakeSession::default()
    };
    let callers = Arc::clone(&session.callers);
    let mut h = Harness::with_session(true, Some(session)).await;

    // Without the opt-in, no cookies.
    h.send_ok(json!({ "id": "health", "vars": vars(&server) }))
        .await;
    // With it, after the request's own Cookie header.
    h.send_ok(json!({
        "id": "health",
        "vars": vars(&server),
        "overrides": {
            "cookies": "browser",
            "headers": [{ "op": "set", "name": "Cookie", "value": "mine=1" }]
        }
    }))
    .await;
    let received = server.received_requests().await.unwrap();
    assert!(received[0].headers.get("cookie").is_none());
    assert_eq!(
        received[1].headers.get("cookie").unwrap(),
        &format!("mine=1; sid={COOKIE}; theme=dark")
    );
    assert_eq!(*callers.lock().unwrap(), vec![cli()]);

    // A host without cookie consent is refused before anything is sent.
    let err = h
        .send_err(json!({
            "id": "health",
            "overrides": { "url": "http://localhost:1/health", "cookies": "browser" }
        }))
        .await;
    assert_eq!(err.code, ErrorCode::Transport, "{err:?}");
    assert_eq!(
        err.details,
        Some(json!({ "kind": "invalid_request", "host": "localhost" }))
    );

    // A transport error after the cookies were added masks them. The
    // cookie only reaches the URL through a variable here, to prove the
    // masking covers whatever the transport echoes.
    let err = h
        .send_err(json!({
            "id": "health",
            "vars": { "c": COOKIE },
            "overrides": { "url": "http://127.0.0.1:1/?c={{c}}", "cookies": "browser" }
        }))
        .await;
    assert_eq!(err.code, ErrorCode::Transport, "{err:?}");
    h.assert_no_leak();
}

#[tokio::test]
async fn browser_features_need_the_session_service() {
    let mut h = Harness::new(true).await;
    let err = h
        .send_err(json!({
            "id": "health",
            "vars": { "base_url": "http://127.0.0.1:1" },
            "overrides": { "cookies": "browser" }
        }))
        .await;
    assert_eq!(err.code, ErrorCode::Unsupported, "{err:?}");
    // Impersonation: no transport without the feature, no consent without
    // the session; unsupported either way.
    let err = h
        .send_err(json!({
            "id": "health",
            "vars": { "base_url": "http://127.0.0.1:1" },
            "overrides": { "mode": "impersonated" }
        }))
        .await;
    assert_eq!(err.code, ErrorCode::Unsupported, "{err:?}");
    #[cfg(not(feature = "impersonate"))]
    assert_eq!(err.message, dispatcher_http::IMPERSONATE_UNAVAILABLE);
}

#[tokio::test]
async fn transport_list_names_modes_and_profiles() {
    let mut h = Harness::new(false).await;
    let out = h.ok("transport.list", json!({})).await;
    let modes: Vec<&str> = out["transports"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["mode"].as_str().unwrap())
        .collect();
    if dispatcher_http::IMPERSONATE {
        assert_eq!(modes, ["direct", "impersonated"]);
        let imp = &out["transports"][1];
        assert_eq!(imp["default_profile"], "chrome");
        assert_eq!(imp["profiles"][0]["name"], "chrome");
        assert!(imp["profiles"][0]["alias_of"].is_string());
    } else {
        assert_eq!(modes, ["direct"]);
    }
}

#[cfg(feature = "impersonate")]
#[tokio::test]
async fn impersonated_sends_need_per_domain_enablement() {
    let server = MockServer::start().await;
    mock(&server, "GET", "/health", ResponseTemplate::new(200)).await;
    let session = FakeSession {
        impersonate: vec!["127.0.0.1"],
        ..FakeSession::default()
    };
    let mut h = Harness::with_session(true, Some(session)).await;
    let out = h
        .send_ok(json!({
            "id": "health",
            "vars": vars(&server),
            "overrides": { "mode": "impersonated", "profile": "firefox" }
        }))
        .await;
    assert_eq!(out["status"], 200);
    let received = server.received_requests().await.unwrap();
    let ua = received[0].headers.get("user-agent").unwrap();
    assert!(ua.to_str().unwrap().contains("Firefox/"), "{ua:?}");

    let err = h
        .send_err(json!({
            "id": "health",
            "vars": { "base_url": "http://localhost:1" },
            "overrides": { "mode": "impersonated" }
        }))
        .await;
    assert_eq!(err.code, ErrorCode::Transport, "{err:?}");
    assert_eq!(err.details.unwrap()["host"], "localhost");
    // An unknown profile is the transport's invalid_request.
    let err = h
        .send_err(json!({
            "id": "health",
            "vars": vars(&server),
            "overrides": { "mode": "impersonated", "profile": "netscape" }
        }))
        .await;
    assert_eq!(err.details.unwrap()["kind"], "invalid_request");
}

/// Echoes the request back: its `Authorization` and `Cookie` headers in a
/// response header and in a JSON body, raw, percent-encoded and base64.
struct Echo;

impl wiremock::Respond for Echo {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        use base64::Engine as _;
        let header = |name: &str| {
            request
                .headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned()
        };
        let auth = header("authorization");
        let token = auth.strip_prefix("Bearer ").unwrap_or_default();
        let encoded: String = url::form_urlencoded::byte_serialize(token.as_bytes()).collect();
        let body = json!({
            "headers": { "authorization": auth, "cookie": header("cookie") },
            "url_encoded": format!("q=%22{encoded}%22"),
            "base64": base64::engine::general_purpose::STANDARD.encode(token),
        });
        ResponseTemplate::new(200)
            .insert_header("x-echo-authorization", auth.as_str())
            .set_body_json(body)
    }
}

/// The issue #51 repro: a secret the server echoes back is masked in the
/// stored response (headers and body, in every common encoding), so
/// `response.get` never returns it; the user's app may reveal it, agents
/// and MCP clients may not.
#[tokio::test]
async fn echoed_secrets_are_masked_in_stored_responses() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/echo"))
        .respond_with(Echo)
        .mount(&server)
        .await;
    let session = FakeSession {
        cookies: vec!["127.0.0.1"],
        ..FakeSession::default()
    };
    let mut h = Harness::with_session(true, Some(session)).await;
    let root = h.root.display().to_string();
    let out = h
        .send_ok(json!({
            "workspace": root,
            "env": "dev",
            "request": {
                "url": "{{base_url}}/echo",
                "headers": [{ "name": "Authorization", "value": "Bearer {{token}}" }],
                "cookies": "browser"
            },
            "vars": vars(&server)
        }))
        .await;
    // The inline response is the stored, masked one.
    assert_eq!(out["secrets_masked"], true, "{out}");
    let inline: Value = serde_json::from_str(out["body"].as_str().unwrap()).unwrap();
    assert_eq!(inline["headers"]["authorization"], "Bearer ••••");
    let echoed = out["headers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "x-echo-authorization")
        .unwrap();
    assert_eq!(echoed["value"], "Bearer ••••");
    let id = out["response_id"].clone();
    let view = h.ok("response.get", json!({ "response_id": id })).await;
    assert_eq!(view["secrets_masked"], true, "{view}");
    let body: Value = serde_json::from_str(view["body"].as_str().unwrap()).unwrap();
    assert_eq!(body["headers"]["authorization"], "Bearer ••••");
    assert_eq!(body["headers"]["cookie"], "sid=••••; theme=dark");
    assert_eq!(body["url_encoded"], "q=%22••••%22");
    assert_eq!(body["base64"], "••••");
    let echo = view["headers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "x-echo-authorization")
        .unwrap();
    assert_eq!(echo["value"], "Bearer ••••");
    // `body_size` is the stored (masked) body's, in both outputs.
    assert_eq!(out["body_size"], view["body_size"]);
    h.ok(
        "response.get",
        json!({ "response_id": id, "body": "base64" }),
    )
    .await;

    // Only the user's app can reveal it.
    for caller in [
        Caller::Mcp { client: "c".into() },
        Caller::Agent {
            session: "s".into(),
        },
        cli(),
    ] {
        let err = h
            .registry
            .invoke(Invocation::new(
                "response.get",
                json!({ "response_id": id, "reveal_secrets": true }),
                caller,
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
    }
    h.assert_no_leak();
    let revealed = h
        .registry
        .invoke(Invocation::new(
            "response.get",
            json!({ "response_id": id, "reveal_secrets": true }),
            Caller::Ui {
                client: "app".into(),
            },
        ))
        .await
        .unwrap();
    assert!(revealed["body"].as_str().unwrap().contains(TOKEN));
    assert!(revealed.get("secrets_masked").is_none(), "{revealed}");
}

/// A binary body echoing a secret is masked in every body mode (base64
/// included); the bytes around the secret are kept exactly, a binary body
/// without one is byte for byte, and only the user's reveal gets the
/// original.
#[tokio::test]
async fn binary_bodies_are_masked_without_corruption() {
    use base64::Engine as _;
    let b64 = |v: &Value| {
        base64::engine::general_purpose::STANDARD
            .decode(v["body"].as_str().unwrap())
            .unwrap()
    };
    let mut bytes = vec![0xff, 0x00, 0x89];
    bytes.extend_from_slice(TOKEN.as_bytes());
    bytes.push(0xfe);
    let plain = vec![0xff, 0x00, 0x89, b'a', b'b', 0xfe];
    let server = MockServer::start().await;
    mock(
        &server,
        "GET",
        "/echo",
        ResponseTemplate::new(200).set_body_raw(bytes.clone(), "application/octet-stream"),
    )
    .await;
    mock(
        &server,
        "GET",
        "/plain",
        ResponseTemplate::new(200).set_body_raw(plain.clone(), "application/octet-stream"),
    )
    .await;
    let mut h = Harness::new(true).await;
    let root = h.root.display().to_string();
    let send = async |h: &mut Harness, route: &str| {
        h.send_ok(json!({
            "workspace": root,
            "env": "dev",
            "request": {
                "url": format!("{{{{base_url}}}}{route}"),
                "headers": [{ "name": "Authorization", "value": "Bearer {{token}}" }]
            },
            "vars": vars(&server)
        }))
        .await
    };
    let out = send(&mut h, "/echo").await;
    let id = out["response_id"].clone();
    let masked = h
        .ok(
            "response.get",
            json!({ "response_id": id, "body": "base64" }),
        )
        .await;
    assert_eq!(masked["secrets_masked"], true, "{masked}");
    let mut expected = vec![0xff, 0x00, 0x89];
    expected.extend_from_slice("••••".as_bytes());
    expected.push(0xfe);
    assert_eq!(b64(&masked), expected);
    assert_eq!(out["body_size"], expected.len());
    let text = h.ok("response.get", json!({ "response_id": id })).await;
    assert!(text["body"].as_str().unwrap().contains("••••"), "{text}");
    assert_eq!(text["secrets_masked"], true);
    h.assert_no_leak();

    let revealed = h
        .registry
        .invoke(Invocation::new(
            "response.get",
            json!({ "response_id": id, "body": "base64", "reveal_secrets": true }),
            Caller::Ui {
                client: "app".into(),
            },
        ))
        .await
        .unwrap();
    assert_eq!(b64(&revealed), bytes);

    let out = send(&mut h, "/plain").await;
    let untouched = h
        .ok(
            "response.get",
            json!({ "response_id": out["response_id"], "body": "base64" }),
        )
        .await;
    assert_eq!(b64(&untouched), plain, "binary body corrupted");
    assert!(untouched.get("secrets_masked").is_none());
}

/// Transport errors quote the URL percent-encoded; a secret with `+/=` in
/// it is masked in that form too.
#[tokio::test]
async fn encoded_secrets_are_masked_in_transport_errors() {
    const KEY: &str = "k3y+with/slash=and+plus==";
    let mut h = Harness::build(Some(KEY), None).await;
    let root = h.root.display().to_string();
    let err = h
        .send_err(json!({
            "workspace": root,
            "env": "dev",
            "request": { "url": "http://127.0.0.1:1/x?key={{token}}" }
        }))
        .await;
    assert_eq!(err.code, ErrorCode::Transport, "{err:?}");
    // The client's message names the URL; its key is masked.
    assert!(err.message.contains("key=••••"), "{}", err.message);
    let all = h.seen.join("\n");
    let encoded: String = url::form_urlencoded::byte_serialize(KEY.as_bytes()).collect();
    for form in [
        KEY,
        encoded.as_str(),
        "k3y%2Bwith%2Fslash%3Dand%2Bplus%3D%3D",
    ] {
        assert!(!all.contains(form), "{form} leaked: {all}");
    }
}
