//! `[expect]` and `[capture]`: the file format (parsing, validation,
//! comment-preserving saves), every check and capture kind, and
//! `request.send` with runs, masking and the `capture.*` actions, through a
//! fake transport.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use dispatcher_core::action::{ActionError, Caller, CancellationToken, Invocation, Registry};
use dispatcher_core::actions::register;
use dispatcher_core::expect::{
    Capture, CheckKind, CheckResult, Expect, JsonMatcher, ResponseFacts, evaluate,
};
use dispatcher_core::transport::{
    Header, PreparedRequest, Timing, Transport, TransportError, TransportResponse, Transports,
};
use dispatcher_core::{Request, RequestId, SendMode, Severity, Workspace};
use futures::executor::block_on;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use serde_json::{Value, json};

const TOKEN: &str = "eyJhbGciOi.payload-Secret-42.sig";

// ---------------------------------------------------------------------------
// Format

const FULL: &str = r#"name = "Log in"
method = "POST"
url = "{{base_url}}/auth/login"

# What the login must return.
[expect]
status = [200, 201]   # either is fine
max_ms = 500
body_contains = "token"
headers = { "content-type" = "~json" }
json = { "$.token" = { exists = true, type = "string" }, "$.user.name" = "ada", "$.user.id" = 1 }

[capture]
token = "$.token"            # the JWT
user_id = { from = "$.user.id", secret = false }
location = "header.Location"
session = "cookie.session"
"#;

fn workspace_with(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::write(
        root.join("dispatcher.toml"),
        "format = 1\nname = \"T\"\nid = \"0f6c2d7e-0000-4000-8000-000000000001\"\n",
    )
    .unwrap();
    for (path, content) in files {
        let path = root.join("requests").join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    (dir, root)
}

#[test]
fn parses_every_key() {
    let r: Request = toml::from_str(FULL).unwrap();
    let status = r.expect.status.as_ref().unwrap();
    assert!(status.matches(201) && !status.matches(204));
    assert_eq!(status.describe(), "200 or 201");
    assert_eq!(r.expect.max_ms, Some(500));
    assert_eq!(r.expect.headers["content-type"].as_str(), "~json");
    assert!(matches!(r.expect.json["$.token"], JsonMatcher::Checks(_)));
    assert_eq!(
        r.expect.json["$.user.name"],
        JsonMatcher::Equals(json!("ada"))
    );
    assert_eq!(r.capture["token"].from, "$.token");
    assert!(r.capture["token"].is_secret("token"));
    assert!(!r.capture["user_id"].is_secret("user_id"));
    assert!(r.capture["session"].is_secret("session"));
    assert!(!r.capture["location"].is_secret("location"));

    let class: Request =
        toml::from_str("name = \"x\"\nmethod = \"GET\"\nurl = \"/\"\n[expect]\nstatus = \"2xx\"\n")
            .unwrap();
    assert!(class.expect.status.unwrap().matches(204));
}

#[test]
fn saving_keeps_a_hand_written_file_byte_for_byte() {
    let (_dir, root) = workspace_with(&[("auth/log-in.toml", FULL)]);
    let mut ws = Workspace::open(&root).unwrap();
    assert!(ws.diagnostics().is_empty(), "{:?}", ws.diagnostics());
    let id = RequestId::new("auth/log-in").unwrap();
    let (request, revision) = ws.request(&id).map(|(r, v)| (r.clone(), v)).unwrap();
    ws.save_request(&id, &request, Some(revision)).unwrap();
    let path = root.join("requests/auth/log-in.toml");
    assert_eq!(fs::read_to_string(&path).unwrap(), FULL);

    // A changed check keeps the comments and the inline style.
    let mut changed = request.clone();
    changed.expect.max_ms = Some(800);
    changed
        .expect
        .json
        .insert("$.ok".into(), JsonMatcher::Equals(json!(true)));
    let revision = ws.request(&id).unwrap().1;
    ws.save_request(&id, &changed, Some(revision)).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("max_ms = 800\n"), "{text}");
    assert!(text.contains("# What the login must return."), "{text}");
    assert!(
        text.contains("status = [200, 201]   # either is fine"),
        "{text}"
    );
    assert!(text.contains("\"$.ok\" = true }"), "{text}");
    assert!(
        text.contains("token = \"$.token\"            # the JWT"),
        "{text}"
    );
    let back: Request = toml::from_str(&text).unwrap();
    assert_eq!(back, changed);
}

#[test]
fn new_checks_are_written_readably() {
    let (_dir, root) = workspace_with(&[(
        "health.toml",
        "name = \"Health\"\nmethod = \"GET\"\nurl = \"/health\"\n",
    )]);
    let mut ws = Workspace::open(&root).unwrap();
    let id = RequestId::new("health").unwrap();
    let mut request = ws.request(&id).unwrap().0.clone();
    request.expect = toml::from_str::<Expect>(
        r#"status = 200
headers = { "content-type" = "~json" }
json = { "$.status" = "ok", "$.items" = { type = "array", length = 2 } }
"#,
    )
    .unwrap();
    request
        .capture
        .insert("token".into(), Capture::new("$.token").unwrap());
    let mut id_capture = Capture::new("$.id").unwrap();
    id_capture.secret = Some(false);
    request.capture.insert("item_id".into(), id_capture);
    let revision = ws.request(&id).unwrap().1;
    ws.save_request(&id, &request, Some(revision)).unwrap();
    let text = fs::read_to_string(root.join("requests/health.toml")).unwrap();
    assert_eq!(
        text,
        r#"name = "Health"
method = "GET"
url = "/health"

[expect]
status = 200

[expect.headers]
content-type = "~json"

[expect.json]
"$.status" = "ok"
"$.items" = { type = "array", length = 2 }

[capture]
token = "$.token"
item_id = { from = "$.id", secret = false }
"#
    );
    assert_eq!(toml::from_str::<Request>(&text).unwrap(), request);
}

#[test]
fn invalid_entries_are_load_errors() {
    let cases = [
        ("status = 600", "invalid status"),
        ("status = \"2x1\"", "invalid status"),
        ("status = []", "empty"),
        ("headers = { a = \"~(\" }", "invalid regex"),
        ("json = { \"id\" = 1 }", "invalid JSONPath"),
        (
            "json = { \"$.id\" = { exists = true, exist = 1 } }",
            "unknown field",
        ),
        ("json = { \"$.id\" = { matches = \"(\" } }", "invalid regex"),
    ];
    for (body, message) in cases {
        let text = format!("name = \"x\"\nmethod = \"GET\"\nurl = \"/\"\n[expect]\n{body}\n");
        let (_dir, root) = workspace_with(&[("bad.toml", &text)]);
        let ws = Workspace::open(&root).unwrap();
        let d = ws
            .diagnostics()
            .iter()
            .find(|d| d.severity == Severity::Error)
            .unwrap_or_else(|| panic!("{body}: no error"));
        assert!(d.message.contains(message), "{body}: {}", d.message);
    }
    for (body, message) in [
        ("token = \"token\"", "invalid capture source"),
        ("token = { from = \"header.\" }", "invalid capture source"),
        ("token = 1", "a capture is a source"),
    ] {
        let text = format!("name = \"x\"\nmethod = \"GET\"\nurl = \"/\"\n[capture]\n{body}\n");
        let (_dir, root) = workspace_with(&[("bad.toml", &text)]);
        let ws = Workspace::open(&root).unwrap();
        let d = &ws.diagnostics()[0];
        assert!(d.message.contains(message), "{body}: {}", d.message);
    }
}

// ---------------------------------------------------------------------------
// Checks

fn headers(pairs: &[(&str, &str)]) -> Vec<Header> {
    pairs
        .iter()
        .map(|(n, v)| Header {
            name: (*n).into(),
            value: (*v).into(),
        })
        .collect()
}

fn run_checks(expect: &str, capture: &str, status: u16, body: &str) -> Vec<CheckResult> {
    let expect: Expect = toml::from_str(expect).unwrap();
    let capture: IndexMap<String, Capture> = toml::from_str(capture).unwrap();
    let hs = headers(&[
        ("Content-Type", "application/json; charset=utf-8"),
        ("Location", "/users/7"),
        ("Set-Cookie", "session=abc123def456; Path=/; HttpOnly"),
    ]);
    evaluate(
        &expect,
        &capture,
        &ResponseFacts {
            status,
            headers: &hs,
            body: body.as_bytes(),
            duration_ms: 40,
        },
    )
    .results
}

fn failures(results: &[CheckResult]) -> Vec<String> {
    results
        .iter()
        .filter(|r| !r.ok)
        .map(CheckResult::describe)
        .collect()
}

const BODY: &str = r#"{"id": 7, "name": "ada", "price": 9.5, "tags": ["a", "b"], "items": [{"id": 1}, {"id": 2}], "meta": {}}"#;

#[test]
fn every_check_passes_on_a_matching_response() {
    let results = run_checks(
        r#"
status = "2xx"
max_ms = 100
body_contains = "ada"
headers = { "content-type" = "~json", location = "/users/7" }
[json]
"$.id" = { exists = true, equals = 7.0, type = "integer" }
"$.name" = { matches = "^a", length = 3, type = "string" }
"$.price" = { type = "number" }
"$.tags" = ["a", "b"]
"$.items[*].id" = [1, 2]
"$.items" = { length = 2 }
"$.meta" = { equals = {} }
"$.missing" = { exists = false }
"#,
        "",
        201,
        BODY,
    );
    assert_eq!(failures(&results), Vec::<String>::new());
    assert_eq!(results.len(), 17);
}

#[test]
fn failures_say_what_was_expected_and_found() {
    let results = run_checks(
        r#"
status = [200, 204]
max_ms = 10
body_contains = "nope"
headers = { "content-type" = "~xml", "x-missing" = "1" }
[json]
"$.nope" = { exists = true }
"$.id" = "7"
"$.name" = { type = "number", matches = "^b", length = 4 }
"$.price" = { matches = "9" }
"$.tags" = { exists = false }
"$.items[*].id" = [1]
"#,
        "",
        201,
        BODY,
    );
    assert_eq!(
        failures(&results),
        [
            "status: expected 200 or 204, got 201",
            "time: expected at most 10 ms, got 40 ms",
            &format!("body: expected to contain \"nope\", got {BODY}"),
            "content-type: expected matching /xml/, got \"application/json; charset=utf-8\"",
            "x-missing: expected \"1\", got missing",
            "$.nope: expected to exist, got missing",
            "$.id: expected \"7\", got 7 (integer)",
            "$.name: expected a number, got a string (\"ada\")",
            "$.name: expected matching /^b/, got \"ada\"",
            "$.name: expected length 4, got length 3",
            "$.price: expected matching /9/, got 9.5 (not a string)",
            "$.tags: expected to be missing, got [\"a\",\"b\"]",
            "$.items[*].id: expected [1], got [1,2]",
        ]
    );
}

#[test]
fn json_checks_on_a_body_that_isnt_json() {
    let results = run_checks("json = { \"$.id\" = 1 }", "", 200, "<html>");
    assert!(failures(&results)[0].starts_with("$.id: expected 1, got a body that isn't JSON"));
    let results = run_checks("json = { \"$.id\" = 1 }", "", 204, "");
    assert_eq!(failures(&results), ["$.id: expected 1, got an empty body"]);
}

#[test]
fn every_capture_kind() {
    let expect = Expect::default();
    let capture: IndexMap<String, Capture> = toml::from_str(
        r#"
id = "$.id"
name = "$.name"
tags = "$.tags"
location = "header.location"
session = "cookie.session"
raw = "body"
gone = "$.nope"
nocookie = "cookie.other"
"#,
    )
    .unwrap();
    let hs = headers(&[
        ("Location", "/users/7"),
        ("Set-Cookie", "session=old; Path=/"),
        ("Set-Cookie", "session=abc123def456; Path=/; HttpOnly"),
    ]);
    let found = evaluate(
        &expect,
        &capture,
        &ResponseFacts {
            status: 200,
            headers: &hs,
            body: BODY.as_bytes(),
            duration_ms: 1,
        },
    );
    let values: Vec<(&str, &str, bool)> = found
        .captured
        .iter()
        .map(|c| (c.name.as_str(), c.value.as_str(), c.secret))
        .collect();
    assert_eq!(
        values,
        [
            ("id", "7", false),
            ("name", "ada", false),
            ("tags", "[\"a\",\"b\"]", false),
            ("location", "/users/7", false),
            ("session", "abc123def456", true),
            ("raw", BODY, false),
        ]
    );
    assert_eq!(
        failures(&found.results),
        [
            "capture gone: expected a value from $.nope, got missing",
            "capture nocookie: expected a value from cookie.other, got no Set-Cookie for it",
        ]
    );
    assert!(found.results.iter().all(|r| r.check == CheckKind::Capture));
    // Debug never shows a captured value.
    assert!(!format!("{:?}", found.captured).contains("abc123def456"));
}

// ---------------------------------------------------------------------------
// request.send

/// Answers by path: `/login` returns a token, `/me` echoes the
/// Authorization header it got. Records every request it sent.
#[derive(Default)]
struct FakeApi {
    sent: Mutex<Vec<PreparedRequest>>,
}

impl Transport for FakeApi {
    fn mode(&self) -> SendMode {
        SendMode::Direct
    }

    fn send(
        &self,
        request: PreparedRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<TransportResponse, TransportError>> {
        let auth = request
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("authorization"))
            .map(|h| h.value.clone())
            .unwrap_or_default();
        let (status, body) = if request.url.ends_with("/login") {
            (
                201,
                json!({ "token": TOKEN, "user": { "id": 7, "name": "ada" } }).to_string(),
            )
        } else {
            (200, json!({ "echo": auth, "name": "ada" }).to_string())
        };
        self.sent.lock().unwrap().push(request.clone());
        let response = TransportResponse {
            status,
            http_version: "HTTP/1.1".into(),
            url: request.url,
            headers: headers(&[("content-type", "application/json")]),
            body: Bytes::from(body),
            timing: Timing::default(),
            redirects: vec![],
            remote_addr: None,
            secret_values: Vec::new(),
        };
        Box::pin(async move { Ok(response) })
    }
}

const LOGIN: &str = r#"name = "Log in"
method = "POST"
url = "https://api.test/login"

[expect]
status = 201
json = { "$.token" = { type = "string" } }

[capture]
token = "$.token"
user_id = "$.user.id"
"#;

const ME: &str = r#"name = "Me"
method = "GET"
url = "https://api.test/users/{{user_id}}"

[[headers]]
name = "Authorization"
value = "Bearer {{token}}"

[expect]
status = 200
json = { "$.echo" = "nope", "$.name" = "ada" }
"#;

fn registry(api: Arc<FakeApi>) -> Arc<Registry> {
    let mut builder = Registry::builder();
    register(&mut builder).unwrap();
    builder.get_service::<Transports>().unwrap().install(api);
    builder.build()
}

fn call(registry: &Registry, action: &str, input: Value) -> Result<Value, ActionError> {
    block_on(registry.invoke(Invocation::new(
        action,
        input,
        Caller::Cli {
            client: "test".into(),
        },
    )))
}

fn ok(registry: &Registry, action: &str, input: Value) -> Value {
    call(registry, action, input).unwrap_or_else(|e| panic!("{action} failed: {e:?}"))
}

#[test]
fn a_run_carries_captures_to_later_sends_and_masks_them() {
    let api = Arc::new(FakeApi::default());
    let registry = registry(Arc::clone(&api));
    let (_dir, root) = workspace_with(&[("auth/log-in.toml", LOGIN), ("auth/me.toml", ME)]);
    ok(&registry, "workspace.open", json!({ "path": root }));

    let login = ok(
        &registry,
        "request.send",
        json!({ "id": "auth/log-in", "run": "r1" }),
    );
    assert_eq!(login["assertions"]["passed"], 4, "{login:#}");
    assert_eq!(login["assertions"]["failed"], 0);
    assert_eq!(
        login["captures"],
        json!([
            { "name": "token", "secret": true },
            { "name": "user_id", "value": "7" },
        ])
    );
    // The captured token is masked in the login's own response.
    let text = login.to_string();
    assert!(!text.contains(TOKEN), "{text}");
    assert!(login["body"].as_str().unwrap().contains("••••"));
    assert_eq!(login["secrets_masked"], true);

    let me = ok(
        &registry,
        "request.send",
        json!({ "id": "auth/me", "run": "r1" }),
    );
    let sent = api.sent.lock().unwrap().last().cloned().unwrap();
    assert!(sent.url.ends_with("/users/7"));
    assert!(
        sent.headers
            .iter()
            .any(|h| h.value == format!("Bearer {TOKEN}"))
    );
    // The echoed token is masked in the body and in the failure message.
    assert!(!me.to_string().contains(TOKEN), "{me:#}");
    assert_eq!(me["assertions"]["failed"], 1);
    let failed = me["assertions"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["ok"] == false)
        .unwrap();
    assert_eq!(failed["target"], "$.echo");
    assert_eq!(failed["actual"], "\"Bearer ••••\"");

    // The values stay in the run: names (and plain values) only.
    let listed = ok(&registry, "capture.list", json!({ "run": "r1" }));
    assert_eq!(listed, json!({ "captures": login["captures"] }));
    assert!(!listed.to_string().contains(TOKEN));

    // Another run (or none) doesn't see them.
    let e = call(
        &registry,
        "request.send",
        json!({ "id": "auth/me", "run": "r2" }),
    )
    .unwrap_err();
    assert_eq!(e.details.unwrap()["missing"], json!(["user_id", "token"]));
    assert!(call(&registry, "request.send", json!({ "id": "auth/me" })).is_err());

    assert_eq!(
        ok(&registry, "capture.clear", json!({ "run": "r1" })),
        json!({ "cleared": 2 })
    );
    assert!(
        call(
            &registry,
            "request.send",
            json!({ "id": "auth/me", "run": "r1" })
        )
        .is_err()
    );
}

#[test]
fn inline_sends_take_expect_and_capture() {
    let api = Arc::new(FakeApi::default());
    let registry = registry(api);
    let out = ok(
        &registry,
        "request.send",
        json!({
            "request": {
                "method": "POST",
                "url": "https://api.test/login",
                "expect": { "status": "2xx", "json": { "$.user.name": "bob" } },
                "capture": { "uid": { "from": "$.user.id", "secret": true } }
            },
            "run": "inline",
        }),
    );
    assert_eq!(out["assertions"]["failed"], 1);
    assert_eq!(
        out["assertions"]["results"][1],
        json!({ "check": "json", "target": "$.user.name", "expected": "\"bob\"", "ok": false, "actual": "\"ada\"" })
    );
    assert_eq!(out["captures"], json!([{ "name": "uid", "secret": true }]));

    // A request without checks has no `assertions`.
    let plain = ok(
        &registry,
        "request.send",
        json!({ "request": { "url": "https://api.test/x" } }),
    );
    assert!(plain.get("assertions").is_none());
    assert!(plain.get("captures").is_none());

    // Bad checks are invalid input.
    let e = call(
        &registry,
        "request.send",
        json!({ "request": { "url": "https://api.test/x", "expect": { "status": "abc" } } }),
    )
    .unwrap_err();
    assert_eq!(e.code, dispatcher_core::action::ErrorCode::InvalidInput);
}

#[test]
fn request_update_replaces_expect_and_capture() {
    let registry = registry(Arc::new(FakeApi::default()));
    let (_dir, root) = workspace_with(&[("auth/log-in.toml", LOGIN)]);
    ok(&registry, "workspace.open", json!({ "path": root }));
    ok(
        &registry,
        "request.update",
        json!({
            "id": "auth/log-in",
            "patch": { "expect": { "status": 200, "max_ms": 300 }, "capture": {} }
        }),
    );
    let text = fs::read_to_string(Path::new(&root).join("requests/auth/log-in.toml")).unwrap();
    assert!(
        text.ends_with("[expect]\nstatus = 200\nmax_ms = 300\n"),
        "{text}"
    );
    assert!(!text.contains("[capture]"));
}
