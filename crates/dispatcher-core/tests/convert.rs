//! cURL and HAR import and export: the pure conversions against the shared
//! fixtures (`tests/fixtures/curl`, `tests/fixtures/har`), and the actions
//! through `Registry::invoke` against temp copies of the basic workspace.

// clippy.toml allows unwrap in #[test] fns; this covers the helpers too.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dispatcher_core::action::{ActionError, AllowAll, Caller, ErrorCode, Invocation, Registry};
use dispatcher_core::actions::register;
use dispatcher_core::convert::{HarFilter, from_curl, from_har, to_curl};
use dispatcher_core::{Body, KeyValue, MemorySecretStore, SecretKey, SecretStore};
use futures::executor::block_on;
use serde_json::{Value, json};

const FIXTURE_ID: &str = "6f1c2d7e-3b4a-4c5d-8e9f-0a1b2c3d4e5f";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

fn read_fixture(rel: &str) -> String {
    fs::read_to_string(fixtures().join(rel)).unwrap()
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

struct Setup {
    _dir: tempfile::TempDir,
    root: PathBuf,
    registry: Arc<Registry>,
    secrets: Arc<MemorySecretStore>,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixtures().join("basic"), dir.path());
    let root = fs::canonicalize(dir.path()).unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    // AllowAll, so agent and MCP callers reach the handlers' own checks.
    let mut builder = Registry::builder().policy(AllowAll);
    builder.insert_service::<Arc<dyn SecretStore>>(secrets.clone());
    register(&mut builder).unwrap();
    let registry = builder.build();
    let setup = Setup {
        _dir: dir,
        root,
        registry,
        secrets,
    };
    setup.ok("workspace.open", json!({ "path": setup.root }));
    setup
}

fn cli() -> Caller {
    Caller::Cli {
        client: "test".into(),
    }
}

fn mcp() -> Caller {
    Caller::Mcp {
        client: "test".into(),
    }
}

impl Setup {
    fn call_as(&self, caller: Caller, action: &str, input: Value) -> Result<Value, ActionError> {
        block_on(self.registry.invoke(Invocation::new(action, input, caller)))
    }

    fn ok(&self, action: &str, input: Value) -> Value {
        self.call_as(cli(), action, input)
            .unwrap_or_else(|e| panic!("{action} failed: {e:?}"))
    }

    fn err_as(&self, caller: Caller, action: &str, input: Value) -> ActionError {
        match self.call_as(caller, action, input) {
            Ok(v) => panic!("{action} unexpectedly succeeded: {v}"),
            Err(e) => e,
        }
    }

    fn file(&self, rel: &str) -> String {
        fs::read_to_string(self.root.join(rel)).unwrap()
    }
}

// ---- pure conversions -----------------------------------------------------

#[test]
fn chrome_fixture_parses() {
    let out = from_curl(&read_fixture("curl/chrome-post.sh")).unwrap();
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let r = out.request;
    assert_eq!(r.name, "POST /v1/projects/42/items");
    assert_eq!(r.url, "https://api.example.com/v1/projects/42/items");
    assert_eq!(
        r.query,
        [
            KeyValue::new("view", "full"),
            KeyValue::new("sort", "-created")
        ]
    );
    assert_eq!(r.headers.len(), 14);
    let Body::Json { content } = &r.body else {
        panic!("json body: {:?}", r.body)
    };
    let body: Value = serde_json::from_str(content).unwrap();
    assert_eq!(body["title"], "Ada's item");
    assert_eq!(body["notes"], "line one\nline two");
}

#[test]
fn firefox_fixture_parses() {
    let out = from_curl(&read_fixture("curl/firefox-form.sh")).unwrap();
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let r = out.request;
    assert_eq!(r.method.as_str(), "POST");
    assert!(
        r.headers
            .iter()
            .all(|h| !h.name.eq_ignore_ascii_case("content-type")),
        "implied by the form body"
    );
    assert_eq!(
        r.body,
        Body::Form {
            fields: vec![
                KeyValue::new("username", "ada"),
                KeyValue::new("password", "hunter2"),
                KeyValue::new("remember", "on"),
            ]
        }
    );
}

#[test]
fn docs_fixture_parses() {
    let out = from_curl(&read_fixture("curl/docs-get.sh")).unwrap();
    let r = out.request;
    assert_eq!(r.method.as_str(), "GET");
    assert_eq!(r.url, "https://api.github.com/user/repos");
    assert_eq!(
        r.query,
        [
            KeyValue::new("affiliation", "owner,collaborator"),
            KeyValue::new("per_page", "50"),
        ]
    );
    assert!(
        r.headers
            .contains(&KeyValue::new("Authorization", "Bearer {{GITHUB_TOKEN}}"))
    );
    assert_eq!(out.warnings.len(), 2, "{:?}", out.warnings);
    assert!(out.warnings.iter().any(|w| w.contains("jq")));
    assert!(out.warnings.iter().any(|w| w.contains("GITHUB_TOKEN")));
}

/// `to_curl` of a parsed command parses back to the same request.
#[test]
fn fixtures_round_trip() {
    for name in ["chrome-post.sh", "firefox-form.sh", "docs-get.sh"] {
        let first = from_curl(&read_fixture(&format!("curl/{name}")))
            .unwrap()
            .request;
        let (command, warnings) = to_curl(&first);
        assert!(warnings.is_empty());
        let again = from_curl(&command).unwrap();
        assert_eq!(again.request, first, "{name}:\n{command}");
        assert!(again.warnings.is_empty(), "{name}: {:?}", again.warnings);
    }
}

#[test]
fn har_fixture_filters() {
    let text = read_fixture("har/app.har");
    let out = from_har(&text, &HarFilter::default()).unwrap();
    assert_eq!(out.total, 11);
    let indices: Vec<usize> = out.entries.iter().map(|e| e.index).collect();
    assert_eq!(indices, [0, 4, 6, 7, 8]);
    assert_eq!(out.skipped["static"], 3);
    assert_eq!(out.skipped["duplicate"], 1);
    assert_eq!(out.skipped["websocket"], 1);
    assert_eq!(out.skipped["scheme"], 1);

    let me = &out.entries[1].request;
    assert_eq!(me.name, "GET /v1/me");
    assert_eq!(me.query, [KeyValue::new("include", "teams")]);
    let names: Vec<&str> = me.headers.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["accept", "authorization", "cookie"]);

    let api_json = HarFilter {
        hosts: vec!["api.example.com".into()],
        content_types: vec!["json".into()],
        ..HarFilter::default()
    };
    let out = from_har(&text, &api_json).unwrap();
    let indices: Vec<usize> = out.entries.iter().map(|e| e.index).collect();
    assert_eq!(indices, [4, 6]);
}

// ---- actions --------------------------------------------------------------

#[test]
fn from_curl_saves_without_credentials() {
    let s = setup();
    let out = s.ok(
        "request.from_curl",
        json!({ "folder": "imported", "command": read_fixture("curl/chrome-post.sh") }),
    );
    assert_eq!(out["id"], "imported/post-v1-projects-42-items");
    let file = s.file("requests/imported/post-v1-projects-42-items.toml");
    for leaked in ["eyJhbGci", "s%3AAbC", "GA1.1"] {
        assert!(!file.contains(leaked), "{leaked} leaked into:\n{file}");
    }
    assert!(file.contains("Bearer {{token}}"), "{file}");
    assert!(file.contains("{{cookie}}"), "{file}");
    let variables: Vec<&str> = out["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["variable"].as_str().unwrap())
        .collect();
    assert_eq!(variables, ["token", "cookie"]);
    assert!(
        out["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("{{token}}"))
    );
    // A second import doesn't overwrite the first.
    let again = s.ok(
        "request.from_curl",
        json!({ "folder": "imported", "name": "Again", "command": "curl https://x.io" }),
    );
    assert_eq!(again["id"], "imported/again");
}

#[test]
fn from_curl_can_store_secrets_in_an_environment() {
    let s = setup();
    s.secrets
        .set(&SecretKey::new(FIXTURE_ID, "dev", "token"), &"other".into())
        .unwrap();
    let out = s.ok(
        "request.from_curl",
        json!({
            "command": "curl https://api.example.com/x -H 'Authorization: Bearer abc' -H 'X-Api-Key: k1'",
            "secret_env": "dev",
        }),
    );
    // `token` is a dev secret holding another value, so the import gets its
    // own name and `token` keeps its value.
    assert_eq!(out["request"]["headers"][0]["value"], "Bearer {{token_2}}");
    let stored = s
        .secrets
        .get(&SecretKey::new(FIXTURE_ID, "dev", "token_2"))
        .unwrap()
        .unwrap();
    assert_eq!(stored.expose(), "abc");
    let token = s
        .secrets
        .get(&SecretKey::new(FIXTURE_ID, "dev", "token"))
        .unwrap()
        .unwrap();
    assert_eq!(token.expose(), "other");
    let env = s.file("environments/dev.toml");
    assert!(env.contains("# Names only."), "comments kept:\n{env}");
    assert!(env.contains("token_2"), "{env}");
    assert!(env.contains("x_api_key"), "{env}");
    assert!(!env.contains("abc") && !env.contains("k1"), "{env}");

    let e = s.err_as(
        cli(),
        "request.from_curl",
        json!({ "command": "curl https://x.io -H 'Cookie: a=b'", "secret_env": "staging" }),
    );
    assert_eq!(e.code, ErrorCode::InvalidInput);
}

#[test]
fn repeated_secret_env_imports_reuse_the_stored_secret() {
    let s = setup();
    let command = "curl https://api.example.com/x -H 'Authorization: Bearer abc'";
    // The first import fills the declared but unset `token`; the next ones
    // find it holds the same value.
    for round in 0..3 {
        let out = s.ok(
            "request.from_curl",
            json!({ "command": command, "secret_env": "dev" }),
        );
        assert_eq!(out["request"]["headers"][0]["value"], "Bearer {{token}}");
        assert_eq!(
            out["credentials"][0].get("existing").is_some(),
            round > 0,
            "round {round}"
        );
    }
    let token = s
        .secrets
        .get(&SecretKey::new(FIXTURE_ID, "dev", "token"))
        .unwrap()
        .unwrap();
    assert_eq!(token.expose(), "abc");
    let env = s.file("environments/dev.toml");
    assert!(!env.contains("token_2"), "{env}");
    // A different value gets its own name, once.
    for _ in 0..2 {
        let out = s.ok(
            "request.from_curl",
            json!({ "command": "curl https://api.example.com/x -H 'Authorization: Bearer other'", "secret_env": "dev" }),
        );
        assert_eq!(out["request"]["headers"][0]["value"], "Bearer {{token_2}}");
    }
    assert!(!s.file("environments/dev.toml").contains("token_3"));
}

#[test]
fn from_inline_scrubs_credentials_and_templates_the_base_url() {
    let s = setup();
    s.secrets
        .set(&SecretKey::new(FIXTURE_ID, "dev", "token"), &"t0k".into())
        .unwrap();
    let inline = json!({
        "method": "GET",
        "url": "http://localhost:8080/users?page=2",
        "headers": [
            { "name": "Authorization", "value": "Bearer t0k" },
            { "name": "X-Api-Key", "value": "k1" },
            { "name": "Accept", "value": "application/json" },
        ],
    });
    let dry = s.ok(
        "request.from_inline",
        json!({ "request": inline, "folder": "users", "name": "list", "dry_run": true }),
    );
    assert_eq!(dry.get("id"), None);
    assert_eq!(dry["env"], "dev");
    assert!(!s.root.join("requests/users/list.toml").exists());

    let out = s.ok(
        "request.from_inline",
        json!({ "request": inline, "folder": "users", "name": "list" }),
    );
    assert_eq!(out["id"], "users/list");
    assert_eq!(out["url_variable"], "base_url");
    assert_eq!(out["credentials"][0]["variable"], "token");
    assert_eq!(out["credentials"][0]["existing"], true);
    assert_eq!(out["credentials"][1]["variable"], "x_api_key");
    let file = s.file("requests/users/list.toml");
    assert!(
        file.contains("url = \"{{base_url}}/users?page=2\""),
        "{file}"
    );
    assert!(file.contains("Bearer {{token}}"), "{file}");
    assert!(!file.contains("t0k") && !file.contains("k1"), "{file}");
    // Without secret_env, new values aren't stored, and a hint says so.
    assert!(out["warnings"][0].as_str().unwrap().contains("x_api_key"));
    assert!(!out["warnings"][0].as_str().unwrap().contains("{{token}}"));

    // With secret_env they are, and declared.
    let out = s.ok(
        "request.from_inline",
        json!({ "request": { "url": "https://elsewhere.io/a", "headers": [{ "name": "X-Api-Key", "value": "k2" }] }, "secret_env": "dev" }),
    );
    assert_eq!(out["request"]["url"], "https://elsewhere.io/a");
    assert_eq!(out["id"], "get-a");
    let stored = s
        .secrets
        .get(&SecretKey::new(FIXTURE_ID, "dev", "x_api_key"))
        .unwrap()
        .unwrap();
    assert_eq!(stored.expose(), "k2");
    assert!(s.file("environments/dev.toml").contains("x_api_key"));

    let e = s.err_as(
        mcp(),
        "request.from_inline",
        json!({ "request": inline, "secret_env": "dev" }),
    );
    assert_eq!(e.code, ErrorCode::Denied);
}

#[test]
fn agents_cannot_test_guesses_against_stored_secrets() {
    let s = setup();
    s.secrets
        .set(
            &SecretKey::new(FIXTURE_ID, "dev", "token"),
            &"right-guess".into(),
        )
        .unwrap();
    let try_guess = |guess: &str, dry_run: bool| {
        s.call_as(
            mcp(),
            "request.from_inline",
            json!({
                "request": { "url": "https://x.io/a", "headers": [{ "name": "Authorization", "value": format!("Bearer {guess}") }] },
                "dry_run": dry_run,
            }),
        )
        .unwrap()
    };
    for dry_run in [true, false] {
        let mut right = try_guess("right-guess", dry_run);
        let mut wrong = try_guess("wrong-guess", dry_run);
        assert_eq!(
            right["credentials"], wrong["credentials"],
            "dry_run {dry_run}"
        );
        assert_eq!(right["credentials"][0].get("existing"), None);
        assert_eq!(right["request"]["headers"], wrong["request"]["headers"]);
        assert_eq!(right["warnings"], wrong["warnings"]);
        // Only ids and revisions may differ (two saves).
        for out in [&mut right, &mut wrong] {
            out.as_object_mut().unwrap().remove("id");
            out.as_object_mut().unwrap().remove("revision");
        }
        if dry_run {
            assert_eq!(right, wrong);
        }
    }
    // The user's own client does get the comparison.
    let out = s.ok(
        "request.from_inline",
        json!({ "request": { "url": "https://x.io/a", "headers": [{ "name": "Authorization", "value": "Bearer right-guess" }] }, "dry_run": true }),
    );
    assert_eq!(out["credentials"][0]["existing"], true);
}

#[test]
fn from_inline_scrubs_bodies_and_userinfo() {
    let s = setup();
    let out = s.ok(
        "request.from_inline",
        json!({
            "name": "login",
            "request": {
                "method": "POST",
                "url": "http://u:pw123@host.io/x",
                "body": { "type": "text", "content_type": "application/x-www-form-urlencoded",
                          "content": "grant_type=cc&client_secret=SEKRIT" },
            },
        }),
    );
    let file = s.file(&format!("requests/{}.toml", out["id"].as_str().unwrap()));
    assert!(
        !file.contains("pw123") && !file.contains("SEKRIT"),
        "{file}"
    );
    let out = s.ok(
        "request.from_inline",
        json!({ "name": "json", "request": { "method": "POST", "url": "http://h.io/l",
                "body": { "type": "json", "content": "{\"username\":\"a\",\"password\":\"hunter2\"}" } } }),
    );
    let file = s.file(&format!("requests/{}.toml", out["id"].as_str().unwrap()));
    assert!(!file.contains("hunter2"), "{file}");
    assert!(file.contains("{{password}}"), "{file}");
}

#[test]
fn agents_cannot_keep_or_store_credentials() {
    let s = setup();
    for input in [
        json!({ "command": "curl https://x.io", "credentials": "keep" }),
        json!({ "command": "curl https://x.io", "secret_env": "dev" }),
    ] {
        let e = s.err_as(mcp(), "request.from_curl", input);
        assert_eq!(e.code, ErrorCode::Denied);
    }
    let e = s.err_as(
        mcp(),
        "import.har",
        json!({ "content": "{\"log\":{}}", "credentials": "keep" }),
    );
    assert_eq!(e.code, ErrorCode::Denied);
    // The default is fine.
    s.call_as(
        mcp(),
        "request.from_curl",
        json!({ "command": "curl https://x.io" }),
    )
    .unwrap();
}

#[test]
fn import_curl_parses_without_saving() {
    let s = setup();
    let out = s.ok(
        "import.curl",
        json!({ "command": "curl -k -u ada:pw https://x.io/a", "credentials": "drop" }),
    );
    assert_eq!(out["request"]["name"], "GET /a");
    assert_eq!(out["request"].get("headers"), None, "dropped");
    assert_eq!(out["credentials"][0]["action"], "dropped");
    assert!(out["warnings"][0].as_str().unwrap().contains("-k"));
    assert!(!s.root.join("requests/get-a.toml").exists());

    let e = s.err_as(cli(), "import.curl", json!({ "command": "wget x" }));
    assert_eq!(e.code, ErrorCode::InvalidInput);
}

#[test]
fn to_curl_keeps_variables_or_resolves_with_masking() {
    let s = setup();
    let out = s.ok("request.to_curl", json!({ "id": "users/create-user" }));
    let command = out["command"].as_str().unwrap();
    assert!(
        command.starts_with("curl '{{base_url}}/users'"),
        "{command}"
    );
    assert!(command.contains("Bearer {{token}}"));

    s.secrets
        .set(
            &SecretKey::new(FIXTURE_ID, "dev", "token"),
            &"tok-secret".into(),
        )
        .unwrap();
    let out = s.ok(
        "request.to_curl",
        json!({ "id": "users/create-user", "resolve": true, "env": "dev" }),
    );
    let command = out["command"].as_str().unwrap();
    assert!(
        command.starts_with("curl http://localhost:8080/users"),
        "{command}"
    );
    assert!(command.contains("Bearer ••••"), "{command}");
    assert!(!command.contains("tok-secret"));

    let reveal = json!({ "id": "users/create-user", "resolve": true, "reveal_secrets": true });
    let out = s.ok("request.to_curl", reveal.clone());
    assert!(
        out["command"]
            .as_str()
            .unwrap()
            .contains("Bearer tok-secret")
    );
    let e = s.err_as(mcp(), "request.to_curl", reveal);
    assert_eq!(e.code, ErrorCode::Denied);

    let e = s.err_as(
        cli(),
        "request.to_curl",
        json!({ "id": "users/create-user", "resolve": true, "env": "prod" }),
    );
    assert_eq!(e.code, ErrorCode::InvalidInput);
    assert_eq!(e.details.unwrap()["missing"], json!(["token"]));
}

#[test]
fn import_har_creates_requests_with_shared_variables() {
    let s = setup();
    let path = fixtures().join("har/app.har");
    let dry = s.ok(
        "import.har",
        json!({ "path": path, "folder": "app", "dry_run": true }),
    );
    assert_eq!(dry["imported"].as_array().unwrap().len(), 5);
    assert!(dry["imported"][0].get("id").is_none());
    assert!(!s.root.join("requests/app").exists());

    let out = s.ok("import.har", json!({ "path": path, "folder": "app" }));
    let ids: Vec<&str> = out["imported"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "app/get-dashboard",
            "app/get-v1-me",
            "app/post-v1-projects",
            "app/delete-v1-projects-7",
            "app/get-collect",
        ]
    );
    assert_eq!(out["skipped"]["static"], 3);
    let credentials = out["credentials"].as_array().unwrap();
    let summary: Vec<(String, u64)> = credentials
        .iter()
        .map(|c| {
            (
                c["variable"].as_str().unwrap().to_owned(),
                c["count"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("cookie".into(), 2),
            ("token".into(), 2),
            ("x_api_key".into(), 1),
            ("token_2".into(), 1),
        ]
    );
    for id in &ids {
        let file = s.file(&format!("requests/{id}.toml"));
        for leaked in ["sess-123", "tok-abc", "tok-other", "key-999"] {
            assert!(!file.contains(leaked), "{leaked} in {id}:\n{file}");
        }
    }
    let me = s.ok("request.get", json!({ "id": "app/get-v1-me" }));
    assert_eq!(me["request"]["headers"][1]["value"], "Bearer {{token}}");

    let limited = s.ok(
        "import.har",
        json!({ "content": read_fixture("har/app.har"), "folder": "lim", "limit": 2 }),
    );
    assert_eq!(limited["imported"].as_array().unwrap().len(), 2);
    assert_eq!(limited["skipped"]["limit"], 3);

    for bad in [
        json!({}),
        json!({ "path": "relative.har" }),
        json!({ "content": "not json" }),
    ] {
        let e = s.err_as(cli(), "import.har", bad);
        assert_eq!(e.code, ErrorCode::InvalidInput);
    }
}
