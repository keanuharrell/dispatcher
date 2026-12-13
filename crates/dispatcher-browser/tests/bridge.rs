//! The bridge end to end, without a browser: a registry with the browser
//! module, the bridge socket in a temp dir, and a fake extension peer
//! speaking the protocol (directly, or through the native-host relay).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dispatcher_browser::native_host::{self, NativeHostOptions};
use dispatcher_browser::wire::{DEV_EXTENSION_ID, MAX_TO_EXTENSION_BYTES, extension_origin};
use dispatcher_browser::{BridgeServer, BrowserOptions, BrowserPolicy, cookie_key};
use dispatcher_core::action::{
    ActionError, AllowAll, ApprovalBroker, AuditRecord, AuditSink, BrokerMode, Caller, ErrorCode,
    InteractivePolicy, Invocation, Registry,
};
use dispatcher_core::events::Event;
use dispatcher_core::secrets::{MemorySecretStore, SecretStore};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader, DuplexStream};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

const WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Audit(Mutex<Vec<AuditRecord>>);

impl AuditSink for Audit {
    fn record(&self, record: &AuditRecord) {
        self.0.lock().unwrap().push(record.clone());
    }
}

struct Fixture {
    registry: Arc<Registry>,
    secrets: Arc<MemorySecretStore>,
    audit: Arc<Audit>,
    socket: PathBuf,
    workspace: PathBuf,
    _server: BridgeServer,
    _dir: tempfile::TempDir,
}

fn cli() -> Caller {
    Caller::Cli {
        client: "test".into(),
    }
}

fn agent() -> Caller {
    Caller::Agent {
        session: "s1".into(),
    }
}

/// A registry like the host's: core actions, the browser module, the
/// browser policy around `InteractivePolicy` (or `AllowAll`), a
/// no-responder broker, an audit collector, in-memory secrets.
async fn fixture(interactive: bool) -> Fixture {
    fixture_with(interactive, ApprovalBroker::new(BrokerMode::NoResponder)).await
}

/// [`fixture`] with the given approval broker.
async fn fixture_with(interactive: bool, broker: ApprovalBroker) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let audit = Arc::new(Audit::default());
    let mut builder = Registry::builder()
        .approvals(broker)
        .audit(SharedAudit(Arc::clone(&audit)));
    builder.insert_service::<Arc<dyn SecretStore>>(secrets.clone());
    dispatcher_core::actions::register(&mut builder).unwrap();
    let bridge = dispatcher_browser::register(
        &mut builder,
        BrowserOptions {
            config_path: Some(dir.path().join("browser.toml")),
            audit: Some(audit.clone()),
            native_host: Default::default(),
            agent_browsing: Some(false),
        },
    )
    .unwrap();
    let inner: Arc<dyn dispatcher_core::action::ApprovalPolicy> = if interactive {
        Arc::new(InteractivePolicy::new())
    } else {
        Arc::new(AllowAll)
    };
    let mut policy = BrowserPolicy::new(inner, bridge);
    if let Some(ws) = builder.get_service::<dispatcher_core::state::Workspaces>() {
        policy = policy.with_workspaces(ws);
    }
    if let Some(captures) = builder.get_service::<dispatcher_core::state::CaptureStore>() {
        policy = policy.with_captures(captures);
    }
    let registry = builder.policy(policy).build();
    dispatcher_browser::bind(&registry, tokio::runtime::Handle::current());
    let daemon_socket = dir.path().join("daemon.sock");
    let server = dispatcher_browser::serve(&registry, &daemon_socket)
        .unwrap()
        .unwrap();
    let socket = server.path().to_owned();

    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join("requests")).unwrap();
    std::fs::write(
        workspace.join("dispatcher.toml"),
        "format = 1\nname = \"Test\"\nid = \"0f6c2d7e-1111-4222-8333-444455556666\"\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join("requests/me.toml"),
        "name = \"Me\"\nmethod = \"POST\"\nurl = \"https://app.test/api/me\"\nmode = \"in_page\"\n\n\
         [[headers]]\nname = \"Authorization\"\nvalue = \"Bearer {{token}}\"\n\n[body]\ntype = \"text\"\ncontent = \"hi\"\n",
    )
    .unwrap();
    let fx = Fixture {
        registry,
        secrets,
        audit,
        socket,
        workspace,
        _server: server,
        _dir: dir,
    };
    fx.call(cli(), "workspace.open", json!({ "path": fx.workspace }))
        .await
        .unwrap();
    fx
}

struct SharedAudit(Arc<Audit>);
impl AuditSink for SharedAudit {
    fn record(&self, record: &AuditRecord) {
        self.0.record(record);
    }
}

impl Fixture {
    async fn call(&self, caller: Caller, action: &str, input: Value) -> Result<Value, ActionError> {
        self.registry
            .invoke(Invocation::new(action, input, caller))
            .await
    }

    /// Calls `action` on a separate task, so a fake peer can answer the
    /// command it sends.
    fn spawn_call(
        &self,
        caller: Caller,
        action: &str,
        input: Value,
    ) -> tokio::task::JoinHandle<Result<Value, ActionError>> {
        let registry = Arc::clone(&self.registry);
        let invocation = Invocation::new(action, input, caller);
        tokio::spawn(async move { registry.invoke(invocation).await })
    }
}

/// A fake extension on the bridge socket (as if relayed by a native host).
struct Peer {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl Peer {
    async fn raw(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).await.unwrap();
        let (read, writer) = stream.into_split();
        Self {
            reader: BufReader::new(read),
            writer,
        }
    }

    async fn connect(socket: &Path) -> (Self, Value) {
        let mut peer = Self::raw(socket).await;
        peer.hello(DEV_EXTENSION_ID, DEV_EXTENSION_ID, 1).await;
        let welcome = peer.recv().await.expect("welcome");
        assert_eq!(welcome["type"], "welcome", "{welcome}");
        (peer, welcome)
    }

    async fn hello(&mut self, origin_id: &str, id: &str, protocol: u32) {
        self.send(json!({"type": "native_hello", "protocol": 1,
            "origin": extension_origin(origin_id),
            "native_host": {"version": "0.1.0", "pid": 1}}))
            .await;
        self.send(json!({"type": "hello", "protocol": protocol,
            "extension": {"id": id, "version": "0.1.0", "user_agent": "test"}}))
            .await;
    }

    async fn send(&mut self, message: Value) {
        let mut line = serde_json::to_vec(&message).unwrap();
        line.push(b'\n');
        self.writer.write_all(&line).await.unwrap();
    }

    /// The next message, or `None` when the bridge closed the connection.
    async fn recv(&mut self) -> Option<Value> {
        let line = tokio::time::timeout(
            WAIT,
            dispatcher_browser::framing::read_line(&mut self.reader, 1 << 26),
        )
        .await
        .expect("timed out waiting for the bridge")
        .unwrap()?;
        Some(serde_json::from_slice(&line).unwrap())
    }

    /// The next message of `kind`, skipping config pushes and the like.
    async fn recv_type(&mut self, kind: &str) -> Value {
        loop {
            let message = self.recv().await.expect("connection closed");
            if message["type"] == kind {
                return message;
            }
        }
    }
}

async fn wait_connected(fx: &Fixture, want: bool) {
    for _ in 0..100 {
        let status = fx.call(cli(), "browser.status", json!({})).await.unwrap();
        if status["connected"] == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("connected never became {want}");
}

#[tokio::test(flavor = "multi_thread")]
async fn handshake_status_and_events() {
    let fx = fixture(false).await;
    let mut events = fx.registry.events().subscribe();
    let status = fx.call(cli(), "browser.status", json!({})).await.unwrap();
    assert_eq!(status["connected"], false);
    assert!(
        status["hint"]
            .as_str()
            .unwrap()
            .contains("no extension connected")
    );

    let (peer, welcome) = Peer::connect(&fx.socket).await;
    assert_eq!(welcome["protocol"], 1);
    assert_eq!(welcome["config"]["capture"]["active"], false);
    wait_connected(&fx, true).await;
    let status = fx.call(cli(), "browser.status", json!({})).await.unwrap();
    assert_eq!(status["peers"][0]["extension_id"], DEV_EXTENSION_ID);
    assert!(status.get("hint").is_none());
    let event = loop {
        let event = tokio::time::timeout(WAIT, events.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(event, Event::BrowserChanged { .. }) {
            break event;
        }
    };
    assert!(
        matches!(
            event,
            Event::BrowserChanged {
                connected: true,
                peers: 1,
                ..
            }
        ),
        "{event:?}"
    );

    drop(peer);
    wait_connected(&fx, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn untrusted_and_mismatched_peers_are_refused() {
    let fx = fixture(false).await;
    let other = "abcdefghijklmnopabcdefghijklmnop";
    for (origin, id, protocol, code) in [
        (other, other, 1, "untrusted_extension"),
        (other, DEV_EXTENSION_ID, 1, "untrusted_extension"),
        (DEV_EXTENSION_ID, DEV_EXTENSION_ID, 2, "protocol_mismatch"),
    ] {
        let mut peer = Peer::raw(&fx.socket).await;
        peer.hello(origin, id, protocol).await;
        let error = peer.recv().await.expect("an error");
        assert_eq!(error["type"], "error");
        assert_eq!(error["code"], code, "{error}");
        assert!(peer.recv().await.is_none(), "closed after the error");
    }
    // A message before native_hello is refused too.
    let mut peer = Peer::raw(&fx.socket).await;
    peer.send(
        json!({"type": "hello", "protocol": 1, "extension": {"id": DEV_EXTENSION_ID, "version": "1"}}),
    )
    .await;
    assert_eq!(peer.recv().await.unwrap()["code"], "bad_request");

    // Trusting the id in browser.toml lets it in.
    dispatcher_browser::config::add_extension_id(
        fx.registry
            .services()
            .get::<Arc<dispatcher_browser::BrowserBridge>>()
            .unwrap()
            .config()
            .path()
            .unwrap(),
        other,
    )
    .unwrap();
    let mut peer = Peer::raw(&fx.socket).await;
    peer.hello(other, other, 1).await;
    assert_eq!(peer.recv().await.unwrap()["type"], "welcome");
}

#[tokio::test(flavor = "multi_thread")]
async fn in_page_send_runs_fetch_in_the_extension() {
    let fx = fixture(false).await;
    let send = json!({"id": "me", "vars": {"token": "s3cret"}});

    // Not enabled for the domain: refused before anything is sent.
    let err = fx
        .call(cli(), "request.send", send.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Transport);
    assert_eq!(err.details.as_ref().unwrap()["kind"], "invalid_request");
    assert!(
        err.message.contains("in-page allow app.test"),
        "{}",
        err.message
    );

    fx.call(
        cli(),
        "browser.in_page.allow",
        json!({"domain": "https://App.test/"}),
    )
    .await
    .unwrap();
    // Enabled, but no extension.
    let err = fx
        .call(cli(), "request.send", send.clone())
        .await
        .unwrap_err();
    assert_eq!(err.details.as_ref().unwrap()["kind"], "connect");

    let (mut peer, welcome) = Peer::connect(&fx.socket).await;
    assert_eq!(welcome["config"]["domains"][0]["in_page"], true);
    let call = fx.spawn_call(cli(), "request.send", send.clone());
    let fetch = peer.recv_type("fetch").await;
    assert_eq!(fetch["url"], "https://app.test/api/me");
    assert_eq!(fetch["method"], "POST");
    assert_eq!(fetch["redirect"], "follow");
    assert_eq!(fetch["headers"][0]["value"], "Bearer s3cret");
    assert_eq!(fetch["body_base64"], "aGk=");
    peer.send(json!({"type": "result", "id": fetch["id"], "ok": true, "result": {
        "status": 201, "url": "https://app.test/api/me", "headers": [{"name": "content-type", "value": "application/json"}],
        "body_base64": "eyJvayI6dHJ1ZX0=", "duration_ms": 12.0, "tab_id": 7
    }}))
    .await;
    let output = call.await.unwrap().unwrap();
    assert_eq!(output["status"], 201);
    assert_eq!(output["http_version"], "in-page");
    let response = fx
        .call(
            cli(),
            "response.get",
            json!({"response_id": output["response_id"], "body": "text"}),
        )
        .await
        .unwrap();
    assert_eq!(response["body"], r#"{"ok":true}"#);

    // No tab on the origin.
    let call = fx.spawn_call(cli(), "request.send", send.clone());
    let fetch = peer.recv_type("fetch").await;
    peer.send(json!({"type": "result", "id": fetch["id"], "ok": false,
        "error": {"code": "no_tab", "message": "no tab"}}))
        .await;
    let err = call.await.unwrap().unwrap_err();
    assert_eq!(err.details.as_ref().unwrap()["kind"], "connect");
    assert!(err.message.contains("open one first"), "{}", err.message);

    // The peer leaves mid-request.
    let call = fx.spawn_call(cli(), "request.send", send);
    peer.recv_type("fetch").await;
    drop(peer);
    let err = call.await.unwrap().unwrap_err();
    assert_eq!(err.details.as_ref().unwrap()["kind"], "connect");

    // Every in-page fetch was audited with its caller, without the secret.
    let records: Vec<AuditRecord> = fx
        .audit
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.action == "browser.in_page.fetch")
        .cloned()
        .collect();
    // Refused sends are audited too.
    assert_eq!(records.len(), 5, "{records:?}");
    assert!(records.iter().all(|r| r.caller == cli()));
    assert!(!format!("{records:?}").contains("s3cret"));
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_commands_are_refused_before_sending() {
    let fx = fixture(false).await;
    fx.call(
        cli(),
        "browser.in_page.allow",
        json!({"domain": "app.test"}),
    )
    .await
    .unwrap();
    let (_peer, _) = Peer::connect(&fx.socket).await;
    let big = "x".repeat(MAX_TO_EXTENSION_BYTES);
    let err = fx
        .call(
            cli(),
            "request.send",
            json!({"id": "me", "vars": {"token": "t"}, "overrides": {"body": {"type": "text", "content": big}}}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.details.as_ref().unwrap()["kind"], "invalid_request");
    assert!(err.message.contains("1 MiB"), "{}", err.message);
}

#[tokio::test(flavor = "multi_thread")]
async fn cookies_sync_into_the_secret_store_only() {
    let fx = fixture(false).await;
    let (mut peer, _) = Peer::connect(&fx.socket).await;

    // Not allowed yet: sync is refused, pushed cookies are dropped.
    let err = fx
        .call(
            cli(),
            "browser.cookies.sync",
            json!({"domain": "example.com"}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    let cookie = json!({"name": "sid", "value": "s3cret", "domain": ".example.com", "path": "/",
        "secure": true, "http_only": true});
    peer.send(json!({"type": "cookies", "domain": "example.com", "cookies": [cookie.clone()]}))
        .await;
    // Messages on one connection are handled in order: a second hello's
    // welcome means the push was handled.
    peer.send(json!({"type": "hello", "protocol": 1, "extension": {"id": DEV_EXTENSION_ID, "version": "0.1.0"}}))
        .await;
    peer.recv_type("welcome").await;

    let allowed = fx
        .call(
            cli(),
            "browser.cookies.allow",
            json!({"domain": "example.com"}),
        )
        .await
        .unwrap();
    assert_eq!(allowed["settings"]["cookies"], true);
    let config = peer.recv_type("config").await;
    assert_eq!(config["domains"][0]["domain"], "example.com");
    assert_eq!(
        fx.secrets.get(&cookie_key("example.com")).unwrap(),
        None,
        "the earlier push was dropped"
    );

    let call = fx.spawn_call(cli(), "browser.cookies.sync", json!({}));
    let get = peer.recv_type("cookies.get").await;
    assert_eq!(get["domain"], "example.com");
    let stray = json!({"name": "x", "value": "other", "domain": "evil.org"});
    peer.send(json!({"type": "result", "id": get["id"], "ok": true,
        "result": {"cookies": [cookie, stray]}}))
        .await;
    let output = call.await.unwrap().unwrap();
    assert_eq!(
        output,
        json!({"domains": [{"domain": "example.com", "count": 1}]})
    );

    let stored = fx.secrets.get(&cookie_key("example.com")).unwrap().unwrap();
    assert!(stored.expose().contains("s3cret") && !stored.expose().contains("evil.org"));
    assert!(!format!("{stored:?}").contains("s3cret"));

    let list = fx
        .call(cli(), "browser.cookies.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["domains"][0]["synced"]["count"], 1);
    let status = fx.call(cli(), "browser.status", json!({})).await.unwrap();
    for value in [&list, &status, &output] {
        assert!(!value.to_string().contains("s3cret"), "{value}");
        assert!(!value.to_string().contains("sid"), "{value}");
    }

    let revoked = fx
        .call(
            cli(),
            "browser.cookies.revoke",
            json!({"domain": "example.com"}),
        )
        .await
        .unwrap();
    assert_eq!(revoked["deleted"], true);
    assert_eq!(fx.secrets.get(&cookie_key("example.com")).unwrap(), None);
    let toml = std::fs::read_to_string(fx._dir.path().join("browser.toml")).unwrap();
    assert!(!toml.contains("s3cret"), "{toml}");
}

#[tokio::test(flavor = "multi_thread")]
async fn synced_cookies_and_impersonation_consent_serve_request_send() {
    use dispatcher_core::session::{BrowserSession, DomainUse, SessionError, cookie_header};

    let fx = fixture(false).await;
    let (mut peer, _) = Peer::connect(&fx.socket).await;
    let session = fx
        .registry
        .services()
        .get::<Arc<dyn BrowserSession>>()
        .unwrap();

    // Nothing enabled yet.
    assert!(matches!(
        session.check("api.example.com", DomainUse::Impersonate),
        Err(SessionError::NotEnabled { .. })
    ));
    let err = session
        .cookies("https://api.example.com/v1", &cli())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("cookies allow"), "{err}");

    fx.call(
        cli(),
        "browser.impersonate.allow",
        json!({"domain": "example.com"}),
    )
    .await
    .unwrap();
    session
        .check("api.example.com", DomainUse::Impersonate)
        .unwrap();
    let domains = fx.call(cli(), "browser.domains", json!({})).await.unwrap();
    assert_eq!(domains["domains"][0]["impersonate"], true);

    fx.call(
        cli(),
        "browser.cookies.allow",
        json!({"domain": "example.com"}),
    )
    .await
    .unwrap();
    let cookies = json!([
        {"name": "sid", "value": "s3cret", "domain": ".example.com", "path": "/", "secure": true},
        {"name": "lang", "value": "en", "domain": ".example.com", "path": "/v1"},
        {"name": "www", "value": "w", "domain": "www.example.com", "path": "/"},
        {"name": "old", "value": "o", "domain": ".example.com", "path": "/", "expires": 1.0}
    ]);
    peer.send(json!({"type": "cookies", "domain": "example.com", "cookies": cookies}))
        .await;
    peer.send(json!({"type": "hello", "protocol": 1, "extension": {"id": DEV_EXTENSION_ID, "version": "0.1.0"}}))
        .await;
    peer.recv_type("welcome").await;

    let picked = session
        .cookies("https://api.example.com/v1/users", &agent())
        .await
        .unwrap();
    // Longest path first; host-only, expired and other-host cookies left out.
    assert_eq!(cookie_header(&picked), "lang=en; sid=s3cret");
    assert!(!format!("{picked:?}").contains("s3cret"));
    // Secure cookies only over https.
    let plain = session
        .cookies("http://api.example.com/", &agent())
        .await
        .unwrap();
    assert!(plain.is_empty(), "{plain:?}");

    let audit = fx.audit.0.lock().unwrap().clone();
    let uses: Vec<_> = audit
        .iter()
        .filter(|r| r.action == "browser.cookies.use")
        .collect();
    assert_eq!(uses.len(), 3);
    assert_eq!(uses[1].caller, agent());
    assert_eq!(
        uses[1].input,
        json!({"host": "api.example.com", "count": 2})
    );
    let all = serde_json::to_string(&audit).unwrap();
    assert!(!all.contains("s3cret"), "{all}");
}

#[tokio::test(flavor = "multi_thread")]
async fn capture_masks_credentials_and_saves_requests() {
    let fx = fixture(false).await;
    let err = fx
        .call(cli(), "browser.capture.start", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.details.as_ref().unwrap()["kind"], "not_connected");

    let (mut peer, _) = Peer::connect(&fx.socket).await;
    let started = fx
        .call(
            cli(),
            "browser.capture.start",
            json!({"domains": ["api.example.com"]}),
        )
        .await
        .unwrap();
    assert_eq!(started["active"], true);
    let config = peer.recv_type("config").await;
    assert_eq!(config["capture"]["active"], true);
    assert_eq!(config["capture"]["domains"], json!(["api.example.com"]));

    peer.send(json!({"type": "captured", "requests": [
        {"method": "POST", "url": "https://api.example.com/v1/users?api_token=s3cret&x=1",
         "resource_type": "xmlhttprequest",
         "request_headers": [
            {"name": "Cookie", "value": "sid=s3cret"},
            {"name": "Authorization", "value": "Bearer s3cret"},
            {"name": "Content-Type", "value": "application/json"},
            {"name": "X-Trace", "value": "abc"}],
         "request_body": "{\"name\":\"Ada\",\"password\":\"s3cret\"}", "body_encoding": "utf8",
         "status": 201, "response_headers": [{"name": "Set-Cookie", "value": "sid=s3cret"}]},
        {"method": "GET", "url": "https://other.org/", "request_headers": []}
    ]}))
    .await;

    let mut captures = json!(null);
    for _ in 0..100 {
        captures = fx.call(cli(), "browser.captures", json!({})).await.unwrap();
        if captures["total"] == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(captures["total"], 1, "{captures}");
    assert!(!captures.to_string().contains("s3cret"), "{captures}");
    let id = captures["captures"][0]["id"].as_str().unwrap().to_owned();

    let saved = fx
        .call(
            cli(),
            "browser.capture.save",
            json!({"capture_id": id, "folder": "captured"}),
        )
        .await
        .unwrap();
    assert_eq!(saved["id"], "captured/post-v1-users");
    let request = &saved["request"];
    assert_eq!(request["method"], "POST");
    // Credential-safe: the origin is the environment's, credentials are
    // variables, cookies come from the synced browser session.
    assert_eq!(request["url"], "{{base_url}}/v1/users");
    assert_eq!(request["cookies"], "browser");
    assert_eq!(
        request["headers"],
        json!([
            {"name": "Authorization", "value": "Bearer {{token}}"},
            {"name": "X-Trace", "value": "abc"}
        ])
    );
    assert_eq!(
        request["query"],
        json!([
            {"name": "api_token", "value": "{{api_token}}"},
            {"name": "x", "value": "1"}
        ])
    );
    assert_eq!(request["body"]["type"], "json");
    assert_eq!(
        request["body"]["content"],
        r#"{"name":"Ada","password":"{{password}}"}"#
    );
    assert_eq!(saved["environment"]["name"], "api-example-com");
    assert_eq!(saved["environment"]["base_url"], "https://api.example.com");
    let secrets: Vec<&str> = saved["secrets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["variable"].as_str().unwrap())
        .collect();
    assert_eq!(secrets, ["token", "api_token", "password"]);
    let file =
        std::fs::read_to_string(fx.workspace.join("requests/captured/post-v1-users.toml")).unwrap();
    assert!(
        !file.contains("s3cret") && !file.contains("Cookie"),
        "{file}"
    );

    let stopped = fx
        .call(cli(), "browser.capture.stop", json!({}))
        .await
        .unwrap();
    assert_eq!(stopped["active"], false);
    assert_eq!(peer.recv_type("config").await["capture"]["active"], false);
    let cleared = fx
        .call(cli(), "browser.capture.clear", json!({}))
        .await
        .unwrap();
    assert_eq!(cleared["cleared"], 1);
}

/// Waits until `browser.captures` holds `n` captures.
async fn captures(fx: &Fixture, n: u64) -> Value {
    let mut captures = json!(null);
    for _ in 0..100 {
        captures = fx.call(cli(), "browser.captures", json!({})).await.unwrap();
        if captures["total"] == n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(captures["total"], n, "{captures}");
    captures
}

#[tokio::test(flavor = "multi_thread")]
async fn gzip_bodies_are_saved_decoded_and_missing_ones_warned_about() {
    use base64::Engine as _;
    use std::io::Write;

    let fx = fixture(false).await;
    let (mut peer, _) = Peer::connect(&fx.socket).await;
    fx.call(cli(), "browser.capture.start", json!({}))
        .await
        .unwrap();
    peer.recv_type("config").await;

    let body = r#"{"context":{"client":{"hl":"en"}},"videoId":"abc","password":"s3cret"}"#;
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(body.as_bytes()).unwrap();
    let gz = base64::engine::general_purpose::STANDARD.encode(gz.finish().unwrap());
    peer.send(json!({"type": "captured", "requests": [
        {"method": "POST", "url": "https://www.youtube.com/youtubei/v1/next?prettyPrint=false",
         "request_headers": [
            {"name": "Content-Type", "value": "application/json"},
            {"name": "Content-Encoding", "value": "gzip"},
            {"name": "Content-Length", "value": "120"},
            {"name": "X-Goog-Visitor-Id", "value": "Cgt2aXNpdG9y"}],
         "request_body": gz, "body_encoding": "base64", "status": 200},
        {"method": "POST", "url": "https://upload.example.com/big",
         "request_headers": [
            {"name": "Content-Type", "value": "application/octet-stream"},
            {"name": "Content-Encoding", "value": "gzip"}],
         "body_omitted": "larger than the 256 KiB capture limit", "status": 200}
    ]}))
    .await;

    let list = captures(&fx, 2).await;
    assert!(!list.to_string().contains("s3cret"), "{list}");
    let gzip_id = list["captures"][0]["id"].as_str().unwrap().to_owned();
    let big_id = list["captures"][1]["id"].as_str().unwrap().to_owned();

    let saved = fx
        .call(
            cli(),
            "browser.capture.save",
            json!({"capture_id": gzip_id, "folder": "captured"}),
        )
        .await
        .unwrap();
    assert_eq!(saved["body_decoded_from"], "gzip");
    assert!(saved.get("warnings").is_none(), "{saved}");
    let request = &saved["request"];
    assert_eq!(
        request["headers"],
        json!([{"name": "X-Goog-Visitor-Id", "value": "Cgt2aXNpdG9y"}])
    );
    assert_eq!(request["body"]["type"], "json");
    let content = request["body"]["content"].as_str().unwrap();
    assert!(
        content.contains("videoId") && !content.contains("s3cret"),
        "{content}"
    );

    let saved = fx
        .call(cli(), "browser.capture.save", json!({"capture_id": big_id}))
        .await
        .unwrap();
    assert!(
        saved["request"].get("body").is_none_or(Value::is_null),
        "{saved}"
    );
    assert!(
        saved["request"]
            .get("headers")
            .is_none_or(|h| h == &json!([])),
        "{saved}"
    );
    let warning = saved["warnings"][0].as_str().unwrap();
    assert!(
        warning.contains("not captured") && warning.contains("256 KiB"),
        "{warning}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_need_approval_and_cannot_grant_consent() {
    let fx = fixture(true).await;
    let (_peer, _) = Peer::connect(&fx.socket).await;

    for action in [
        "browser.cookies.allow",
        "browser.in_page.allow",
        "browser.impersonate.allow",
        "browser.agents.allow",
    ] {
        let err = fx
            .call(agent(), action, json!({"domain": "example.com"}))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "{action}: {err:?}");
        assert!(
            err.message.contains("only you can grant"),
            "{}",
            err.message
        );
    }
    // Reads that don't touch the session are allowed.
    fx.call(agent(), "browser.status", json!({})).await.unwrap();
    // Raw captures are the user's; agents get the grouped summary.
    let err = fx
        .call(agent(), "browser.captures", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(
        err.message.contains("browser.capture.groups"),
        "{}",
        err.message
    );
    // Session actions are asked; the no-responder broker denies at once.
    let err = fx
        .call(agent(), "browser.capture.import", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(err.message.contains("approve"), "{}", err.message);
    // An in-page send is asked too.
    fx.call(
        cli(),
        "browser.in_page.allow",
        json!({"domain": "app.test"}),
    )
    .await
    .unwrap();
    let err = fx
        .call(agent(), "request.send", json!({"id": "me"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied, "{err:?}");

    // A per-domain policy lets agents through without approval.
    fx.call(cli(), "browser.agents.allow", json!({"domain": "app.test"}))
        .await
        .unwrap();
    let out = fx
        .call(
            agent(),
            "browser.capture.import",
            json!({"site": "app.test"}),
        )
        .await
        .unwrap_err();
    assert!(
        err_is_nothing_to_save(&out),
        "allowed, then nothing to save: {out:?}"
    );
    let out = fx
        .call(
            agent(),
            "browser.capture.groups",
            json!({"site": "app.test"}),
        )
        .await
        .unwrap();
    assert_eq!(out["total"], 0);
}

fn err_is_nothing_to_save(err: &ActionError) -> bool {
    err.code == ErrorCode::InvalidInput && err.message.contains("nothing captured")
}

fn popup_caller() -> Caller {
    Caller::Ui {
        client: format!("browser-extension:{DEV_EXTENSION_ID}"),
    }
}

fn app() -> Caller {
    Caller::Ui {
        client: "window-1".into(),
    }
}

/// An interactive broker (as in the daemon) expiring after `timeout`.
fn interactive_broker(timeout: Duration) -> ApprovalBroker {
    ApprovalBroker::interactive().with_timeout(timeout)
}

/// The pending approvals.
async fn approvals(fx: &Fixture) -> Vec<Value> {
    fx.call(cli(), "approval.list", json!({})).await.unwrap()["approvals"]
        .as_array()
        .unwrap()
        .clone()
}

/// Waits until a pushed config's consents satisfy `want`.
async fn recv_consents(peer: &mut Peer, want: impl Fn(&[Value]) -> bool) -> Value {
    loop {
        let config = peer.recv_type("config").await;
        let consents = config["consents"].as_array().cloned().unwrap_or_default();
        if want(&consents) {
            return config;
        }
    }
}

/// Waits until `browser.status`'s consents satisfy `want` (when the order
/// of config pushes and results isn't fixed).
async fn status_consents(fx: &Fixture, want: impl Fn(&[Value]) -> bool) {
    for _ in 0..100 {
        let status = fx.call(cli(), "browser.status", json!({})).await.unwrap();
        if want(status["consents"].as_array().map_or(&[][..], Vec::as_slice)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the consents never got there");
}

async fn domain_settings(fx: &Fixture, domain: &str) -> Option<Value> {
    let out = fx.call(cli(), "browser.domains", json!({})).await.unwrap();
    out["domains"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["domain"] == domain)
        .cloned()
}

#[tokio::test(flavor = "multi_thread")]
async fn popup_runs_allowlisted_actions_as_the_user() {
    let fx = fixture_with(true, interactive_broker(Duration::from_secs(600))).await;
    let (mut peer, _) = Peer::connect(&fx.socket).await;
    peer.send(
        json!({"type": "action", "id": "x1", "action": "browser.in_page.allow",
        "input": {"domain": "app.test"}}),
    )
    .await;
    // A consent change: pending until the user confirms it in Dispatcher.
    let result = peer.recv_type("result").await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["pending"], true, "{result}");
    let id = result["result"]["consent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    fx.call(
        app(),
        "approval.respond",
        json!({"approval_id": id, "decision": "allow_once"}),
    )
    .await
    .unwrap();
    let config = recv_consents(&mut peer, <[Value]>::is_empty).await;
    assert_eq!(config["domains"][0]["domain"], "app.test", "{config}");
    // Applied as the extension, a UI caller.
    let audited = fx
        .audit
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.action == "browser.in_page.allow" && r.caller == popup_caller());
    assert!(audited);

    // The popup lists captured endpoints and saves them, without asking.
    peer.send(
        json!({"type": "action", "id": "x3", "action": "browser.capture.groups",
        "input": {"site": "app.test"}}),
    )
    .await;
    let result = peer.recv_type("result").await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["workspaces"][0]["name"], "Test");

    for (action, code) in [
        ("request.send", "not_allowed"),
        ("browser.agents.allow", "not_allowed"),
    ] {
        peer.send(json!({"type": "action", "id": "x2", "action": action, "input": {}}))
            .await;
        let result = peer.recv_type("result").await;
        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], code, "{result}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn popup_consent_waits_for_confirmation_in_dispatcher() {
    let fx = fixture_with(true, interactive_broker(Duration::from_secs(600))).await;
    let (mut peer, _) = Peer::connect(&fx.socket).await;
    peer.send(
        json!({"type": "action", "id": "x1", "action": "browser.cookies.allow",
        "input": {"domain": "Bank.Example"}}),
    )
    .await;
    let config = recv_consents(&mut peer, |c| !c.is_empty()).await;
    assert_eq!(config["consents"][0]["state"], "pending", "{config}");
    assert_eq!(config["consents"][0]["kind"], "cookies");
    assert_eq!(config["consents"][0]["domain"], "bank.example");
    let result = peer.recv_type("result").await;
    assert_eq!(result["result"]["pending"], true, "{result}");
    let id = result["result"]["consent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Not applied: no setting, and cookies pushed for the domain are dropped.
    assert!(domain_settings(&fx, "bank.example").await.is_none());
    peer.send(json!({"type": "cookies", "domain": "bank.example",
        "cookies": [{"name": "sid", "value": "s3cret", "domain": "bank.example", "path": "/",
                     "secure": true, "http_only": true}]}))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        fx.secrets
            .get(&cookie_key("bank.example"))
            .unwrap()
            .is_none()
    );

    // The app sees a non-grantable consent ask from the extension that says
    // what it means.
    let pending = approvals(&fx).await;
    assert_eq!(pending.len(), 1);
    let ask: dispatcher_core::action::PendingApproval =
        serde_json::from_value(pending[0].clone()).unwrap();
    assert_eq!(ask.approval_id, id);
    assert!(ask.is_consent());
    assert!(!ask.grantable);
    assert_eq!(ask.caller, popup_caller());
    assert!(
        ask.summary.contains("turn on cookie sync for bank.example")
            && ask.summary.contains("keychain"),
        "{}",
        ask.summary
    );
    // `browser.status` lists it too.
    let status = fx.call(cli(), "browser.status", json!({})).await.unwrap();
    assert_eq!(status["consents"][0]["id"], id.as_str(), "{status}");

    // Asking again while pending doesn't ask twice.
    peer.send(
        json!({"type": "action", "id": "x2", "action": "browser.cookies.allow",
        "input": {"domain": "bank.example"}}),
    )
    .await;
    let again = peer.recv_type("result").await;
    assert_eq!(again["result"]["consent"]["id"], id.as_str(), "{again}");
    assert_eq!(approvals(&fx).await.len(), 1);

    // Agents can't answer it.
    let err = fx
        .call(
            agent(),
            "approval.respond",
            json!({"approval_id": id, "decision": "allow_once"}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(domain_settings(&fx, "bank.example").await.is_none());

    // The user confirms (the app's card, or `dispatch approvals allow`):
    // applied, and the extension syncs at once.
    fx.call(
        cli(),
        "approval.respond",
        json!({"approval_id": id, "decision": "allow_session"}),
    )
    .await
    .unwrap();
    let config = recv_consents(&mut peer, <[Value]>::is_empty).await;
    assert_eq!(config["domains"][0]["cookies"], true, "{config}");
    assert_eq!(
        domain_settings(&fx, "bank.example").await.unwrap()["cookies"],
        true
    );
    // `allow_session` on a consent counts once: no grant remembered.
    let grants = fx.call(cli(), "approval.grants", json!({})).await.unwrap();
    assert_eq!(grants["grants"], json!([]), "{grants}");

    // Already on: asking again applies at once.
    peer.send(
        json!({"type": "action", "id": "x3", "action": "browser.cookies.allow",
        "input": {"domain": "bank.example"}}),
    )
    .await;
    let result = peer.recv_type("result").await;
    assert_eq!(result["ok"], true, "{result}");
    assert!(result["result"].get("pending").is_none(), "{result}");

    // Turning it off applies at once, no confirmation.
    peer.send(
        json!({"type": "action", "id": "x4", "action": "browser.cookies.revoke",
        "input": {"domain": "bank.example"}}),
    )
    .await;
    let result = peer.recv_type("result").await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["settings"]["cookies"], false, "{result}");
    assert!(approvals(&fx).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn popup_consent_denied_withdrawn_or_expired_is_not_applied() {
    let fx = fixture_with(true, interactive_broker(Duration::from_millis(400))).await;
    let (mut peer, _) = Peer::connect(&fx.socket).await;

    // Denied in Dispatcher: not applied, and the popup is told.
    peer.send(
        json!({"type": "action", "id": "x1", "action": "browser.in_page.allow",
        "input": {"domain": "a.test"}}),
    )
    .await;
    let id = peer.recv_type("result").await["result"]["consent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    fx.call(
        app(),
        "approval.respond",
        json!({"approval_id": id, "decision": "deny"}),
    )
    .await
    .unwrap();
    let config = recv_consents(&mut peer, |c| c.iter().any(|c| c["state"] == "denied")).await;
    assert!(config["domains"].as_array().unwrap().is_empty(), "{config}");
    assert!(domain_settings(&fx, "a.test").await.is_none());

    // Withdrawn from the popup (the toggle turned off, or Chrome's access
    // refused): the pending ask goes away and nothing is applied.
    peer.send(
        json!({"type": "action", "id": "x2", "action": "browser.cookies.allow",
        "input": {"domain": "b.test"}}),
    )
    .await;
    peer.recv_type("result").await;
    assert_eq!(approvals(&fx).await.len(), 1);
    peer.send(
        json!({"type": "action", "id": "x3", "action": "browser.cookies.revoke",
        "input": {"domain": "b.test"}}),
    )
    .await;
    assert_eq!(peer.recv_type("result").await["ok"], true);
    status_consents(&fx, |c| !c.iter().any(|c| c["domain"] == "b.test")).await;
    assert!(approvals(&fx).await.is_empty());
    assert!(
        domain_settings(&fx, "b.test")
            .await
            .is_none_or(|d| d["cookies"] == false)
    );

    // Unanswered: it expires, and the popup is told.
    peer.send(
        json!({"type": "action", "id": "x4", "action": "browser.cookies.allow",
        "input": {"domain": "c.test"}}),
    )
    .await;
    peer.recv_type("result").await;
    let config = recv_consents(&mut peer, |c| {
        c.iter()
            .any(|c| c["domain"] == "c.test" && c["state"] == "expired")
    })
    .await;
    assert!(config["domains"].as_array().unwrap().is_empty(), "{config}");
    assert!(approvals(&fx).await.is_empty());
    assert!(domain_settings(&fx, "c.test").await.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn popup_capture_of_every_site_waits_capture_of_this_site_does_not() {
    let fx = fixture_with(true, interactive_broker(Duration::from_secs(600))).await;
    let (mut peer, _) = Peer::connect(&fx.socket).await;
    peer.send(
        json!({"type": "action", "id": "x1", "action": "browser.capture.start",
        "input": {}}),
    )
    .await;
    let result = peer.recv_type("result").await;
    assert_eq!(result["result"]["pending"], true, "{result}");
    assert_eq!(result["result"]["consent"]["kind"], "capture");
    let status = fx.call(cli(), "browser.status", json!({})).await.unwrap();
    assert_eq!(status["capture"]["active"], false);
    assert!(
        approvals(&fx).await[0]["summary"]
            .as_str()
            .unwrap()
            .contains("every site")
    );

    // Stopping capture withdraws it.
    peer.send(
        json!({"type": "action", "id": "x2", "action": "browser.capture.stop",
        "input": {}}),
    )
    .await;
    peer.recv_type("result").await;
    status_consents(&fx, <[Value]>::is_empty).await;
    assert!(approvals(&fx).await.is_empty());

    // "Capture this site": at once.
    peer.send(
        json!({"type": "action", "id": "x3", "action": "browser.capture.start",
        "input": {"domains": ["app.test"]}}),
    )
    .await;
    let result = peer.recv_type("result").await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["active"], true, "{result}");
    assert!(approvals(&fx).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn popup_save_with_cookie_sync_off_imports_now_and_sync_waits() {
    let fx = fixture_with(true, interactive_broker(Duration::from_secs(600))).await;
    let (mut peer, _) = Peer::connect(&fx.socket).await;
    peer.send(
        json!({"type": "action", "id": "x1", "action": "browser.capture.start",
        "input": {"domains": ["app.test"]}}),
    )
    .await;
    peer.recv_type("result").await;
    peer.send(json!({"type": "captured", "requests": [
        {"request_id": "1", "ts_ms": 1.0e12, "method": "GET", "url": "https://app.test/api/me",
         "resource_type": "xmlhttprequest", "request_headers": [], "status": 200,
         "response_headers": []}
    ]}))
    .await;
    captures(&fx, 1).await;

    // The popup's Save with "Send with my browser session": cookie sync
    // first (pending), then the import, which doesn't wait.
    peer.send(
        json!({"type": "action", "id": "x2", "action": "browser.cookies.allow",
        "input": {"domain": "app.test"}}),
    )
    .await;
    let pending = peer.recv_type("result").await;
    assert_eq!(pending["result"]["pending"], true, "{pending}");
    peer.send(
        json!({"type": "action", "id": "x3", "action": "browser.capture.import",
        "input": {"site": "app.test", "cookies": "browser"}}),
    )
    .await;
    let saved = peer.recv_type("result").await;
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(
        saved["result"]["saved"][0]["browser_cookies"], true,
        "{saved}"
    );
    let hints = saved["result"]["hints"].to_string();
    assert!(
        hints.contains("cookie sync for app.test waits for your confirmation"),
        "{hints}"
    );
    assert!(domain_settings(&fx, "app.test").await.is_none());
    assert_eq!(approvals(&fx).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn popup_actions_are_refused_through_an_agent_driven_relay() {
    let fx = fixture(true).await;
    let mut peer = Peer::raw(&fx.socket).await;
    peer.send(json!({"type": "native_hello", "protocol": 1,
        "origin": extension_origin(DEV_EXTENSION_ID),
        "native_host": {"version": "0.1.0", "pid": 1}, "agent_env": true}))
        .await;
    peer.send(json!({"type": "hello", "protocol": 1,
        "extension": {"id": DEV_EXTENSION_ID, "version": "0.1.0", "user_agent": "test"}}))
        .await;
    assert_eq!(peer.recv_type("welcome").await["type"], "welcome");
    let status = fx.call(cli(), "browser.status", json!({})).await.unwrap();
    assert_eq!(status["peers"][0]["agent_relay"], true, "{status}");
    for action in ["browser.in_page.allow", "browser.cookies.allow"] {
        peer.send(json!({"type": "action", "id": "x1", "action": action,
            "input": {"domain": "app.test"}}))
            .await;
        let result = peer.recv_type("result").await;
        assert_eq!(result["ok"], false, "{result}");
        assert_eq!(result["error"]["code"], "not_allowed");
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap()
                .contains("coding agent's shell"),
            "{result}"
        );
    }
    let out = fx.call(cli(), "browser.domains", json!({})).await.unwrap();
    assert!(!out.to_string().contains("app.test"), "{out}");
}

// --- the native-host relay ---------------------------------------------------

/// Chrome's side of the native host's stdio.
struct Chrome {
    to_host: DuplexStream,
    from_host: DuplexStream,
}

impl Chrome {
    async fn send(&mut self, message: Value) {
        let bytes = serde_json::to_vec(&message).unwrap();
        dispatcher_browser::framing::write_frame(&mut self.to_host, &bytes, 1 << 26)
            .await
            .unwrap();
    }

    async fn recv(&mut self) -> Value {
        let frame = tokio::time::timeout(
            WAIT,
            dispatcher_browser::framing::read_frame(&mut self.from_host, MAX_TO_EXTENSION_BYTES),
        )
        .await
        .expect("timed out waiting for the native host")
        .unwrap()
        .expect("the native host closed stdout");
        serde_json::from_slice(&frame).unwrap()
    }

    async fn recv_type(&mut self, kind: &str) -> Value {
        loop {
            let message = self.recv().await;
            if message["type"] == kind {
                return message;
            }
        }
    }
}

fn start_relay(
    socket: PathBuf,
    starts: Arc<Mutex<usize>>,
) -> (Chrome, tokio::task::JoinHandle<std::io::Result<()>>) {
    let (to_host, host_stdin) = tokio::io::duplex(1 << 20);
    let (host_stdout, from_host) = tokio::io::duplex(1 << 20);
    let options = NativeHostOptions {
        bridge_socket: socket,
        origin: extension_origin(DEV_EXTENSION_ID),
        retry: Duration::from_millis(50),
        start_daemon: Some(Box::new(move || {
            *starts.lock().unwrap() += 1;
            Box::pin(async { Ok(()) })
        })),
        agent_env: false,
    };
    let task = tokio::spawn(native_host::run(host_stdin, host_stdout, options));
    (Chrome { to_host, from_host }, task)
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_connects_an_extension_to_the_daemon() {
    let fx = fixture(false).await;
    fx.call(
        cli(),
        "browser.in_page.allow",
        json!({"domain": "app.test"}),
    )
    .await
    .unwrap();
    let (mut chrome, relay) = start_relay(fx.socket.clone(), Arc::default());
    assert_eq!(
        chrome.recv().await,
        json!({"type": "bridge", "state": "connected"})
    );
    chrome
        .send(json!({"type": "hello", "protocol": 1,
            "extension": {"id": DEV_EXTENSION_ID, "version": "0.1.0", "user_agent": "Chrome"}}))
        .await;
    let welcome = chrome.recv_type("welcome").await;
    assert_eq!(welcome["config"]["domains"][0]["domain"], "app.test");
    wait_connected(&fx, true).await;

    let call = fx.spawn_call(
        cli(),
        "request.send",
        json!({"id": "me", "vars": {"token": "t"}}),
    );
    let fetch = chrome.recv_type("fetch").await;
    chrome
        .send(json!({"type": "result", "id": fetch["id"], "ok": true,
            "result": {"status": 204, "url": "https://app.test/api/me"}}))
        .await;
    assert_eq!(call.await.unwrap().unwrap()["status"], 204);

    // Chrome closes the port: the relay ends and the peer leaves.
    drop(chrome);
    tokio::time::timeout(WAIT, relay)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    wait_connected(&fx, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_waits_for_the_daemon_and_can_start_it() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("missing.browser.sock");
    let starts = Arc::new(Mutex::new(0));
    let (mut chrome, relay) = start_relay(socket, Arc::clone(&starts));
    let waiting = chrome.recv().await;
    assert_eq!(waiting["state"], "waiting");
    assert!(waiting["detail"].as_str().unwrap().contains("not running"));
    chrome.send(json!({"type": "start_daemon"})).await;
    let started = chrome.recv().await;
    assert!(
        started["detail"].as_str().unwrap().contains("starting"),
        "{started}"
    );
    assert_eq!(*starts.lock().unwrap(), 1);
    // Messages for the daemon are dropped meanwhile, not queued forever.
    chrome
        .send(json!({"type": "captured", "requests": []}))
        .await;
    drop(chrome);
    tokio::time::timeout(WAIT, relay)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_refuses_messages_over_chromes_limit() {
    // A fake daemon that sends one oversized command.
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("fake.browser.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let daemon = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let hello = dispatcher_browser::framing::read_line(&mut reader, 1 << 20)
            .await
            .unwrap()
            .unwrap();
        let hello: Value = serde_json::from_slice(&hello).unwrap();
        assert_eq!(hello["type"], "native_hello");
        assert_eq!(hello["origin"], extension_origin(DEV_EXTENSION_ID));
        let big = json!({"type": "fetch", "id": "9", "url": "x".repeat(MAX_TO_EXTENSION_BYTES)});
        let mut line = serde_json::to_vec(&big).unwrap();
        line.push(b'\n');
        write.write_all(&line).await.unwrap();
        let answer = dispatcher_browser::framing::read_line(&mut reader, 1 << 20)
            .await
            .unwrap()
            .unwrap();
        serde_json::from_slice::<Value>(&answer).unwrap()
    });
    let (mut chrome, relay) = start_relay(socket, Arc::default());
    assert_eq!(chrome.recv().await["state"], "connected");
    let answer = tokio::time::timeout(WAIT, daemon).await.unwrap().unwrap();
    assert_eq!(answer["id"], "9");
    assert_eq!(answer["error"]["code"], "too_large");
    drop(chrome);
    tokio::time::timeout(WAIT, relay)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// The browser follows redirects itself, so a send with a redirect guard
/// (an agent's) asks the page not to follow any.
#[tokio::test(flavor = "multi_thread")]
async fn guarded_in_page_sends_dont_follow_redirects() {
    use dispatcher_core::action::CancellationToken;
    use dispatcher_core::model::{Method, SendMode};
    use dispatcher_core::transport::{PreparedBody, PreparedRequest, RedirectGuard, Transports};

    let fx = fixture(false).await;
    fx.call(
        cli(),
        "browser.in_page.allow",
        json!({"domain": "https://app.test/"}),
    )
    .await
    .unwrap();
    let (mut peer, _) = Peer::connect(&fx.socket).await;
    let transport = fx
        .registry
        .services()
        .get::<Transports>()
        .unwrap()
        .get(SendMode::InPage)
        .unwrap();
    let request = PreparedRequest {
        method: Method::get(),
        url: "https://app.test/api/me".into(),
        headers: Vec::new(),
        body: PreparedBody::None,
        timeout_ms: None,
        follow_redirects: true,
        trace: false,
        mode: SendMode::InPage,
        profile: None,
        secret_values: Vec::new(),
        redirect_guard: Some(RedirectGuard::new(|_, _| Err("no".into()))),
        network: Default::default(),
    };
    let call = tokio::spawn(transport.send_as(request, cli(), CancellationToken::new()));
    let fetch = peer.recv_type("fetch").await;
    assert_eq!(fetch["redirect"], "manual");
    peer.send(
        json!({"type": "result", "id": fetch["id"], "ok": true, "result": {
            "status": 0, "url": "https://app.test/api/me", "headers": [],
            "body_base64": "", "duration_ms": 1.0, "tab_id": 7
        }}),
    )
    .await;
    call.await.unwrap().unwrap();
}

/// A direct transport that records what it was asked to send and answers
/// with the request's headers as JSON (an echo server), so a test sees the
/// cookies that went out and whether the answer an agent gets masks them.
struct Echo(Arc<Mutex<Vec<dispatcher_core::transport::PreparedRequest>>>);

impl dispatcher_core::transport::Transport for Echo {
    fn mode(&self) -> dispatcher_core::SendMode {
        dispatcher_core::SendMode::Direct
    }

    fn send(
        &self,
        request: dispatcher_core::transport::PreparedRequest,
        _cancel: dispatcher_core::action::CancellationToken,
    ) -> futures::future::BoxFuture<
        'static,
        Result<
            dispatcher_core::transport::TransportResponse,
            dispatcher_core::transport::TransportError,
        >,
    > {
        let headers: serde_json::Map<String, Value> = request
            .headers
            .iter()
            .map(|h| (h.name.to_ascii_lowercase(), json!(h.value)))
            .collect();
        let response = dispatcher_core::transport::TransportResponse {
            status: 200,
            http_version: "HTTP/1.1".into(),
            url: request.url.clone(),
            headers: vec![dispatcher_core::transport::Header {
                name: "Content-Type".into(),
                value: "application/json".into(),
            }],
            body: serde_json::to_vec(&json!({ "headers": headers }))
                .unwrap()
                .into(),
            timing: Default::default(),
            redirects: Vec::new(),
            remote_addr: None,
            secret_values: Vec::new(),
        };
        self.0.lock().unwrap().push(request);
        Box::pin(async move { Ok(response) })
    }
}

/// Every file under `dir`, as text.
fn all_files(dir: &Path) -> String {
    let mut out = String::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.push_str(&all_files(&path));
        } else {
            out.push_str(&format!("== {}\n", path.display()));
            out.push_str(&std::fs::read_to_string(&path).unwrap_or_default());
        }
    }
    out
}

/// The flow end to end: the browser captures a site, the user saves the
/// deduplicated endpoints in one step, and an agent replays one with the
/// user's browser session, which only the daemon ever sees.
#[tokio::test(flavor = "multi_thread")]
async fn captured_site_becomes_requests_an_agent_replays_with_the_browser_session() {
    let fx = fixture(true).await;
    let sent = Arc::new(Mutex::new(Vec::new()));
    fx.registry
        .services()
        .get::<dispatcher_core::transport::Transports>()
        .unwrap()
        .install(Arc::new(Echo(Arc::clone(&sent))));
    let (mut peer, _) = Peer::connect(&fx.socket).await;
    let popup = Caller::Ui {
        client: format!("browser-extension:{DEV_EXTENSION_ID}"),
    };

    // 1. "Capture this site" in the popup, then use the site.
    fx.call(
        popup.clone(),
        "browser.capture.start",
        json!({"domains": ["app.test"]}),
    )
    .await
    .unwrap();
    peer.recv_type("config").await;
    let get = |id: u32, url: &str, headers: Value| {
        json!({"request_id": id.to_string(), "ts_ms": 1.0e12 + f64::from(id), "method": "GET",
               "url": url, "resource_type": "xmlhttprequest", "request_headers": headers,
               "status": 200, "response_headers": []})
    };
    let session = json!([{"name": "Cookie", "value": "sid=s3cret"},
                         {"name": "Accept", "value": "application/json"}]);
    peer.send(json!({"type": "captured", "requests": [
        get(1, "https://app.test/api/session/me", session.clone()),
        get(2, "https://app.test/api/users/1", json!([{"name": "Authorization", "value": "Bearer s3cret"}])),
        get(3, "https://app.test/api/users/2", json!([{"name": "Authorization", "value": "Bearer s3cret"}])),
        {"request_id": "4", "method": "OPTIONS", "url": "https://app.test/api/users/2",
         "resource_type": "xmlhttprequest", "request_headers": [], "status": 204},
        {"request_id": "5", "method": "POST", "url": "https://app.test/api/collect?sid=s3cret",
         "resource_type": "xmlhttprequest", "request_headers": [], "status": 204},
        get(6, "https://app.test/assets/app.js", json!([])),
        {"request_id": "7", "method": "POST", "url": "https://app.test/api/users",
         "resource_type": "xmlhttprequest",
         "request_headers": [{"name": "Content-Type", "value": "application/json"},
                             {"name": "Cookie", "value": "sid=s3cret"}],
         "request_body": "{\"name\":\"Ada\",\"password\":\"s3cret\"}", "body_encoding": "utf8",
         "status": 201}
    ]}))
    .await;
    captures(&fx, 7).await;

    // 2. Agents see a deduplicated summary, never raw captures.
    let err = fx
        .call(agent(), "browser.captures", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    // The endpoint list is asked per site (the no-responder broker denies).
    let err = fx
        .call(
            agent(),
            "browser.capture.groups",
            json!({"site": "app.test"}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(err.message.contains("approve"), "{}", err.message);
    let groups = fx
        .call(
            popup.clone(),
            "browser.capture.groups",
            json!({"site": "app.test"}),
        )
        .await
        .unwrap();
    assert!(!groups.to_string().contains("s3cret"), "{groups}");
    let keys: Vec<&str> = groups["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        keys,
        [
            "GET https://app.test/api/session/me",
            "GET https://app.test/api/users/{id}",
            "POST https://app.test/api/users"
        ]
    );
    assert_eq!(groups["groups"][1]["count"], 2);
    assert_eq!(
        groups["noise"],
        json!({"beacon": 1, "preflight": 1, "static": 1})
    );
    assert_eq!(groups["workspaces"].as_array().unwrap().len(), 1);

    // 3. "Save to workspace" (the popup runs it as the user).
    let dry = fx
        .call(
            popup.clone(),
            "browser.capture.import",
            json!({"site": "app.test", "dry_run": true}),
        )
        .await
        .unwrap();
    assert_eq!(dry["saved"].as_array().unwrap().len(), 3);
    assert!(
        !fx.workspace.join("environments").exists(),
        "a dry run writes nothing"
    );
    let saved = fx
        .call(
            popup.clone(),
            "browser.capture.import",
            json!({"site": "app.test"}),
        )
        .await
        .unwrap();
    assert!(!saved.to_string().contains("s3cret"), "{saved}");
    assert_eq!(saved["environment"]["name"], "app-test");
    assert_eq!(saved["environment"]["created"], true);
    let by_key = |key: &str| {
        saved["saved"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["key"] == key)
            .unwrap()
            .clone()
    };
    let me = by_key("GET https://app.test/api/session/me");
    assert_eq!(me["id"], "app.test/get-api-session-me");
    assert_eq!(me["url"], "{{base_url}}/api/session/me");
    assert_eq!(me["browser_cookies"], true);
    let users = by_key("GET https://app.test/api/users/{id}");
    assert_eq!(users["url"], "{{base_url}}/api/users/2");
    assert_eq!(users["count"], 2);
    let secrets: Vec<&str> = saved["secrets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["variable"].as_str().unwrap())
        .collect();
    assert_eq!(secrets, ["token", "password"]);
    let hints = saved["hints"].to_string();
    assert!(hints.contains("cookie sync is off for app.test"), "{hints}");
    assert!(hints.contains("--env app-test"), "{hints}");

    let files = all_files(&fx.workspace);
    assert!(!files.contains("s3cret") && !files.contains('•'), "{files}");
    assert!(files.contains("cookies = \"browser\""), "{files}");
    assert!(files.contains("Bearer {{token}}"), "{files}");
    let env = std::fs::read_to_string(fx.workspace.join("environments/app-test.toml")).unwrap();
    assert!(env.contains("base_url = \"https://app.test\""), "{env}");
    assert!(env.contains("[secrets.token]"), "{env}");

    // Saving again skips what is already saved.
    let again = fx
        .call(
            popup.clone(),
            "browser.capture.import",
            json!({"site": "app.test", "match": "GET *"}),
        )
        .await
        .unwrap();
    assert!(again["saved"].as_array().unwrap().is_empty(), "{again}");
    assert_eq!(again["skipped"].as_array().unwrap().len(), 2);
    assert_eq!(
        again["skipped"][0]["existing"],
        "app.test/get-api-session-me"
    );

    // 4. The user turns on cookie sync; the extension pushes the jar.
    fx.call(
        popup.clone(),
        "browser.cookies.allow",
        json!({"domain": "app.test"}),
    )
    .await
    .unwrap();
    peer.send(json!({"type": "cookies", "domain": "app.test", "cookies": [
        // A real session id: long and random-looking, so masked everywhere.
        {"name": "sid", "value": "s3cret-session-42", "domain": "app.test", "path": "/", "secure": true}
    ]}))
    .await;
    for _ in 0..100 {
        let list = fx
            .call(cli(), "browser.cookies.list", json!({}))
            .await
            .unwrap();
        if !list["domains"][0]["synced"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 5. An agent replays it: asked first, and the prompt says the browser
    // session for the site is used.
    let send = json!({"id": "app.test/get-api-session-me", "env": "app-test"});
    let err = fx
        .call(agent(), "request.send", send.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied, "{err:?}");
    let prompt = err.details.as_ref().unwrap()["prompt"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        prompt.contains("GET https://app.test/api/session/me")
            && prompt.contains("using your browser session for app.test")
            && prompt.contains("environment app-test"),
        "{prompt}"
    );
    assert!(sent.lock().unwrap().is_empty());

    // With agents allowed on the site, the send goes through; the cookie is
    // added inside the daemon and masked in everything the agent gets.
    fx.call(cli(), "browser.agents.allow", json!({"domain": "app.test"}))
        .await
        .unwrap();
    let out = fx.call(agent(), "request.send", send).await.unwrap();
    assert_eq!(out["status"], 200, "{out}");
    let went = sent.lock().unwrap().clone();
    assert_eq!(went.len(), 1);
    assert_eq!(went[0].url, "https://app.test/api/session/me");
    let cookie = went[0]
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("cookie"))
        .map(|h| h.value.clone());
    assert_eq!(cookie.as_deref(), Some("sid=s3cret-session-42"));
    assert!(!out.to_string().contains("s3cret"), "{out}");
    let response = fx
        .call(
            agent(),
            "response.get",
            json!({"response_id": out["response_id"]}),
        )
        .await
        .unwrap();
    assert!(!response.to_string().contains("s3cret"), "{response}");
    assert!(response.to_string().contains("sid="), "{response}");

    // A host shaped by a run's captured variable is not vouched for, even
    // when it is the allowed site itself: asked (nobody answers here).
    fx.registry
        .services()
        .get::<dispatcher_core::state::CaptureStore>()
        .unwrap()
        .set(
            "r1",
            "base_url",
            dispatcher_core::state::RunVar {
                value: dispatcher_core::secrets::Secret::new("https://app.test"),
                secret: false,
            },
        );
    let err = fx
        .call(
            agent(),
            "request.send",
            json!({"id": "app.test/get-api-session-me", "env": "app-test", "run": "r1"}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied, "{err:?}");
    let prompt = err.details.as_ref().unwrap()["prompt"].to_string();
    assert!(
        prompt.contains("using your browser session for app.test"),
        "{prompt}"
    );
    assert_eq!(sent.lock().unwrap().len(), 1, "nothing more went out");

    // An agent saving a capture (allowed on the site) doesn't get what the
    // page sent back: no `request` in the output.
    let me_capture = groups["groups"][0]["capture_id"].clone();
    let saved = fx
        .call(
            agent(),
            "browser.capture.save",
            json!({"capture_id": me_capture, "folder": "agent"}),
        )
        .await
        .unwrap();
    assert!(saved.get("request").is_none(), "{saved}");
    assert_eq!(saved["environment"]["name"], "app-test");

    // An agent can't pick a new environment name an allow rule might
    // vouch for (`dev`): the site's own key is used, and writing it goes
    // through environment.update, which asks (nobody answers here).
    fx.call(
        popup.clone(),
        "browser.capture.start",
        json!({"domains": ["other.test"]}),
    )
    .await
    .unwrap();
    peer.send(json!({"type": "captured", "requests": [
        get(8, "https://other.test/api/x", json!([]))
    ]}))
    .await;
    captures(&fx, 8).await;
    fx.call(
        cli(),
        "browser.agents.allow",
        json!({"domain": "other.test"}),
    )
    .await
    .unwrap();
    let err = fx
        .call(
            agent(),
            "browser.capture.import",
            json!({"site": "other.test", "environment": "dev", "folder": "agent2"}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied, "{err:?}");
    let prompt = err.details.as_ref().unwrap()["prompt"].to_string();
    assert!(
        prompt.contains("other-test") && !prompt.contains("\\\"dev\\\""),
        "{prompt}"
    );
    assert!(!fx.workspace.join("environments/dev.toml").exists());
    assert!(
        !fx.workspace.join("requests/agent2").exists(),
        "nothing saved"
    );

    let audit = serde_json::to_string(&*fx.audit.0.lock().unwrap()).unwrap();
    assert!(!audit.contains("s3cret"), "{audit}");
    assert!(audit.contains("browser.cookies.use"), "{audit}");
}
