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
use dispatcher_core::transport::Transports;
use dispatcher_core::{MemorySecretStore, SecretKey, SecretStore};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const FIXTURE_ID: &str = "6f1c2d7e-3b4a-4c5d-8e9f-0a1b2c3d4e5f";
const TOKEN: &str = "tok-S3cr3t-value-42";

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
        let dir = tempfile::tempdir().unwrap();
        copy_dir(&fixture(), dir.path());
        let root = fs::canonicalize(dir.path()).unwrap();

        let mut builder = Registry::builder();
        if with_token {
            let store =
                MemorySecretStore::new().with(SecretKey::new(FIXTURE_ID, "dev", "token"), TOKEN);
            builder.insert_service::<Arc<dyn SecretStore>>(Arc::new(store));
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

    /// Asserts the token appears in no output, error or event so far.
    fn assert_no_leak(&mut self) {
        let mut all = self.seen.join("\n");
        while let Ok(event) = self.events.try_recv() {
            all.push('\n');
            all.push_str(&serde_json::to_string(&event).unwrap());
        }
        assert!(!all.contains(TOKEN), "token leaked:\n{all}");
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
