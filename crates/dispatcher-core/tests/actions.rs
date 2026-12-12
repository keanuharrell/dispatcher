//! The core actions, invoked through `Registry::invoke` (validation, policy,
//! handler, events) against temp copies of the shared fixture.

// clippy.toml allows unwrap in #[test] fns; this covers the helpers too.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use dispatcher_core::RequestId;
use dispatcher_core::action::{ActionError, Caller, ErrorCode, Invocation, Registry};
use dispatcher_core::actions::register;
use dispatcher_core::events::Event;
use dispatcher_core::state::{ResponseStore, Workspaces};
use dispatcher_core::transport::{Header, Timing, TransportResponse, Transports};
use futures::executor::block_on;
use serde_json::{Value, json};
use tokio::sync::broadcast;

const FIXTURE_ID: &str = "6f1c2d7e-3b4a-4c5d-8e9f-0a1b2c3d4e5f";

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

/// A writable copy of the fixture, and its canonical root.
fn scratch() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixture(), dir.path());
    let root = fs::canonicalize(dir.path()).unwrap();
    (dir, root)
}

/// A copy of the fixture with its own workspace id.
fn scratch_with_id(id: &str) -> (tempfile::TempDir, PathBuf) {
    let (dir, root) = scratch();
    let manifest = root.join("dispatcher.toml");
    let text = fs::read_to_string(&manifest)
        .unwrap()
        .replace(FIXTURE_ID, id);
    fs::write(&manifest, text).unwrap();
    (dir, root)
}

fn registry() -> Arc<Registry> {
    let mut builder = Registry::builder();
    register(&mut builder).unwrap();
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

fn err(registry: &Registry, action: &str, input: Value) -> ActionError {
    match call(registry, action, input) {
        Ok(v) => panic!("{action} unexpectedly succeeded: {v}"),
        Err(e) => e,
    }
}

fn open(registry: &Registry, root: &Path) -> Value {
    ok(registry, "workspace.open", json!({ "path": root }))
}

/// Domain events seen so far (action lifecycle events are skipped).
fn domain_events(rx: &mut broadcast::Receiver<Event>) -> Vec<Event> {
    let mut out = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if !matches!(
            event,
            Event::ActionCompleted { .. } | Event::ActionFailed { .. }
        ) {
            out.push(event);
        }
    }
    out
}

fn fake_response(status: u16, body: &'static [u8]) -> TransportResponse {
    TransportResponse {
        status,
        http_version: "HTTP/1.1".into(),
        url: "https://api.example.com/health".into(),
        headers: vec![Header {
            name: "content-type".into(),
            value: "text/plain".into(),
        }],
        body: Bytes::from_static(body),
        timing: Timing {
            total_ms: 12.5,
            ..Timing::default()
        },
        redirects: vec![],
        remote_addr: Some("127.0.0.1:443".into()),
        secret_values: Vec::new(),
    }
}

fn store(registry: &Registry) -> Arc<ResponseStore> {
    registry.services().get::<ResponseStore>().unwrap()
}

#[test]
fn register_installs_services_and_actions() {
    let registry = registry();
    let specs = registry.specs();
    let ids: Vec<&str> = specs.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "approval.grants",
            "approval.list",
            "approval.respond",
            "approval.revoke",
            "capture.clear",
            "capture.list",
            "environment.get",
            "environment.update",
            "export.http",
            "import.curl",
            "import.har",
            "import.http",
            "network.diagnose",
            "policy.add",
            "policy.remove",
            "policy.rules",
            "policy.test",
            "request.create",
            "request.delete",
            "request.from_curl",
            "request.from_inline",
            "request.get",
            "request.send",
            "request.to_curl",
            "request.update",
            "response.get",
            "secret.delete",
            "secret.list",
            "secret.set",
            "transport.list",
            "workspace.create",
            "workspace.list",
            "workspace.open",
        ]
    );
    assert!(registry.services().contains::<Workspaces>());
    assert!(registry.services().contains::<ResponseStore>());
    assert!(registry.services().contains::<Transports>());
    assert!(
        registry
            .services()
            .contains::<Arc<dyn dispatcher_core::SecretStore>>()
    );
    for spec in registry.specs() {
        let schema = spec.input_schema.to_string();
        assert!(!schema.contains("$ref"), "{} input has a $ref", spec.id);
        assert!(
            spec.description.len() > 80,
            "{} needs a description",
            spec.id
        );
    }

    // Services the host inserted first are kept.
    let mut builder = Registry::builder().service(ResponseStore::with_history(3));
    register(&mut builder).unwrap();
    assert_eq!(
        builder
            .build()
            .services()
            .get::<ResponseStore>()
            .unwrap()
            .history_limit(),
        3
    );
}

#[test]
fn open_twice_and_list() {
    let (_dir, root) = scratch();
    fs::create_dir_all(root.join(".dispatcher")).unwrap();
    fs::write(
        root.join(".dispatcher/local.toml"),
        "[vars]\nuser_agent = \"mine\"\nmy_id = \"42\"\n",
    )
    .unwrap();
    let registry = registry();
    let mut rx = registry.events().subscribe();

    let out = open(&registry, &root);
    let ws = &out["workspace"];
    assert_eq!(ws["id"], FIXTURE_ID);
    assert_eq!(ws["name"], "Basic API");
    assert_eq!(ws["root"], root.to_str().unwrap());
    assert_eq!(ws["default_environment"], "dev");
    assert_eq!(
        ws["environments"],
        json!([
            {"key": "dev", "name": "Development", "vars": ["base_url"], "secrets": ["password", "token"]},
            {"key": "prod", "name": "Production", "vars": ["base_url"]},
        ])
    );
    // Names only: values stay in the files (and secrets in the keychain).
    assert_eq!(ws["vars"], json!(["my_id", "user_agent"]));
    assert_eq!(ws["diagnostics"], json!([]));
    let tree = out["tree"].as_array().unwrap();
    assert!(
        tree.iter()
            .any(|n| n["kind"] == "folder" && n["path"] == "users"),
        "{tree:?}"
    );
    assert!(tree.iter().any(|n| n["id"] == "health"));

    // Same root through a path inside it: same workspace, no second event.
    let again = open(&registry, &root.join("requests/users"));
    assert_eq!(again["workspace"]["root"], ws["root"]);
    let workspaces = registry.services().get::<Workspaces>().unwrap();
    assert_eq!(workspaces.list().len(), 1);
    let a = workspaces.open(&root).unwrap();
    let b = workspaces.resolve(Some(FIXTURE_ID)).unwrap();
    assert!(a.ptr_eq(&b));

    assert_eq!(
        domain_events(&mut rx),
        [Event::WorkspaceOpened {
            workspace_id: FIXTURE_ID.into(),
            root: root.to_str().unwrap().into(),
        }]
    );

    let list = ok(&registry, "workspace.list", json!({}));
    assert_eq!(
        list,
        json!({"workspaces": [{
            "id": FIXTURE_ID,
            "name": "Basic API",
            "root": root.to_str().unwrap(),
            "request_count": 4,
        }]})
    );

    let missing = err(
        &registry,
        "workspace.open",
        json!({"path": "/definitely/not/here"}),
    );
    assert_eq!(missing.code, ErrorCode::NotFound);
    let empty = tempfile::tempdir().unwrap();
    let no_ws = err(&registry, "workspace.open", json!({"path": empty.path()}));
    assert_eq!(no_ws.code, ErrorCode::NotFound);
    assert!(
        no_ws.message.contains("dispatcher.toml"),
        "{}",
        no_ws.message
    );
}

#[test]
fn create_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("new/api");
    let registry = registry();
    let mut rx = registry.events().subscribe();

    let out = ok(
        &registry,
        "workspace.create",
        json!({
            "path": target,
            "name": "Demo",
            "vars": { "user_agent": "demo" },
            "environments": {
                "prod": { "name": "Production", "vars": { "base_url": "https://api.example.com" } },
                "local": { "vars": { "base_url": "http://localhost:8080" } },
            },
            "default_environment": "local",
        }),
    );
    let root = fs::canonicalize(&target).unwrap();
    let ws = &out["workspace"];
    assert_eq!(ws["name"], "Demo");
    assert_eq!(ws["root"], root.to_str().unwrap());
    assert_eq!(ws["default_environment"], "local");
    assert_eq!(
        ws["environments"],
        json!([
            {"key": "local", "name": "local", "vars": ["base_url"]},
            {"key": "prod", "name": "Production", "vars": ["base_url"]},
        ])
    );
    assert_eq!(out["tree"], json!([]));
    let id = ws["id"].as_str().unwrap();
    assert_ne!(id, FIXTURE_ID);
    assert_eq!(
        domain_events(&mut rx),
        [Event::WorkspaceOpened {
            workspace_id: id.into(),
            root: root.to_str().unwrap().into(),
        }]
    );

    let manifest = fs::read_to_string(root.join("dispatcher.toml")).unwrap();
    assert_eq!(
        manifest,
        format!(
            "format = 1\nname = \"Demo\"\nid = \"{id}\"\ndefault_environment = \"local\"\n\n[vars]\nuser_agent = \"demo\"\n"
        )
    );
    assert_eq!(
        fs::read_to_string(root.join("environments/prod.toml")).unwrap(),
        "name = \"Production\"\n\n[vars]\nbase_url = \"https://api.example.com\"\n"
    );
    assert!(root.join("requests").is_dir());
    assert_eq!(
        fs::read_to_string(root.join(".gitignore")).unwrap(),
        ".dispatcher/\n"
    );

    // It is open: request.create works without naming it.
    let created = ok(
        &registry,
        "request.create",
        json!({ "name": "Health", "url": "{{base_url}}/health" }),
    );
    assert_eq!(created["id"], "health");

    // A second create there is a conflict; nothing is overwritten.
    let again = err(&registry, "workspace.create", json!({ "path": target }));
    assert_eq!(again.code, ErrorCode::Conflict);
    assert_eq!(
        fs::read_to_string(root.join("dispatcher.toml")).unwrap(),
        manifest
    );
}

#[test]
fn create_workspace_defaults_and_validation() {
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    let target = dir.path().join("my-api");
    let out = ok(&registry, "workspace.create", json!({ "path": target }));
    assert_eq!(out["workspace"]["name"], "my-api");
    assert_eq!(out["workspace"]["default_environment"], "dev");
    assert_eq!(
        out["workspace"]["environments"],
        json!([{"key": "dev", "name": "Development"}])
    );

    for (input, path) in [
        (json!({ "path": "relative/dir" }), "/path"),
        (
            json!({ "path": dir.path().join("a"), "default_environment": "prod" }),
            "/default_environment",
        ),
        (
            json!({ "path": dir.path().join("b"), "environments": { "../up": {} } }),
            "/environments/../up",
        ),
    ] {
        let e = err(&registry, "workspace.create", input);
        assert_eq!(e.code, ErrorCode::InvalidInput, "{e:?}");
        assert_eq!(e.details.as_ref().unwrap()[0]["path"], path, "{e:?}");
    }
    assert!(!dir.path().join("a").exists());
}

#[test]
fn get_request() {
    let (_dir, root) = scratch();
    let registry = registry();
    open(&registry, &root);
    let out = ok(&registry, "request.get", json!({"id": "users/create-user"}));
    assert_eq!(out["request"]["name"], "Create user");
    assert_eq!(out["request"]["method"], "POST");
    assert_eq!(out["request"]["headers"][0]["name"], "Authorization");
    assert_eq!(out["request"]["body"]["type"], "json");
    assert_eq!(out["request"]["settings"]["timeout_ms"], 30000);
    let revision = out["revision"].as_str().unwrap();
    assert_eq!(revision.len(), 16);

    let missing = err(&registry, "request.get", json!({"id": "nope"}));
    assert_eq!(missing.code, ErrorCode::NotFound);

    // A broken file reports its parse error instead of plain not_found.
    fs::write(root.join("requests/health.toml"), "name = ").unwrap();
    let broken = err(&registry, "request.get", json!({"id": "health"}));
    assert_eq!(broken.code, ErrorCode::Failed);
    assert!(broken.details.unwrap()["diagnostic"]["line"].is_number());
}

#[test]
fn create_with_slug_collisions() {
    let (_dir, root) = scratch();
    let registry = registry();
    open(&registry, &root);

    let first = ok(&registry, "request.create", json!({"name": "Health"}));
    assert_eq!(first["id"], "health-2");
    assert_eq!(
        first["request"],
        json!({"name": "Health", "method": "GET", "url": ""})
    );
    let second = ok(&registry, "request.create", json!({"name": "health!"}));
    assert_eq!(second["id"], "health-3");

    let nested = ok(
        &registry,
        "request.create",
        json!({"folder": "/users/", "name": "List users", "method": "get", "url": "{{base_url}}/users"}),
    );
    assert_eq!(nested["id"], "users/list-users-2");
    assert_eq!(nested["request"]["method"], "GET");

    let deep = ok(
        &registry,
        "request.create",
        json!({"folder": "admin/audit", "name": "Événements récents"}),
    );
    assert_eq!(deep["id"], "admin/audit/v-nements-r-cents");
    let file = root.join("requests/admin/audit/v-nements-r-cents.toml");
    let text = fs::read_to_string(file).unwrap();
    assert!(text.contains("name = \"Événements récents\""), "{text}");
    assert_eq!(
        ok(
            &registry,
            "request.get",
            json!({"id": "admin/audit/v-nements-r-cents"})
        )["revision"],
        deep["revision"]
    );

    // A file that exists but doesn't parse still blocks its id.
    fs::write(root.join("requests/broken.toml"), "nope = ").unwrap();
    let out = ok(&registry, "request.create", json!({"name": "Broken"}));
    assert_eq!(out["id"], "broken-2");

    let bad = err(
        &registry,
        "request.create",
        json!({"folder": "a/../b", "name": "x"}),
    );
    assert_eq!(bad.code, ErrorCode::InvalidInput);
}

#[test]
fn update_with_each_patch_op() {
    let (_dir, root) = scratch();
    let registry = registry();
    open(&registry, &root);
    let id = "users/create-user";
    let before = ok(&registry, "request.get", json!({"id": id}));

    let out = ok(
        &registry,
        "request.update",
        json!({
            "id": id,
            "patch": {
                "name": "Create admin",
                "method": "put",
                "url": "{{base_url}}/admins",
                "mode": "impersonated",
                "headers": [
                    {"op": "set", "name": "content-type", "value": "text/plain"},
                    {"op": "set", "name": "X-New", "value": "1", "enabled": false},
                    {"op": "remove", "name": "AUTHORIZATION"},
                    {"op": "remove", "name": "not-there"}
                ],
                "query": [
                    {"op": "replace_all", "items": [{"name": "page", "value": "1"}, {"name": "page", "value": "2"}]},
                    {"op": "set", "name": "page", "value": "3"},
                    {"op": "set", "name": "Page", "value": "4"}
                ],
                "body": {"type": "text", "content": "hello"},
                "settings": {"timeout_ms": null, "follow_redirects": false}
            }
        }),
    );
    let request = &out["request"];
    assert_eq!(request["name"], "Create admin");
    assert_eq!(request["method"], "PUT");
    assert_eq!(request["url"], "{{base_url}}/admins");
    assert_eq!(request["mode"], "impersonated");
    assert_eq!(
        request["headers"],
        json!([
            {"name": "content-type", "value": "text/plain"},
            {"name": "X-New", "value": "1", "enabled": false}
        ])
    );
    assert_eq!(
        request["query"],
        json!([{"name": "page", "value": "3"}, {"name": "Page", "value": "4"}])
    );
    assert_eq!(request["body"], json!({"type": "text", "content": "hello"}));
    assert_eq!(request["settings"], json!({"follow_redirects": false}));
    assert_ne!(out["revision"], before["revision"]);

    // Saved to disk, keeping the hand-written comments.
    let text = fs::read_to_string(root.join("requests/users/create-user.toml")).unwrap();
    assert!(text.contains("# Creates a user. Hand-edited"), "{text}");
    assert!(text.contains("name = \"Create admin\""), "{text}");
    let reread = ok(&registry, "request.get", json!({"id": id}));
    assert_eq!(reread["request"], out["request"]);
    assert_eq!(reread["revision"], out["revision"]);

    // replace_all with [] clears; body none removes the body.
    let cleared = ok(
        &registry,
        "request.update",
        json!({"id": id, "patch": {
            "headers": [{"op": "replace_all", "items": []}],
            "body": {"type": "none"}
        }}),
    );
    assert!(cleared["request"].get("headers").is_none());
    assert!(cleared["request"].get("body").is_none());

    // An empty patch changes nothing and keeps the revision.
    let same = ok(&registry, "request.update", json!({"id": id, "patch": {}}));
    assert_eq!(same["revision"], cleared["revision"]);
}

#[test]
fn revision_conflicts() {
    let (_dir, root) = scratch();
    let registry = registry();
    open(&registry, &root);
    let id = "health";
    let r1 = ok(&registry, "request.get", json!({"id": id}))["revision"].clone();

    let r2 = ok(
        &registry,
        "request.update",
        json!({"id": id, "patch": {"url": "/v2"}, "expected_revision": r1}),
    )["revision"]
        .clone();

    let stale = err(
        &registry,
        "request.update",
        json!({"id": id, "patch": {"url": "/v3"}, "expected_revision": r1}),
    );
    assert_eq!(stale.code, ErrorCode::Conflict);
    assert_eq!(stale.details.as_ref().unwrap()["current_revision"], r2);
    assert_eq!(serde_json::to_value(stale.code).unwrap(), json!("conflict"));

    // A hand edit on disk makes r2 stale too.
    let path = root.join("requests/health.toml");
    fs::write(
        &path,
        "# edited by hand\nname = \"Health\"\nmethod = \"GET\"\nurl = \"/hand\"\n",
    )
    .unwrap();
    let hand = err(
        &registry,
        "request.update",
        json!({"id": id, "patch": {"name": "x"}, "expected_revision": r2}),
    );
    assert_eq!(hand.code, ErrorCode::Conflict);
    let current = hand.details.unwrap()["current_revision"].clone();
    assert_ne!(current, r2);

    // Without expected_revision, the patch applies on top of the hand edit.
    let merged = ok(
        &registry,
        "request.update",
        json!({"id": id, "patch": {"name": "Health check"}}),
    );
    assert_eq!(merged["request"]["url"], "/hand");
    assert_eq!(merged["request"]["name"], "Health check");
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .starts_with("# edited by hand")
    );

    let delete = err(
        &registry,
        "request.delete",
        json!({"id": id, "expected_revision": current}),
    );
    assert_eq!(delete.code, ErrorCode::Conflict);
    assert!(path.exists());
}

#[test]
fn delete_request() {
    let (_dir, root) = scratch();
    let registry = registry();
    open(&registry, &root);
    let rev = ok(&registry, "request.get", json!({"id": "forms/login"}))["revision"].clone();
    let out = ok(
        &registry,
        "request.delete",
        json!({"id": "forms/login", "expected_revision": rev}),
    );
    assert_eq!(out, json!({"id": "forms/login"}));
    assert!(!root.join("requests/forms/login.toml").exists());
    assert_eq!(
        err(&registry, "request.get", json!({"id": "forms/login"})).code,
        ErrorCode::NotFound
    );
    assert_eq!(
        err(&registry, "request.delete", json!({"id": "forms/login"})).code,
        ErrorCode::NotFound
    );
    // Without a revision, delete is unconditional.
    ok(&registry, "request.delete", json!({"id": "health"}));
    let list = ok(&registry, "workspace.list", json!({}));
    assert_eq!(list["workspaces"][0]["request_count"], 2);
}

#[test]
fn response_get_body_modes() {
    let (_dir, root) = scratch();
    let registry = registry();
    open(&registry, &root);
    let store = store(&registry);
    let health = RequestId::new("health").unwrap();
    let id = store.insert(
        FIXTURE_ID,
        Some(health.clone()),
        fake_response(200, b"ok \xff!"),
    );

    let text = ok(&registry, "response.get", json!({"response_id": id}));
    assert_eq!(text["id"], id.as_str());
    assert_eq!(text["workspace_id"], FIXTURE_ID);
    assert_eq!(text["request_id"], "health");
    assert_eq!(text["status"], 200);
    assert_eq!(text["http_version"], "HTTP/1.1");
    assert_eq!(text["headers"][0]["name"], "content-type");
    assert_eq!(text["timing"]["total_ms"], 12.5);
    assert_eq!(text["remote_addr"], "127.0.0.1:443");
    assert!(text["received_at_ms"].as_u64().unwrap() > 0);
    assert_eq!(text["body"], "ok \u{fffd}!");
    assert_eq!(text["body_encoding"], "utf8_lossy");
    assert_eq!(text["body_size"], 5);
    assert_eq!(text["body_truncated"], false);

    let b64 = ok(
        &registry,
        "response.get",
        json!({"response_id": id, "body": "base64"}),
    );
    assert_eq!(b64["body"], "b2sg/yE=");
    assert_eq!(b64["body_encoding"], "base64");

    let none = ok(
        &registry,
        "response.get",
        json!({"response_id": id, "body": "none"}),
    );
    assert!(none.get("body").is_none());
    assert!(none.get("body_encoding").is_none());
    assert_eq!(none["body_size"], 5);
    assert_eq!(none["body_truncated"], false);

    // By request id (latest), and the latest in the workspace.
    let utf8 = store.insert(
        FIXTURE_ID,
        Some(health),
        fake_response(503, "héllo wörld".as_bytes()),
    );
    let latest = ok(&registry, "response.get", json!({"request_id": "health"}));
    assert_eq!(latest["id"], utf8.as_str());
    assert_eq!(latest["body"], "héllo wörld");
    assert_eq!(latest["body_encoding"], "utf8");
    let adhoc = store.insert(FIXTURE_ID, None, fake_response(204, b""));
    let any = ok(&registry, "response.get", json!({"workspace": FIXTURE_ID}));
    assert_eq!(any["id"], adhoc.as_str());
    assert!(any.get("request_id").is_none());

    assert_eq!(
        err(
            &registry,
            "response.get",
            json!({"request_id": "users/list-users"})
        )
        .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        err(&registry, "response.get", json!({"response_id": "0000"})).code,
        ErrorCode::NotFound
    );
}

#[test]
fn response_get_truncates() {
    let (_dir, root) = scratch();
    let registry = registry();
    open(&registry, &root);
    let id = store(&registry).insert(FIXTURE_ID, None, fake_response(200, "aé".as_bytes()));

    // The cut falls inside "é" (2 bytes): text mode backs off to "a".
    let text = ok(
        &registry,
        "response.get",
        json!({"response_id": id, "max_bytes": 2}),
    );
    assert_eq!(text["body"], "a");
    assert_eq!(text["body_encoding"], "utf8");
    assert_eq!(text["body_truncated"], true);
    assert_eq!(text["body_size"], 3);

    let b64 = ok(
        &registry,
        "response.get",
        json!({"response_id": id, "max_bytes": 2, "body": "base64"}),
    );
    assert_eq!(b64["body"], "YcM=");
    assert_eq!(b64["body_truncated"], true);

    let exact = ok(
        &registry,
        "response.get",
        json!({"response_id": id, "max_bytes": 3}),
    );
    assert_eq!(exact["body"], "aé");
    assert_eq!(exact["body_truncated"], false);
}

#[test]
fn response_get_pages_with_offset() {
    let (_dir, root) = scratch();
    let registry = registry();
    open(&registry, &root);
    let id = store(&registry).insert(FIXTURE_ID, None, fake_response(200, b"abcdef"));
    let page = |offset: u64| {
        ok(
            &registry,
            "response.get",
            json!({"response_id": id, "offset": offset, "max_bytes": 4}),
        )
    };
    assert_eq!(page(0)["body"], "abcd");
    assert_eq!(page(0)["body_truncated"], true);
    assert_eq!(page(4)["body"], "ef");
    assert_eq!(page(4)["body_truncated"], false);
    assert_eq!(page(99)["body"], "");
    let b64 = ok(
        &registry,
        "response.get",
        json!({"response_id": id, "offset": 4, "body": "base64"}),
    );
    assert_eq!(b64["body"], "ZWY=");
}

#[test]
fn response_eviction() {
    let (_dir, root) = scratch();
    let registry = registry();
    open(&registry, &root);
    let store = store(&registry);
    let health = RequestId::new("health").unwrap();
    let ids: Vec<_> = (0..21)
        .map(|i| {
            store.insert(
                FIXTURE_ID,
                Some(health.clone()),
                fake_response(200 + i, b""),
            )
        })
        .collect();
    let other = store.insert(FIXTURE_ID, None, fake_response(200, b""));
    assert_eq!(
        err(&registry, "response.get", json!({"response_id": ids[0]})).code,
        ErrorCode::NotFound
    );
    for id in &ids[1..] {
        ok(
            &registry,
            "response.get",
            json!({"response_id": id, "body": "none"}),
        );
    }
    ok(&registry, "response.get", json!({"response_id": other}));
    assert_eq!(store.history(FIXTURE_ID, Some(&health)).len(), 20);
    assert_eq!(store.len(), 21);
}

#[test]
fn ambiguous_workspace_with_two_open() {
    let (_a, root_a) = scratch();
    let other_id = "11111111-2222-4333-8444-555555555555";
    let (_b, root_b) = scratch_with_id(other_id);
    let registry = registry();
    open(&registry, &root_a);
    open(&registry, &root_b);

    let e = err(&registry, "request.get", json!({"id": "health"}));
    assert_eq!(e.code, ErrorCode::InvalidInput);
    let details = e.details.unwrap();
    assert_eq!(details[0]["path"], "/workspace");
    let open_ids: Vec<&str> = details[0]["open_workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].as_str().unwrap())
        .collect();
    assert_eq!(open_ids.len(), 2);
    assert!(open_ids.contains(&FIXTURE_ID) && open_ids.contains(&other_id));
    assert!(e.message.contains(other_id), "{}", e.message);

    // By id, by root, and by a path inside the root.
    ok(
        &registry,
        "request.get",
        json!({"workspace": other_id, "id": "health"}),
    );
    ok(
        &registry,
        "request.get",
        json!({"workspace": root_a, "id": "health"}),
    );
    let created = ok(
        &registry,
        "request.create",
        json!({"workspace": root_b.join("requests"), "name": "Only in B"}),
    );
    assert!(root_b.join("requests/only-in-b.toml").exists());
    assert!(!root_a.join("requests/only-in-b.toml").exists());
    assert_eq!(created["id"], "only-in-b");

    let unknown = err(
        &registry,
        "request.get",
        json!({"workspace": "nope", "id": "health"}),
    );
    assert_eq!(unknown.code, ErrorCode::NotFound);

    // Two copies sharing an id: the id is ambiguous, the root is not.
    let (_c, root_c) = scratch();
    open(&registry, &root_c);
    let same_id = err(
        &registry,
        "request.get",
        json!({"workspace": FIXTURE_ID, "id": "health"}),
    );
    assert_eq!(same_id.code, ErrorCode::InvalidInput);
    ok(
        &registry,
        "request.get",
        json!({"workspace": root_c, "id": "health"}),
    );

    // Nothing open at all.
    let fresh = registry_without_workspaces();
    let none = err(&fresh, "request.get", json!({"id": "health"}));
    assert_eq!(none.code, ErrorCode::InvalidInput);
    assert!(none.message.contains("workspace.open"), "{}", none.message);
}

fn registry_without_workspaces() -> Arc<Registry> {
    registry()
}

#[test]
fn events_are_emitted() {
    let (_dir, root) = scratch();
    let registry = registry();
    let mut rx = registry.events().subscribe();
    open(&registry, &root);
    let created = ok(&registry, "request.create", json!({"name": "Ping"}));
    let id = created["id"].as_str().unwrap().to_owned();
    ok(
        &registry,
        "request.update",
        json!({"id": id, "patch": {"url": "/ping"}}),
    );
    // A no-op update and reads emit nothing.
    ok(&registry, "request.update", json!({"id": id, "patch": {}}));
    ok(&registry, "request.get", json!({"id": id}));
    ok(&registry, "request.delete", json!({"id": id}));

    let changed = |id: &str| Event::RequestChanged {
        workspace_id: FIXTURE_ID.into(),
        id: id.into(),
    };
    assert_eq!(
        domain_events(&mut rx),
        [
            Event::WorkspaceOpened {
                workspace_id: FIXTURE_ID.into(),
                root: root.to_str().unwrap().into(),
            },
            changed(&id),
            changed(&id),
            changed(&id),
        ]
    );

    // A change made outside Dispatcher is noticed (and announced) on read.
    fs::write(
        root.join("requests/health.toml"),
        "name = \"Health\"\nmethod = \"HEAD\"\nurl = \"/\"\n",
    )
    .unwrap();
    let out = ok(&registry, "request.get", json!({"id": "health"}));
    assert_eq!(out["request"]["method"], "HEAD");
    assert_eq!(domain_events(&mut rx), [changed("health")]);
}

#[test]
fn schema_validation_rejects_bad_input() {
    let (_dir, root) = scratch();
    let registry = registry();
    open(&registry, &root);
    let cases = [
        ("request.get", json!({})),
        ("request.get", json!({"id": "../etc/passwd"})),
        ("request.get", json!({"id": "health", "extra": 1})),
        ("request.create", json!({"name": ""})),
        ("request.create", json!({"name": "x", "method": "GE T"})),
        (
            "request.update",
            json!({"id": "health", "patch": {"nmae": "x"}}),
        ),
        (
            "request.update",
            json!({"id": "health", "patch": {"headers": [{"op": "upsert", "name": "a", "value": "b"}]}}),
        ),
        (
            "request.update",
            json!({"id": "health", "patch": {"headers": [{"op": "set", "name": "a"}]}}),
        ),
        (
            "request.update",
            json!({"id": "health", "patch": {"body": {"type": "xml", "content": "<a/>"}}}),
        ),
        (
            "request.update",
            json!({"id": "health", "patch": {}, "expected_revision": "not-hex"}),
        ),
        ("response.get", json!({"body": "hex"})),
        ("response.get", json!({"max_bytes": -1})),
        ("workspace.open", json!({})),
        ("workspace.list", json!({"verbose": true})),
    ];
    for (action, input) in cases {
        let e = err(&registry, action, input.clone());
        assert_eq!(e.code, ErrorCode::InvalidInput, "{action} {input}: {e:?}");
        let details = e
            .details
            .unwrap_or_else(|| panic!("{action} {input}: no details"));
        assert!(
            details[0]["path"].is_string(),
            "{action} {input}: {details}"
        );
    }
    // Nothing was written.
    let health = ok(&registry, "request.get", json!({"id": "health"}));
    assert_eq!(health["request"]["name"], "Health");
}
