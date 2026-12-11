//! Interpolation, scopes and request preparation.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dispatcher_core::interpolate::Resolved;
use dispatcher_core::transport::{Header, PreparedBody, PreparedRequest};
use dispatcher_core::{
    Body, EnvSecretStore, FsStore, KeyValue, Layer, MemorySecretStore, Method, PrepareError,
    Request, RequestId, Scope, ScopeError, SecretKey, SecretStore, SendMode, Workspace, prepare,
};
use indexmap::IndexMap;

const WS_ID: &str = "6f1c2d7e-3b4a-4c5d-8e9f-0a1b2c3d4e5f";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic")
}

fn vars(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn get(url: &str) -> Request {
    Request::new("t", Method::get(), url)
}

fn body_text(req: &PreparedRequest) -> String {
    match &req.body {
        PreparedBody::Bytes(b) => String::from_utf8(b.to_vec()).unwrap(),
        PreparedBody::None => panic!("no body"),
    }
}

fn header<'a>(req: &'a PreparedRequest, name: &str) -> Vec<&'a str> {
    req.headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
        .collect()
}

fn dev_key(name: &str) -> SecretKey {
    SecretKey::new(WS_ID, "dev", name)
}

/// A workspace where variables `a`..`e` are defined in 5..1 layers.
fn layered_workspace() -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("environments")).unwrap();
    fs::create_dir_all(root.join(".dispatcher")).unwrap();
    fs::write(
        root.join("dispatcher.toml"),
        format!(
            "format = 1\nname = \"L\"\nid = \"{WS_ID}\"\ndefault_environment = \"dev\"\n\n\
             [vars]\na = \"ws\"\nb = \"ws\"\nc = \"ws\"\nd = \"ws\"\ne = \"ws\"\nf = \"ws\"\n"
        ),
    )
    .unwrap();
    fs::write(
        root.join("environments/dev.toml"),
        "[vars]\na = \"env\"\nb = \"env\"\nc = \"env\"\nd = \"env\"\nf = \"env\"\n\n\
         [secrets]\na = {}\nb = {}\nc = {}\nf = {}\nunset = {}\n",
    )
    .unwrap();
    fs::write(
        root.join("environments/prod.toml"),
        "[vars]\nd = \"prod\"\n",
    )
    .unwrap();
    fs::write(
        root.join(".dispatcher/local.toml"),
        "[vars]\na = \"local\"\nb = \"local\"\n",
    )
    .unwrap();
    let ws = Workspace::load(Arc::new(FsStore::new(root))).unwrap();
    assert!(ws.diagnostics().is_empty(), "{:?}", ws.diagnostics());
    (dir, ws)
}

fn layered_secrets() -> MemorySecretStore {
    // `f` is declared but has no stored value.
    MemorySecretStore::new()
        .with(dev_key("a"), "secret-a")
        .with(dev_key("b"), "secret-b")
        .with(dev_key("c"), "secret-c")
}

#[test]
fn precedence_across_all_five_layers() {
    let (_dir, ws) = layered_workspace();
    let secrets = layered_secrets();
    let scope = Scope::for_workspace(&ws, None, vars(&[("a", "inv")]), &secrets).unwrap();
    assert_eq!(scope.environment(), Some("dev"));

    let layer = |n: &str| {
        scope
            .resolve(n)
            .unwrap()
            .map(|r| (r.layer(), r.expose().to_owned()))
    };
    assert_eq!(layer("a"), Some((Layer::Invocation, "inv".into())));
    assert_eq!(layer("b"), Some((Layer::Local, "local".into())));
    assert_eq!(layer("c"), Some((Layer::Secret, "secret-c".into())));
    assert_eq!(layer("d"), Some((Layer::Environment, "env".into())));
    assert_eq!(layer("e"), Some((Layer::Workspace, "ws".into())));
    // A declared secret with no value falls through to lower layers...
    assert_eq!(layer("f"), Some((Layer::Environment, "env".into())));
    // ...and is missing, not empty, when nothing else defines it.
    assert_eq!(layer("unset"), None);
    assert!(matches!(
        scope.resolve("c").unwrap(),
        Some(Resolved::Secret(_))
    ));

    let req = get("https://x.test/{{a}}/{{b}}/{{c}}/{{d}}/{{e}}/{{f}}");
    let prepared = prepare(&req, &scope).unwrap();
    assert_eq!(prepared.url, "https://x.test/inv/local/secret-c/env/ws/env");
    assert_eq!(prepared.secret_values, ["secret-c"]);

    let err = prepare(&get("https://x.test/{{unset}}"), &scope).unwrap_err();
    assert_eq!(err, PrepareError::MissingVariables(vec!["unset".into()]));
}

#[test]
fn explicit_and_missing_environments() {
    let (_dir, ws) = layered_workspace();
    let secrets = layered_secrets();
    let prod = Scope::for_workspace(&ws, Some("prod"), IndexMap::new(), &secrets).unwrap();
    assert_eq!(prod.environment(), Some("prod"));
    // Prod declares no secrets: dev's aren't visible.
    assert_eq!(prod.resolve("c").unwrap().unwrap().expose(), "ws");
    assert_eq!(prod.resolve("d").unwrap().unwrap().expose(), "prod");

    let err = Scope::for_workspace(&ws, Some("staging"), IndexMap::new(), &secrets).unwrap_err();
    assert_eq!(
        err,
        ScopeError::UnknownEnvironment {
            name: "staging".into(),
            available: vec!["dev".into(), "prod".into()],
        }
    );
    assert_eq!(
        err.to_string(),
        "unknown environment \"staging\" (available: dev, prod)"
    );
}

#[test]
fn no_default_environment_means_no_environment() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("dispatcher.toml"),
        format!("format = 1\nname = \"N\"\nid = \"{WS_ID}\"\n[vars]\nx = \"1\"\n"),
    )
    .unwrap();
    let ws = Workspace::load(Arc::new(FsStore::new(dir.path()))).unwrap();
    let secrets = MemorySecretStore::new();
    let scope = Scope::for_workspace(&ws, None, IndexMap::new(), &secrets).unwrap();
    assert_eq!(scope.environment(), None);
    assert_eq!(
        scope.resolve("x").unwrap().unwrap().layer(),
        Layer::Workspace
    );
}

#[test]
fn secrets_from_env_store() {
    let (_dir, ws) = layered_workspace();
    let env = EnvSecretStore::from_vars([("DISPATCHER_SECRET_UNSET", "from-ci")]);
    let scope = Scope::for_workspace(&ws, None, IndexMap::new(), &env).unwrap();
    let prepared = prepare(&get("https://x.test/?k={{unset}}"), &scope).unwrap();
    assert_eq!(prepared.url, "https://x.test/?k=from-ci");
    assert_eq!(prepared.secret_values, ["from-ci"]);
    assert_eq!(prepared.redact(&prepared.url), "https://x.test/?k=••••");
}

#[test]
fn values_are_not_interpolated_recursively() {
    let scope = Scope::from_vars(vars(&[("a", "{{b}}"), ("b", "nope")]));
    let mut req = get("https://x.test/");
    req.body = Body::Text {
        content: "[{{a}}]".into(),
        content_type: None,
    };
    let prepared = prepare(&req, &scope).unwrap();
    assert_eq!(body_text(&prepared), "[{{b}}]");
}

#[test]
fn all_missing_variables_are_collected_in_order() {
    let scope = Scope::from_vars(vars(&[("host", "x.test")]));
    let mut req = get("https://{{host}}/{{p1}}/{{p2}}");
    req.query = vec![KeyValue::new("{{qn}}", "{{p1}}")];
    req.headers = vec![
        KeyValue::new("X-A", "{{h}}"),
        KeyValue {
            enabled: false,
            ..KeyValue::new("X-B", "{{disabled}}")
        },
    ];
    req.body = Body::Form {
        fields: vec![KeyValue::new("f", "{{field}} {{p2}}")],
    };
    let err = prepare(&req, &scope).unwrap_err();
    assert_eq!(
        err,
        PrepareError::MissingVariables(["p1", "p2", "qn", "h", "field"].map(String::from).to_vec())
    );
    assert_eq!(err.to_string(), "missing variables: p1, p2, qn, h, field");
}

#[test]
fn template_errors_name_the_field() {
    let scope = Scope::from_vars(IndexMap::new());
    let mut req = get("https://x.test/");
    req.headers = vec![KeyValue::new("X", "ok"), KeyValue::new("Y", "{{oops")];
    let err = prepare(&req, &scope).unwrap_err();
    assert_eq!(
        err.to_string(),
        "headers[1].value: unterminated `{{` at byte 0"
    );
}

#[test]
fn dynamic_values() {
    let scope = Scope::from_vars(IndexMap::new());
    let err = prepare(&get("https://x.test/{{$uuid}}"), &scope).unwrap_err();
    assert_eq!(err, PrepareError::UnsupportedDynamic("uuid".into()));
    assert_eq!(err.to_string(), "unsupported dynamic value $uuid");

    // $env is off by default.
    let err = prepare(&get("https://x.test/{{$env.PATH}}"), &scope).unwrap_err();
    assert_eq!(err, PrepareError::ProcessEnvNotAllowed("PATH".into()));

    let scope = scope.allow_process_env(true);
    let path = std::env::var("PATH").unwrap();
    let mut req = get("https://x.test/");
    req.body = Body::Text {
        content: "{{ $env.PATH }}".into(),
        content_type: None,
    };
    assert_eq!(body_text(&prepare(&req, &scope).unwrap()), path);

    let err = prepare(
        &get("https://x.test/{{$env.DISPATCHER_TEST_SURELY_UNSET_VAR}}"),
        &scope,
    )
    .unwrap_err();
    assert_eq!(
        err,
        PrepareError::MissingVariables(vec!["$env.DISPATCHER_TEST_SURELY_UNSET_VAR".into()])
    );
}

#[test]
fn query_encoding() {
    let scope = Scope::from_vars(vars(&[("q", "a b&c=d")]));
    let mut req = get("https://x.test/search?existing=1&x=%20y");
    req.query = vec![
        KeyValue::new("q", "{{q}}"),
        KeyValue::new("ü name", "日本/?#+"),
        KeyValue {
            enabled: false,
            ..KeyValue::new("off", "1")
        },
        KeyValue::new("empty", ""),
        KeyValue::new("dup", "1"),
        KeyValue::new("dup", "2"),
    ];
    let prepared = prepare(&req, &scope).unwrap();
    assert_eq!(
        prepared.url,
        "https://x.test/search?existing=1&x=%20y&q=a%20b%26c%3Dd\
         &%C3%BC%20name=%E6%97%A5%E6%9C%AC%2F%3F%23%2B&empty=&dup=1&dup=2"
    );

    // No existing query; a fragment stays after the query.
    let mut req = get("https://x.test/p#frag");
    req.query = vec![KeyValue::new("a", "-._~")];
    assert_eq!(
        prepare(&req, &scope).unwrap().url,
        "https://x.test/p?a=-._~#frag"
    );

    // No enabled params: the URL is untouched (no stray `?`).
    let mut req = get("https://x.test/p");
    req.query = vec![KeyValue {
        enabled: false,
        ..KeyValue::new("a", "1")
    }];
    assert_eq!(prepare(&req, &scope).unwrap().url, "https://x.test/p");
}

#[test]
fn invalid_urls() {
    let scope = Scope::from_vars(vars(&[("path", "/relative")]));
    for url in [
        "{{path}}",
        "ftp://x.test/",
        "file:///etc/passwd",
        "not a url",
    ] {
        let err = prepare(&get(url), &scope).unwrap_err();
        assert!(
            matches!(err, PrepareError::InvalidUrl { .. }),
            "{url}: {err:?}"
        );
    }
}

#[test]
fn invalid_url_masks_secrets() {
    let secrets = MemorySecretStore::new().with(dev_key("token"), "s3cret");
    let ws = Workspace::load(Arc::new(FsStore::new(fixture()))).unwrap();
    let scope = Scope::for_workspace(&ws, None, IndexMap::new(), &secrets).unwrap();
    let err = prepare(&get("mailto:{{token}}"), &scope).unwrap_err();
    let PrepareError::InvalidUrl { url, .. } = &err else {
        panic!("{err:?}")
    };
    assert_eq!(url, "mailto:••••");
    assert!(!err.to_string().contains("s3cret"));
}

#[test]
fn content_type_rules() {
    let scope = Scope::from_vars(IndexMap::new());
    let with_body = |body: Body, headers: Vec<KeyValue>| {
        let mut req = get("https://x.test/");
        req.body = body;
        req.headers = headers;
        prepare(&req, &scope).unwrap()
    };
    let json = || Body::Json {
        content: "{\"a\": 1}".into(),
    };

    let p = with_body(json(), vec![]);
    assert_eq!(header(&p, "content-type"), ["application/json"]);
    assert_eq!(body_text(&p), "{\"a\": 1}");

    // A user header wins, case-insensitively.
    let p = with_body(
        json(),
        vec![KeyValue::new("content-TYPE", "application/vnd.api+json")],
    );
    assert_eq!(header(&p, "content-type"), ["application/vnd.api+json"]);

    // A disabled user header doesn't count.
    let p = with_body(
        json(),
        vec![KeyValue {
            enabled: false,
            ..KeyValue::new("Content-Type", "text/xml")
        }],
    );
    assert_eq!(header(&p, "content-type"), ["application/json"]);

    let p = with_body(
        Body::Text {
            content: "hi".into(),
            content_type: None,
        },
        vec![],
    );
    assert_eq!(header(&p, "content-type"), ["text/plain; charset=utf-8"]);
    let p = with_body(
        Body::Text {
            content: "<a/>".into(),
            content_type: Some("application/xml".into()),
        },
        vec![],
    );
    assert_eq!(header(&p, "content-type"), ["application/xml"]);

    let p = with_body(Body::Form { fields: vec![] }, vec![]);
    assert_eq!(
        header(&p, "content-type"),
        ["application/x-www-form-urlencoded"]
    );
    assert_eq!(p.body, PreparedBody::Bytes(Default::default()));

    let p = with_body(Body::None, vec![]);
    assert!(header(&p, "content-type").is_empty());
    assert_eq!(p.body, PreparedBody::None);

    // Invalid JSON is sent as-is.
    let p = with_body(
        Body::Json {
            content: "{nope".into(),
        },
        vec![],
    );
    assert_eq!(body_text(&p), "{nope");
}

#[test]
fn form_encoding() {
    let scope = Scope::from_vars(vars(&[("who", "Ada Lovelace")]));
    let mut req = get("https://x.test/");
    req.body = Body::Form {
        fields: vec![
            KeyValue::new("name", "{{who}}"),
            KeyValue::new("q", "a&b=c+d/é"),
            KeyValue {
                enabled: false,
                ..KeyValue::new("off", "1")
            },
            KeyValue::new("k", "1"),
            KeyValue::new("k", "2"),
        ],
    };
    let p = prepare(&req, &scope).unwrap();
    assert_eq!(
        body_text(&p),
        "name=Ada+Lovelace&q=a%26b%3Dc%2Bd%2F%C3%A9&k=1&k=2"
    );
}

#[test]
fn headers_keep_order_and_skip_disabled() {
    let scope = Scope::from_vars(vars(&[("h", "X-Name"), ("v", "val")]));
    let mut req = get("https://x.test/");
    req.headers = vec![
        KeyValue::new("{{h}}", "{{v}}"),
        KeyValue {
            enabled: false,
            ..KeyValue::new("X-Off", "1")
        },
        KeyValue::new("X-Dup", "1"),
        KeyValue::new("X-Dup", "2"),
    ];
    let p = prepare(&req, &scope).unwrap();
    let pairs: Vec<(&str, &str)> = p
        .headers
        .iter()
        .map(|h| (h.name.as_str(), h.value.as_str()))
        .collect();
    assert_eq!(pairs, [("X-Name", "val"), ("X-Dup", "1"), ("X-Dup", "2")]);
}

#[test]
fn settings_and_mode_are_copied() {
    let scope = Scope::from_vars(IndexMap::new());
    let mut req = get("https://x.test/");
    let p = prepare(&req, &scope).unwrap();
    assert_eq!((p.timeout_ms, p.follow_redirects), (None, true));
    req.settings.timeout_ms = Some(500);
    req.settings.follow_redirects = Some(false);
    req.mode = SendMode::InPage;
    let p = prepare(&req, &scope).unwrap();
    assert_eq!((p.timeout_ms, p.follow_redirects), (Some(500), false));
    assert_eq!(p.mode, SendMode::InPage);
}

#[test]
fn fixture_end_to_end() {
    let ws = Workspace::load(Arc::new(FsStore::new(fixture()))).unwrap();
    let secrets = MemorySecretStore::new()
        .with(dev_key("token"), "tok-123")
        .with(dev_key("password"), "p@ss word");
    let scope = Scope::for_workspace(&ws, None, IndexMap::new(), &secrets).unwrap();
    let request = |id: &str| {
        let (r, _) = ws.request(&RequestId::new(id).unwrap()).unwrap();
        prepare(r, &scope).unwrap()
    };

    let health = request("health");
    assert_eq!(health.url, "http://localhost:8080/health");
    assert!(health.headers.is_empty() && health.secret_values.is_empty());

    let list = request("users/list-users");
    assert_eq!(list.url, "http://localhost:8080/users?page=1&per_page=20");
    assert_eq!(
        list.headers,
        [Header {
            name: "Authorization".into(),
            value: "Bearer tok-123".into()
        }]
    );
    assert_eq!(list.secret_values, ["tok-123"]);
    let dbg = format!("{list:?}");
    assert!(!dbg.contains("tok-123"), "{dbg}");

    let create = request("users/create-user");
    assert_eq!(create.method.as_str(), "POST");
    assert_eq!(header(&create, "content-type"), ["application/json"]);
    assert_eq!(create.headers.len(), 2, "no second Content-Type");
    assert!(body_text(&create).contains("\"admin\": null"));
    assert_eq!(create.timeout_ms, Some(30000));

    let login = request("forms/login");
    assert_eq!(body_text(&login), "username=ada&password=p%40ss+word");
    assert_eq!(login.secret_values, ["p@ss word"]);
    assert_eq!(
        header(&login, "content-type"),
        ["application/x-www-form-urlencoded"]
    );

    // Without the secret, every request that needs it fails with the name.
    let empty = MemorySecretStore::new();
    let scope = Scope::for_workspace(&ws, Some("dev"), IndexMap::new(), &empty).unwrap();
    let (r, _) = ws
        .request(&RequestId::new("users/list-users").unwrap())
        .unwrap();
    assert_eq!(
        prepare(r, &scope).unwrap_err(),
        PrepareError::MissingVariables(vec!["token".into()])
    );
    // Prod has no base_url secret problems but no token either.
    let scope = Scope::for_workspace(&ws, Some("prod"), IndexMap::new(), &secrets).unwrap();
    let (r, _) = ws.request(&RequestId::new("health").unwrap()).unwrap();
    assert_eq!(
        prepare(r, &scope).unwrap().url,
        "https://api.example.com/health"
    );

    // The store trait object works through Arc too.
    let shared: Arc<dyn SecretStore> = Arc::new(secrets);
    let scope = Scope::for_workspace(&ws, None, IndexMap::new(), shared.as_ref()).unwrap();
    assert_eq!(
        scope.resolve("token").unwrap().unwrap().layer(),
        Layer::Secret
    );
}

#[test]
fn render_strings_reports_every_missing_variable() {
    use dispatcher_core::interpolate::render_strings;
    let scope = Scope::from_vars(IndexMap::from([(
        "product".to_owned(),
        "Dispatcher".to_owned(),
    )]));
    let ok = render_strings(
        &[
            ("system".into(), "You help with {{product}}.".into()),
            ("messages[0].content".into(), "plain".into()),
        ],
        &scope,
    )
    .unwrap();
    assert_eq!(ok.values, ["You help with Dispatcher.", "plain"]);
    assert!(ok.secret_values.is_empty());

    let err = render_strings(
        &[
            ("system".into(), "{{a}} {{product}}".into()),
            ("messages[0].content".into(), "{{b}} {{a}}".into()),
        ],
        &scope,
    )
    .unwrap_err();
    assert_eq!(
        err,
        PrepareError::MissingVariables(vec!["a".into(), "b".into()])
    );

    let err = render_strings(&[("system".into(), "{{".into())], &scope).unwrap_err();
    assert!(matches!(err, PrepareError::Template { field, .. } if field == "system"));
}
