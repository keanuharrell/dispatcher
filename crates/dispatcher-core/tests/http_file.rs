//! `.http` import and export: the parser table-driven and against the
//! fixtures in `tests/fixtures/http` (modelled on the JetBrains HTTP Client
//! docs and the VS Code REST Client README), the round trip, and the
//! `import.http` / `export.http` actions through `Registry::invoke`.

// clippy.toml allows unwrap in #[test] fns; this covers the helpers too.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dispatcher_core::action::{ActionError, AllowAll, Caller, ErrorCode, Invocation, Registry};
use dispatcher_core::actions::register;
use dispatcher_core::convert::{HttpDiagnosticKind as Kind, HttpImport, from_http, to_http};
use dispatcher_core::{Body, KeyValue, MemorySecretStore, Method, Request, SecretStore};
use futures::executor::block_on;
use serde_json::{Value, json};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

fn read_fixture(rel: &str) -> String {
    fs::read_to_string(fixtures().join(rel)).unwrap()
}

fn kinds(parsed: &HttpImport) -> Vec<(usize, Kind)> {
    parsed
        .diagnostics
        .iter()
        .map(|d| (d.line, d.kind))
        .collect()
}

fn requests_json(parsed: &HttpImport) -> Value {
    let requests: Vec<&Request> = parsed.requests.iter().map(|r| &r.request).collect();
    serde_json::to_value(requests).unwrap()
}

// ---- parser -----------------------------------------------------------------

/// (case, input, requests as JSON, diagnostics as (line, kind))
type Case = (&'static str, &'static str, Value, Vec<(usize, Kind)>);

#[test]
fn parses_the_basic_shapes() {
    // (case, input, requests as JSON, diagnostics as (line, kind))
    let cases: Vec<Case> = vec![
        (
            "bare URL is a GET named after its path",
            "https://x.io/users\n",
            json!([{ "name": "GET /users", "method": "GET", "url": "https://x.io/users" }]),
            vec![],
        ),
        (
            "### title, version suffix, query split, disabled header",
            "### List\nGET https://x.io/a?b=1&c=two%20words HTTP/1.1\nAccept: */*\n# X-Debug: 1\n",
            json!([{
                "name": "List", "method": "GET", "url": "https://x.io/a",
                "query": [{ "name": "b", "value": "1" }, { "name": "c", "value": "two words" }],
                "headers": [
                    { "name": "Accept", "value": "*/*" },
                    { "name": "X-Debug", "value": "1", "enabled": false },
                ],
            }]),
            vec![],
        ),
        (
            "the ### title wins over @name; JSON body by content type",
            "### Create a user\n# @name create\nPOST {{base}}/users\nContent-Type: application/json\n\n{\"a\": {{n}}}\n",
            json!([{
                "name": "Create a user", "method": "POST", "url": "{{base}}/users",
                "body": { "type": "json", "content": "{\"a\": {{n}}}" },
            }]),
            vec![],
        ),
        (
            "JSON-shaped body without a content type; trailing comments dropped",
            "POST /a\n\n[1, 2]\n\n# the next request\n// another comment\n",
            json!([{
                "name": "POST /a", "method": "POST", "url": "/a",
                "body": { "type": "json", "content": "[1, 2]" },
            }]),
            vec![],
        ),
        (
            "form and text bodies; text/plain default is implied",
            "POST /f\nContent-Type: application/x-www-form-urlencoded\n\na=1&b=x+y\n###\nPUT /t\nContent-Type: text/plain; charset=utf-8\n\nhello\nworld\n###\nPUT /csv\nContent-Type: text/csv\n\na,b\n",
            json!([
                {
                    "name": "POST /f", "method": "POST", "url": "/f",
                    "body": { "type": "form", "fields": [
                        { "name": "a", "value": "1" }, { "name": "b", "value": "x y" },
                    ] },
                },
                {
                    "name": "PUT /t", "method": "PUT", "url": "/t",
                    "body": { "type": "text", "content": "hello\nworld" },
                },
                {
                    "name": "PUT /csv", "method": "PUT", "url": "/csv",
                    "body": { "type": "text", "content": "a,b", "content_type": "text/csv" },
                },
            ]),
            vec![],
        ),
        (
            "multi-line query and settings directives",
            "# @no-redirect\n# @timeout 1500 ms\nGET /s\n    ?q=a\n    &r=b\n",
            json!([{
                "name": "GET /s", "method": "GET", "url": "/s",
                "query": [{ "name": "q", "value": "a" }, { "name": "r", "value": "b" }],
                "settings": { "timeout_ms": 1500, "follow_redirects": false },
            }]),
            vec![],
        ),
        (
            "file variables and unknown directives are reported",
            "@host = https://x.io\n@token = abc\n# @no-log\nGET {{host}}/a\n",
            json!([{ "name": "GET /a", "method": "GET", "url": "{{host}}/a" }]),
            vec![
                (1, Kind::FileVariable),
                (2, Kind::FileVariable),
                (3, Kind::Directive),
            ],
        ),
        (
            "handlers, redirects and references are skipped with line numbers",
            "GET /a\n\n> {%\n  client.log(1);\n%}\n>> out.json\n<> old.json\n",
            json!([{ "name": "GET /a", "method": "GET", "url": "/a" }]),
            vec![
                (3, Kind::ResponseHandler),
                (6, Kind::OutputRedirect),
                (7, Kind::ResponseReference),
            ],
        ),
        (
            "a handler right after the headers",
            "GET /a\nAccept: x\n> handler.js\n",
            json!([{ "name": "GET /a", "method": "GET", "url": "/a",
                     "headers": [{ "name": "Accept", "value": "x" }] }]),
            vec![(3, Kind::ResponseHandler)],
        ),
        (
            "a file body drops the body, keeps the headers",
            "POST /up\nContent-Type: application/json\n\n< ./body.json\n",
            json!([{ "name": "POST /up", "method": "POST", "url": "/up",
                     "headers": [{ "name": "Content-Type", "value": "application/json" }] }]),
            vec![(4, Kind::FileBody)],
        ),
        (
            "pre-request script, other protocols, bad lines",
            "< {% request.variables.set('a', 1) %}\nGET /a\nnot a header\n###\nGRPC localhost:50051/svc/Method\n###\n@oops\n",
            json!([{ "name": "GET /a", "method": "GET", "url": "/a" }]),
            vec![
                (1, Kind::PreRequestScript),
                (3, Kind::InvalidLine),
                (5, Kind::UnsupportedRequest),
                (7, Kind::InvalidLine),
            ],
        ),
        (
            "XML bodies are not file references",
            "POST /x\nContent-Type: application/xml\n\n<?xml version=\"1.0\"?>\n<a>1</a>\n",
            json!([{ "name": "POST /x", "method": "POST", "url": "/x",
                     "body": { "type": "text", "content": "<?xml version=\"1.0\"?>\n<a>1</a>",
                               "content_type": "application/xml" } }]),
            vec![],
        ),
        (
            "variables Dispatcher can't resolve",
            "GET /a?id={{$uuid}}\nX-User: {{$processEnv USER}}\nX-Token: {{login.response.body.token}}\n",
            json!([{ "name": "GET /a", "method": "GET", "url": "/a",
                     "query": [{ "name": "id", "value": "{{$uuid}}" }],
                     "headers": [
                         { "name": "X-User", "value": "{{$processEnv USER}}" },
                         { "name": "X-Token", "value": "{{login.response.body.token}}" },
                     ] }]),
            vec![
                (1, Kind::Variable),
                (1, Kind::Variable),
                (1, Kind::Variable),
            ],
        ),
        (
            "CRLF line endings and a BOM",
            "\u{feff}### A\r\nGET /a\r\nAccept: x\r\n\r\nbody\r\n",
            json!([{ "name": "A", "method": "GET", "url": "/a",
                     "headers": [{ "name": "Accept", "value": "x" }],
                     "body": { "type": "text", "content": "body" } }]),
            vec![],
        ),
        (
            "empty and comment-only files",
            "\n# nothing\n###\n",
            json!([]),
            vec![],
        ),
    ];
    for (case, input, expected, diagnostics) in cases {
        let parsed = from_http(input);
        assert_eq!(requests_json(&parsed), expected, "{case}");
        assert_eq!(
            kinds(&parsed),
            diagnostics,
            "{case}: {:#?}",
            parsed.diagnostics
        );
    }
}

#[test]
fn file_variable_values_hide_credentials() {
    let parsed = from_http("@host = https://x.io\n@api_token = s3cret\nGET {{host}}\n");
    let vars = serde_json::to_value(&parsed.variables).unwrap();
    assert_eq!(
        vars,
        json!([
            { "name": "host", "value": "https://x.io", "line": 1 },
            { "name": "api_token", "line": 2 },
        ])
    );
    let text = format!("{:?}", parsed.diagnostics);
    assert!(!text.contains("s3cret"), "{text}");
}

#[test]
fn jetbrains_fixture() {
    let parsed = from_http(&read_fixture("http/jetbrains.http"));
    let names: Vec<&str> = parsed
        .requests
        .iter()
        .map(|r| r.request.name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "List projects",
            "Create project",
            "Search",
            "Upload a fixture",
            "Ping with an implicit GET",
            "Random id",
        ]
    );
    let r = &parsed.requests;
    assert_eq!(r[0].line, 6);
    assert_eq!(r[0].request.query.len(), 2);
    assert!(!r[0].request.headers[1].enabled);
    let create = &r[1].request;
    assert_eq!(create.settings.follow_redirects, Some(false));
    assert_eq!(create.settings.timeout_ms, Some(5000));
    let Body::Json { content } = &create.body else {
        panic!("json body: {:?}", create.body)
    };
    let body: Value = serde_json::from_str(content).unwrap();
    assert_eq!(body["name"], "Ada's project");
    assert_eq!(r[2].request.url, "{{host}}/v1/search");
    assert_eq!(r[2].request.query[1], KeyValue::new("sort", "-stars"));
    assert!(r[3].request.body.is_none());
    assert_eq!(r[4].request.method, Method::get());
    assert_eq!(
        kinds(&parsed),
        [
            (2, Kind::FileVariable),
            (3, Kind::FileVariable),
            (22, Kind::ResponseHandler),
            (36, Kind::PreRequestScript),
            (42, Kind::FileBody),
            (47, Kind::OutputRedirect),
            (50, Kind::UnsupportedRequest),
            (53, Kind::Variable),
            (57, Kind::ResponseReference),
        ]
    );
}

#[test]
fn vscode_fixture() {
    let parsed = from_http(&read_fixture("http/vscode.http"));
    let names: Vec<&str> = parsed
        .requests
        .iter()
        .map(|r| r.request.name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "Log in",
            "Who am I",
            "Create a note",
            "Send XML",
            "Upload from disk",
            "Prompted"
        ]
    );
    let r = &parsed.requests;
    assert_eq!(
        r[0].request.body,
        Body::Form {
            fields: vec![
                KeyValue::new("username", "ada"),
                KeyValue::new("password", "{{password}}")
            ]
        }
    );
    // `Content-Type: {{contentType}}` isn't a JSON type as written: text.
    assert!(matches!(r[2].request.body, Body::Text { .. }));
    assert!(matches!(
        &r[3].request.body,
        Body::Text { content_type: Some(ct), .. } if ct == "application/xml"
    ));
    assert!(r[4].request.body.is_none());
    let kinds = kinds(&parsed);
    for expected in [
        (2, Kind::FileVariable),
        (3, Kind::FileVariable),
        (14, Kind::Variable),
        (18, Kind::Variable),
        (38, Kind::FileBody),
        (41, Kind::Directive),
    ] {
        assert!(kinds.contains(&expected), "{expected:?} in {kinds:?}");
    }
    let processenv = parsed
        .diagnostics
        .iter()
        .find(|d| d.message.contains("processEnv"))
        .unwrap();
    assert!(
        processenv.message.contains("{{$env.USER}}"),
        "{processenv:?}"
    );
}

// ---- round trip -------------------------------------------------------------

fn canonical_requests() -> Vec<Request> {
    let mut get = Request::new("List users", Method::get(), "{{base_url}}/users");
    get.query = vec![
        KeyValue::new("page", "{{page}}"),
        KeyValue::new("q", "a b&c"),
    ];
    get.headers = vec![
        KeyValue::new("Accept", "application/json"),
        KeyValue {
            name: "X-Debug".into(),
            value: "1".into(),
            enabled: false,
        },
    ];
    get.settings.follow_redirects = Some(false);
    get.settings.timeout_ms = Some(2500);

    let mut json = Request::new(
        "Create user",
        Method::post(),
        "https://api.example.com/users",
    );
    json.headers = vec![KeyValue::new("Authorization", "Bearer {{token}}")];
    json.body = Body::Json {
        content: "{\n  \"name\": \"Ada\",\n  \"age\": {{age}}\n}".into(),
    };

    let mut form = Request::new("Log in", Method::post(), "{{base_url}}/login");
    form.body = Body::Form {
        fields: vec![
            KeyValue::new("user", "ada"),
            KeyValue::new("pass", "{{password}}"),
            KeyValue::new("note", "x+y = z"),
        ],
    };

    let mut text = Request::new("Put note", Method::new("PUT").unwrap(), "/notes/1");
    text.body = Body::Text {
        content: "line one\nline two".into(),
        content_type: None,
    };
    let mut csv = Request::new("Put csv", Method::new("PUT").unwrap(), "/data");
    csv.body = Body::Text {
        content: "a,b\n1,2".into(),
        content_type: Some("text/csv".into()),
    };
    let delete = Request::new("Purge", Method::new("PURGE").unwrap(), "/cache");
    vec![get, json, form, text, csv, delete]
}

#[test]
fn round_trip_of_the_supported_subset() {
    let requests = canonical_requests();
    let refs: Vec<&Request> = requests.iter().collect();
    let (text, warnings) = to_http(&refs);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(text.contains("# X-Debug: 1\n"), "{text}");
    assert!(text.starts_with("### List users\n# @no-redirect\n# @timeout 2500 ms\n"));
    let parsed = from_http(&text);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let back: Vec<Request> = parsed.requests.into_iter().map(|r| r.request).collect();
    assert_eq!(back, requests, "{text}");
}

#[test]
fn fixtures_round_trip() {
    for name in ["jetbrains.http", "vscode.http"] {
        let first: Vec<Request> = from_http(&read_fixture(&format!("http/{name}")))
            .requests
            .into_iter()
            .map(|r| r.request)
            .collect();
        let refs: Vec<&Request> = first.iter().collect();
        let (text, _) = to_http(&refs);
        let again: Vec<Request> = from_http(&text)
            .requests
            .into_iter()
            .map(|r| r.request)
            .collect();
        assert_eq!(again, first, "{name}:\n{text}");
    }
}

#[test]
fn export_warns_about_what_http_cannot_express() {
    let mut r = Request::new("Odd", Method::post(), "/a");
    r.query = vec![KeyValue {
        name: "off".into(),
        value: "1".into(),
        enabled: false,
    }];
    r.mode = dispatcher_core::SendMode::InPage;
    r.body = Body::Text {
        content: "### not a separator".into(),
        content_type: None,
    };
    let (text, warnings) = to_http(&[&r]);
    assert!(!text.contains("off=1"), "{text}");
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    assert!(warnings.iter().all(|w| w.starts_with("Odd: ")));
}

// ---- actions ----------------------------------------------------------------

struct Setup {
    _dir: tempfile::TempDir,
    root: PathBuf,
    registry: Arc<Registry>,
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

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixtures().join("basic"), dir.path());
    let root = fs::canonicalize(dir.path()).unwrap();
    // AllowAll, so MCP callers reach the handlers' own checks.
    let mut builder = Registry::builder().policy(AllowAll);
    builder.insert_service::<Arc<dyn SecretStore>>(Arc::new(MemorySecretStore::new()));
    register(&mut builder).unwrap();
    let setup = Setup {
        _dir: dir,
        root,
        registry: builder.build(),
    };
    setup.ok("workspace.open", json!({ "path": setup.root }));
    setup
}

fn cli() -> Caller {
    Caller::Cli {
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
}

#[test]
fn import_http_creates_requests_and_reports_the_rest() {
    let s = setup();
    let path = fixtures().join("http/jetbrains.http");
    let dry = s.ok(
        "import.http",
        json!({ "path": path, "folder": "jb", "dry_run": true }),
    );
    assert_eq!(dry["imported"].as_array().unwrap().len(), 6);
    assert!(dry["imported"][0].get("id").is_none());
    assert!(!s.root.join("requests/jb").exists());

    let out = s.ok("import.http", json!({ "path": path, "folder": "jb" }));
    let ids: Vec<&str> = out["imported"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "jb/list-projects",
            "jb/create-project",
            "jb/search",
            "jb/upload-a-fixture",
            "jb/ping-with-an-implicit-get",
            "jb/random-id",
        ]
    );
    assert_eq!(out["imported"][1]["line"], 13);
    assert_eq!(
        out["variables"],
        json!([
            { "name": "host", "value": "https://api.example.com", "line": 2 },
            { "name": "api_token", "line": 3 },
        ])
    );
    assert!(
        out["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["kind"] == "response_handler" && d["line"] == 22)
    );
    assert!(
        out["warnings"][0]
            .as_str()
            .unwrap()
            .contains("host, api_token")
    );
    let created = s.ok("request.get", json!({ "id": "jb/create-project" }));
    assert_eq!(created["request"]["body"]["type"], "json");
    assert_eq!(
        created["request"]["headers"][0]["value"],
        "Bearer {{api_token}}"
    );
}

#[test]
fn import_http_scrubs_literal_credentials() {
    let s = setup();
    let content = "POST https://x.io/a\nAuthorization: Bearer s3cret\nX-Api-Key: k3y\n";
    let out = s.ok("import.http", json!({ "content": content }));
    assert_eq!(out["imported"][0]["id"], "post-a");
    let file = fs::read_to_string(s.root.join("requests/post-a.toml")).unwrap();
    assert!(!file.contains("s3cret") && !file.contains("k3y"), "{file}");
    assert!(file.contains("Bearer {{token}}"), "{file}");

    let mcp = Caller::Mcp {
        client: "test".into(),
    };
    let e = s.err_as(
        mcp,
        "import.http",
        json!({ "content": content, "credentials": "keep" }),
    );
    assert_eq!(e.code, ErrorCode::Denied);

    for bad in [
        json!({}),
        json!({ "path": "relative.http" }),
        json!({ "content": "# only a comment\n" }),
    ] {
        let e = s.err_as(cli(), "import.http", bad);
        assert_eq!(e.code, ErrorCode::InvalidInput, "{e:?}");
    }
}

#[test]
fn export_http_by_ids_folder_or_everything() {
    let s = setup();
    let all = s.ok("export.http", json!({}));
    let ids = all["ids"].as_array().unwrap();
    assert!(!ids.is_empty());
    let content = all["content"].as_str().unwrap();
    assert_eq!(
        content.matches("\n### ").count() + 1,
        ids.len(),
        "{content}"
    );

    s.ok(
        "import.http",
        json!({ "content": read_fixture("http/vscode.http"), "folder": "vs" }),
    );
    let folder = s.ok("export.http", json!({ "folder": "vs" }));
    assert_eq!(folder["ids"].as_array().unwrap().len(), 6);
    let picked = s.ok(
        "export.http",
        json!({ "ids": ["vs/who-am-i", "vs/log-in"] }),
    );
    let text = picked["content"].as_str().unwrap();
    assert!(
        text.starts_with("### Who am I\nGET {{baseUrl}}/users/me\n"),
        "{text}"
    );
    assert!(
        text.contains("### Log in\nPOST {{baseUrl}}/auth/login\n"),
        "{text}"
    );

    // Export, then import elsewhere: the same requests.
    let again = s.ok(
        "import.http",
        json!({ "content": folder["content"], "folder": "again" }),
    );
    for (a, b) in folder["ids"]
        .as_array()
        .unwrap()
        .iter()
        .zip(again["imported"].as_array().unwrap())
    {
        let first = s.ok("request.get", json!({ "id": a }));
        let second = s.ok("request.get", json!({ "id": b["id"] }));
        assert_eq!(first["request"], second["request"]);
    }

    let e = s.err_as(
        cli(),
        "export.http",
        json!({ "ids": ["vs/who-am-i"], "folder": "vs" }),
    );
    assert_eq!(e.code, ErrorCode::InvalidInput);
    let e = s.err_as(cli(), "export.http", json!({ "folder": "nope" }));
    assert_eq!(e.code, ErrorCode::NotFound);
    let e = s.err_as(cli(), "export.http", json!({ "ids": ["missing"] }));
    assert_eq!(e.code, ErrorCode::NotFound);
}
