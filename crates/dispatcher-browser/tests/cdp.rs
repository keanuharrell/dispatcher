//! Agent browsing end to end without a browser: a registry with the browser
//! module, and a fake Chrome speaking CDP over an in-memory pipe
//! (ARCHITECTURE.md §8d). Covers the session lifecycle, the actions, the
//! per-host approval rules, the credential refusal, capture over CDP,
//! in-page fetches and page-auth borrowing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use dispatcher_browser::cdp::{BrowserProcess, LaunchSpec, Launcher};
use dispatcher_browser::{BrowserBridge, BrowserOptions, BrowserPolicy};
use dispatcher_core::action::{
    ActionError, ApprovalBroker, AuditRecord, AuditSink, Caller, ErrorCode, InteractivePolicy,
    Invocation, Registry,
};
use dispatcher_core::events::Event;
use dispatcher_core::secrets::{MemorySecretStore, SecretStore};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};

const WAIT: Duration = Duration::from_secs(5);

// --- the fake browser -------------------------------------------------------

#[derive(Default)]
struct FakeState {
    /// target id → (url, title)
    targets: HashMap<String, (String, String)>,
    next_target: u32,
    /// Every command: (method, params).
    log: Vec<(String, Value)>,
}

#[derive(Clone, Default)]
struct Fake {
    state: Arc<Mutex<FakeState>>,
    /// Events to inject, per launch.
    inject: Arc<Mutex<Option<mpsc::UnboundedSender<Value>>>>,
    /// Closes the browser (as if the user quit it).
    quit: Arc<Mutex<Option<mpsc::UnboundedSender<()>>>>,
}

impl Fake {
    fn log(&self, method: &str) -> Vec<Value> {
        self.state
            .lock()
            .unwrap()
            .log
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, p)| p.clone())
            .collect()
    }

    fn event(&self, session: &str, method: &str, params: Value) {
        let tx = self.inject.lock().unwrap().clone().unwrap();
        tx.send(json!({ "sessionId": session, "method": method, "params": params }))
            .unwrap();
    }
}

fn ax_tree() -> Value {
    let node = |id: &str, role: &str, name: &str, children: &[&str], backend: i64| {
        json!({
            "nodeId": id, "ignored": false,
            "role": {"type": "role", "value": role},
            "name": {"type": "computedString", "value": name},
            "childIds": children, "backendDOMNodeId": backend,
        })
    };
    json!({ "nodes": [
        node("1", "RootWebArea", "Docs", &["2", "3", "4", "5"], 1),
        node("2", "heading", "Welcome", &[], 10),
        node("3", "link", "Elsewhere", &[], 20),
        node("4", "textbox", "Email", &[], 30),
        node("5", "textbox", "Password", &[], 31),
    ]})
}

/// Answers one command; may push events onto `out`.
fn answer(fake: &Fake, msg: &Value, out: &mut Vec<Value>) -> Result<Value, String> {
    let method = msg["method"].as_str().unwrap_or_default();
    let p = &msg["params"];
    let session = msg["sessionId"].as_str().unwrap_or_default().to_owned();
    let target_of = |s: &str| s.trim_start_matches("S-").to_owned();
    let mut st = fake.state.lock().unwrap();
    st.log.push((method.to_owned(), p.clone()));
    let ev = |session: &str, method: &str, params: Value| json!({"sessionId": session, "method": method, "params": params});
    Ok(match method {
        "Browser.getVersion" => json!({"product": "FakeChrome/1.0"}),
        "Target.getTargets" => {
            let infos: Vec<Value> = st
                .targets
                .iter()
                .map(|(id, (url, title))| json!({"targetId": id, "type": "page", "url": url, "title": title}))
                .collect();
            json!({ "targetInfos": infos })
        }
        "Target.createTarget" => {
            st.next_target += 1;
            let id = format!("T{}", st.next_target);
            st.targets.insert(
                id.clone(),
                (p["url"].as_str().unwrap_or("").into(), String::new()),
            );
            json!({ "targetId": id })
        }
        "Target.attachToTarget" => {
            json!({ "sessionId": format!("S-{}", p["targetId"].as_str().unwrap()) })
        }
        "Target.getTargetInfo" => {
            let id = p["targetId"].as_str().unwrap();
            let (url, title) = st.targets.get(id).cloned().unwrap_or_default();
            json!({ "targetInfo": {"targetId": id, "type": "page", "url": url, "title": title} })
        }
        "Target.closeTarget" => json!({}),
        "Page.navigate" => {
            let url = p["url"].as_str().unwrap().to_owned();
            if url.contains("fail.test") {
                return Ok(json!({"frameId": "F", "errorText": "net::ERR_NAME_NOT_RESOLVED"}));
            }
            let host = url::Url::parse(&url)
                .unwrap()
                .host_str()
                .unwrap_or("")
                .to_owned();
            let target = target_of(&session);
            st.targets
                .insert(target.clone(), (url, format!("Title of {host}")));
            out.push(ev(
                &session,
                "Network.responseReceived",
                json!({
                "requestId": "doc", "loaderId": "L1", "type": "Document",
                "response": {"status": 200, "headers": {}, "mimeType": "text/html"}}),
            ));
            out.push(ev(&session, "Page.domContentEventFired", json!({})));
            out.push(ev(&session, "Page.loadEventFired", json!({})));
            json!({"frameId": target, "loaderId": "L1"})
        }
        "Accessibility.getFullAXTree" => ax_tree(),
        "DOM.resolveNode" => match p["backendNodeId"].as_i64() {
            Some(n @ (20 | 30 | 31)) => json!({"object": {"objectId": format!("obj-{n}")}}),
            _ => return Err("No node with given id found".into()),
        },
        "DOM.getContentQuads" => json!({"quads": [[10, 10, 50, 10, 50, 30, 10, 30]]}),
        "Input.dispatchMouseEvent" => {
            if p["type"] == "mouseReleased" {
                // The link navigates elsewhere.
                let target = target_of(&session);
                st.targets.insert(
                    target.clone(),
                    ("https://elsewhere.test/more".into(), "Elsewhere".into()),
                );
                out.push(ev(
                    &session,
                    "Page.frameStartedLoading",
                    json!({"frameId": target}),
                ));
                out.push(ev(&session, "Page.loadEventFired", json!({})));
            }
            json!({})
        }
        "Runtime.callFunctionOn" => {
            let decl = p["functionDeclaration"].as_str().unwrap_or_default();
            if decl.contains("autocomplete") {
                let value = match p["objectId"].as_str().unwrap() {
                    "obj-31" => {
                        json!({"tag": "INPUT", "type": "password", "autocomplete": "current-password", "editable": true})
                    }
                    "obj-30" => {
                        json!({"tag": "INPUT", "type": "email", "autocomplete": "email", "editable": true})
                    }
                    _ => json!({"tag": "A", "type": "", "autocomplete": "", "editable": false}),
                };
                json!({"result": {"type": "object", "value": value}})
            } else {
                json!({"result": {"type": "undefined"}})
            }
        }
        "Page.captureScreenshot" => json!({"data": BASE64.encode(b"\x89PNG fake")}),
        "Page.getLayoutMetrics" => json!({"cssContentSize": {"width": 800, "height": 2000}}),
        "Page.createIsolatedWorld" => json!({"executionContextId": 7}),
        "Runtime.evaluate" => {
            let expr = p["expression"].as_str().unwrap_or_default();
            if expr.contains("args.max_body_bytes") {
                // Echo a borrowed page Authorization back, like an echo API.
                let body = if expr.contains("SAPISIDHASH 123_abc") {
                    BASE64.encode(br#"{"ok":true,"auth":"SAPISIDHASH 123_abc"}"#)
                } else {
                    BASE64.encode(br#"{"ok":true}"#)
                };
                json!({"result": {"type": "object", "value": {"ok": true, "result": {
                    "status": 200, "url": "https://api.test/v1/next", "headers": [{"name": "content-type", "value": "application/json"}],
                    "body_base64": body, "duration_ms": 3.0}}}})
            } else if expr.contains("innerText.includes") {
                json!({"result": {"type": "boolean", "value": true}})
            } else {
                json!({"result": {"type": "number", "value": 42}})
            }
        }
        "Network.getResponseBody" => {
            json!({"body": "{\"token\":\"s3cret\",\"items\":[1]}", "base64Encoded": false})
        }
        _ => json!({}),
    })
}

impl Launcher for Fake {
    fn launch(&self, spec: &LaunchSpec) -> io::Result<BrowserProcess> {
        assert!(
            spec.profile_dir.ends_with("profiles/default")
                || spec.profile_dir.to_string_lossy().contains("profiles/")
        );
        {
            let mut st = self.state.lock().unwrap();
            st.targets.clear();
            st.targets
                .insert("T0".into(), ("about:blank".into(), String::new()));
        }
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let (inject_tx, mut inject_rx) = mpsc::unbounded_channel::<Value>();
        let (quit_tx, mut quit_rx) = mpsc::unbounded_channel::<()>();
        *self.inject.lock().unwrap() = Some(inject_tx);
        *self.quit.lock().unwrap() = Some(quit_tx);
        let fake = self.clone();
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(theirs);
            let mut reader = BufReader::new(read);
            let mut buf = Vec::new();
            let send = |v: &Value| {
                let mut b = serde_json::to_vec(v).unwrap();
                b.push(0);
                b
            };
            loop {
                buf.clear();
                tokio::select! {
                    n = reader.read_until(0, &mut buf) => {
                        if n.unwrap_or(0) == 0 { return; }
                        buf.pop();
                        let msg: Value = serde_json::from_slice(&buf).unwrap();
                        let mut events = Vec::new();
                        let reply = match answer(&fake, &msg, &mut events) {
                            Ok(result) => json!({"id": msg["id"], "result": result}),
                            Err(e) => json!({"id": msg["id"], "error": {"code": -32000, "message": e}}),
                        };
                        let mut bytes = send(&reply);
                        for e in &events { bytes.extend(send(e)); }
                        if write.write_all(&bytes).await.is_err() { return; }
                        if msg["method"] == "Browser.close" { return; }
                    }
                    Some(e) = inject_rx.recv() => {
                        if write.write_all(&send(&e)).await.is_err() { return; }
                    }
                    _ = quit_rx.recv() => return,
                }
            }
        });
        let (read, write) = tokio::io::split(ours);
        Ok(BrowserProcess {
            reader: Box::pin(read),
            writer: Box::pin(write),
            child: None,
        })
    }
}

// --- the fixture ------------------------------------------------------------

#[derive(Default)]
struct Audit(Mutex<Vec<AuditRecord>>);

impl AuditSink for Audit {
    fn record(&self, record: &AuditRecord) {
        self.0.lock().unwrap().push(record.clone());
    }
}

struct SharedAudit(Arc<Audit>);
impl AuditSink for SharedAudit {
    fn record(&self, record: &AuditRecord) {
        self.0.record(record);
    }
}

struct Fixture {
    registry: Arc<Registry>,
    bridge: Arc<BrowserBridge>,
    fake: Fake,
    audit: Arc<Audit>,
    dir: tempfile::TempDir,
}

fn cli() -> Caller {
    Caller::Cli {
        client: "test".into(),
    }
}

fn mcp() -> Caller {
    Caller::Mcp {
        client: "claude-code".into(),
    }
}

async fn fixture(config: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("browser.toml"), config).unwrap();
    let audit = Arc::new(Audit::default());
    let mut builder = Registry::builder()
        .approvals(ApprovalBroker::interactive())
        .audit(SharedAudit(Arc::clone(&audit)));
    builder.insert_service::<Arc<dyn SecretStore>>(Arc::new(MemorySecretStore::new()));
    dispatcher_core::actions::register(&mut builder).unwrap();
    let bridge = dispatcher_browser::register(
        &mut builder,
        BrowserOptions {
            config_path: Some(dir.path().join("browser.toml")),
            audit: Some(audit.clone()),
            native_host: Default::default(),
            agent_browsing: Some(true),
        },
    )
    .unwrap();
    let mut policy = BrowserPolicy::new(Arc::new(InteractivePolicy::new()), Arc::clone(&bridge));
    if let Some(ws) = builder.get_service::<dispatcher_core::state::Workspaces>() {
        policy = policy.with_workspaces(ws);
    }
    if let Some(captures) = builder.get_service::<dispatcher_core::state::CaptureStore>() {
        policy = policy.with_captures(captures);
    }
    let registry = builder.policy(policy).build();
    dispatcher_browser::bind(&registry, tokio::runtime::Handle::current());
    let fake = Fake::default();
    bridge.cdp().set_launcher(Arc::new(fake.clone()));
    bridge.cdp().set_data_dir(Some(dir.path().join("data")));
    Fixture {
        registry,
        bridge,
        fake,
        audit,
        dir,
    }
}

impl Fixture {
    async fn call(&self, caller: Caller, action: &str, input: Value) -> Result<Value, ActionError> {
        self.registry
            .invoke(Invocation::new(action, input, caller))
            .await
    }

    fn spawn_call(
        &self,
        caller: Caller,
        action: &str,
        input: Value,
    ) -> tokio::task::JoinHandle<Result<Value, ActionError>> {
        let registry = Arc::clone(&self.registry);
        let action = action.to_owned();
        tokio::spawn(async move {
            registry
                .invoke(Invocation::new(action, input, caller))
                .await
        })
    }

    /// The next `ApprovalRequested`.
    async fn approval(&self, rx: &mut broadcast::Receiver<Event>) -> Event {
        tokio::time::timeout(WAIT, async {
            loop {
                if let e @ Event::ApprovalRequested { .. } = rx.recv().await.unwrap() {
                    return e;
                }
            }
        })
        .await
        .expect("an approval request")
    }

    async fn respond(&self, event: &Event, decision: &str) -> Value {
        let Event::ApprovalRequested { approval_id, .. } = event else {
            panic!("{event:?}")
        };
        self.call(
            cli(),
            "approval.respond",
            json!({"approval_id": approval_id, "decision": decision}),
        )
        .await
        .unwrap()
    }
}

// --- tests --------------------------------------------------------------------

#[tokio::test]
async fn sessions_start_list_and_stop() {
    let fx = fixture("").await;
    let mut events = fx.registry.events().subscribe();
    let started = fx
        .call(cli(), "browser.session.start", json!({"headless": true}))
        .await
        .unwrap();
    assert_eq!(started["session"], "s1");
    assert_eq!(started["browser_version"], "FakeChrome/1.0");
    assert!(
        started["hint"]
            .as_str()
            .unwrap()
            .contains("browser.navigate")
    );
    assert!(fx.bridge.busy(), "a running session keeps the daemon awake");

    // One session per profile.
    let err = fx
        .call(cli(), "browser.session.start", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert!(err.message.contains("already open"), "{}", err.message);

    let list = fx
        .call(cli(), "browser.session.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    let status = fx.call(cli(), "browser.status", json!({})).await.unwrap();
    assert_eq!(status["sessions"], 1);
    let changed = tokio::time::timeout(WAIT, async {
        loop {
            if let Event::BrowserChanged { sessions, .. } = events.recv().await.unwrap() {
                return sessions;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(changed, 1);

    let stopped = fx
        .call(cli(), "browser.session.stop", json!({}))
        .await
        .unwrap();
    assert_eq!(stopped, json!({"session": "s1", "stopped": true}));
    assert_eq!(fx.fake.log("Browser.close").len(), 1);
    assert!(!fx.bridge.busy());
    let err = fx
        .call(cli(), "browser.snapshot", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    assert!(err.message.contains("browser.session.start"));
}

#[tokio::test]
async fn a_browser_that_exits_ends_its_session() {
    let fx = fixture("").await;
    fx.call(cli(), "browser.session.start", json!({}))
        .await
        .unwrap();
    let quit = fx.fake.quit.lock().unwrap().clone().unwrap();
    quit.send(()).unwrap();
    tokio::time::timeout(WAIT, async {
        while fx.bridge.cdp().count() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn navigate_snapshot_click_and_type() {
    let fx = fixture("").await;
    fx.call(cli(), "browser.session.start", json!({}))
        .await
        .unwrap();
    let nav = fx
        .call(
            cli(),
            "browser.navigate",
            json!({"url": "https://docs.test/start"}),
        )
        .await
        .unwrap();
    assert_eq!(nav["url"], "https://docs.test/start");
    assert_eq!(nav["title"], "Title of docs.test");
    assert_eq!(nav["status"], 200);
    assert_eq!(nav["loaded"], true);

    let snap = fx.call(cli(), "browser.snapshot", json!({})).await.unwrap();
    let text = snap["snapshot"].as_str().unwrap();
    assert!(text.contains("- link \"Elsewhere\" [ref=e20]"), "{text}");
    assert_eq!(snap["refs"], 3);

    let typed = fx
        .call(
            cli(),
            "browser.type",
            json!({"ref": "e30", "text": "ada@example.com", "submit": true}),
        )
        .await
        .unwrap();
    assert_eq!(typed["url"], "https://docs.test/start");
    assert_eq!(
        fx.fake.log("Input.insertText")[0]["text"],
        "ada@example.com"
    );
    assert_eq!(fx.fake.log("Input.dispatchKeyEvent").len(), 2);

    let clicked = fx
        .call(cli(), "browser.click", json!({"ref": "e20"}))
        .await
        .unwrap();
    assert_eq!(clicked["navigated"], true);
    assert_eq!(clicked["url"], "https://elsewhere.test/more");
    let pressed = fx.fake.log("Input.dispatchMouseEvent");
    assert_eq!(pressed[1]["x"], 30.0);
    assert_eq!(pressed[1]["y"], 20.0);

    let stale = fx
        .call(cli(), "browser.click", json!({"ref": "e99"}))
        .await
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::NotFound);
    assert!(stale.message.contains("new"), "{}", stale.message);
    let bad = fx
        .call(cli(), "browser.click", json!({"ref": "zz"}))
        .await
        .unwrap_err();
    assert_eq!(bad.code, ErrorCode::InvalidInput);

    let err = fx
        .call(
            cli(),
            "browser.navigate",
            json!({"url": "https://fail.test/"}),
        )
        .await
        .unwrap_err();
    assert!(err.message.contains("ERR_NAME_NOT_RESOLVED"));
    for url in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "chrome://settings",
    ] {
        let err = fx
            .call(cli(), "browser.navigate", json!({"url": url}))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "{url}");
    }
}

#[tokio::test]
async fn credentials_are_never_typed() {
    let fx = fixture("[domains.\"docs.test\"]\nagents = \"allow\"\n").await;
    fx.call(cli(), "browser.session.start", json!({}))
        .await
        .unwrap();
    fx.call(
        cli(),
        "browser.navigate",
        json!({"url": "https://docs.test/login"}),
    )
    .await
    .unwrap();
    for caller in [cli(), mcp()] {
        let err = fx
            .call(
                caller,
                "browser.type",
                json!({"ref": "e31", "text": "hunter2"}),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
        assert!(err.message.contains("password"), "{}", err.message);
    }
    assert!(
        fx.fake.log("Input.insertText").is_empty(),
        "nothing was typed"
    );
    let snap = fx.call(mcp(), "browser.snapshot", json!({})).await.unwrap();
    assert!(!snap["snapshot"].as_str().unwrap().contains("hunter2"));
}

#[tokio::test]
async fn agents_are_approved_per_host() {
    let fx = fixture("").await;
    let mut events = fx.registry.events().subscribe();
    fx.call(cli(), "browser.session.start", json!({}))
        .await
        .unwrap();

    // A new host: asked, with a grant scoped to it.
    let nav = fx.spawn_call(
        mcp(),
        "browser.navigate",
        json!({"url": "https://docs.test/a"}),
    );
    let asked = fx.approval(&mut events).await;
    let Event::ApprovalRequested {
        summary,
        grant_scope,
        grantable,
        ..
    } = &asked
    else {
        unreachable!()
    };
    assert!(
        summary.contains("https://docs.test/a") && summary.contains("session s1"),
        "{summary}"
    );
    assert_eq!(grant_scope.as_deref(), Some("docs.test"));
    assert!(*grantable);
    fx.respond(&asked, "allow_once").await;
    nav.await.unwrap().unwrap();

    // Approved for the session: more pages of that host, and page actions.
    fx.call(
        mcp(),
        "browser.navigate",
        json!({"url": "https://docs.test/b"}),
    )
    .await
    .unwrap();
    fx.call(mcp(), "browser.snapshot", json!({})).await.unwrap();
    fx.call(mcp(), "browser.type", json!({"ref": "e30", "text": "x"}))
        .await
        .unwrap();
    let list = fx
        .call(cli(), "browser.session.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["sessions"][0]["approved_hosts"], json!(["docs.test"]));

    // A link to another host: the agent can't read or act there.
    let clicked = fx
        .call(mcp(), "browser.click", json!({"ref": "e20"}))
        .await
        .unwrap();
    assert_eq!(clicked["url"], "https://elsewhere.test/more");
    for action in ["browser.snapshot", "browser.screenshot"] {
        let err = fx.call(mcp(), action, json!({})).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "{action}");
        assert!(err.message.contains("browser.navigate"), "{}", err.message);
    }

    // Another host is asked again; denied stays denied.
    let nav = fx.spawn_call(
        mcp(),
        "browser.navigate",
        json!({"url": "https://bank.test/"}),
    );
    let asked = fx.approval(&mut events).await;
    fx.respond(&asked, "deny").await;
    assert_eq!(nav.await.unwrap().unwrap_err().code, ErrorCode::Denied);

    // The user is never restricted.
    fx.call(cli(), "browser.snapshot", json!({})).await.unwrap();

    // Every browser action is audited.
    let audited: Vec<String> = fx
        .audit
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.action.clone())
        .collect();
    assert!(audited.iter().any(|a| a == "browser.navigate"));
}

#[tokio::test]
async fn session_grants_cover_one_host_in_any_session() {
    let fx = fixture("").await;
    let mut events = fx.registry.events().subscribe();
    fx.call(cli(), "browser.session.start", json!({}))
        .await
        .unwrap();
    let nav = fx.spawn_call(
        mcp(),
        "browser.navigate",
        json!({"url": "https://docs.test/"}),
    );
    let asked = fx.approval(&mut events).await;
    fx.respond(&asked, "allow_session").await;
    nav.await.unwrap().unwrap();
    fx.call(cli(), "browser.session.stop", json!({}))
        .await
        .unwrap();

    // A new browser session: the grant still covers docs.test only.
    fx.call(cli(), "browser.session.start", json!({}))
        .await
        .unwrap();
    fx.call(
        mcp(),
        "browser.navigate",
        json!({"url": "https://docs.test/x"}),
    )
    .await
    .unwrap();
    let nav = fx.spawn_call(
        mcp(),
        "browser.navigate",
        json!({"url": "https://other.test/"}),
    );
    let asked = fx.approval(&mut events).await;
    fx.respond(&asked, "deny").await;
    assert!(nav.await.unwrap().is_err());
}

#[tokio::test]
async fn eval_is_asked_every_time() {
    let fx = fixture("[domains.\"docs.test\"]\nagents = \"allow\"\n").await;
    let mut events = fx.registry.events().subscribe();
    fx.call(cli(), "browser.session.start", json!({}))
        .await
        .unwrap();
    fx.call(
        mcp(),
        "browser.navigate",
        json!({"url": "https://docs.test/"}),
    )
    .await
    .unwrap();
    for _ in 0..2 {
        let call = fx.spawn_call(mcp(), "browser.eval", json!({"expression": "6 * 7"}));
        let asked = fx.approval(&mut events).await;
        assert!(matches!(
            asked,
            Event::ApprovalRequested {
                grantable: false,
                ..
            }
        ));
        let answered = fx.respond(&asked, "allow_session").await;
        assert_eq!(answered["decision"], "allow_once");
        let out = call.await.unwrap().unwrap();
        assert_eq!(out["value"], 42);
        assert_eq!(out["type"], "number");
    }
    // The user runs it without asking.
    fx.call(cli(), "browser.eval", json!({"expression": "1"}))
        .await
        .unwrap();
}

#[tokio::test]
async fn page_auth_and_consent_are_user_only() {
    let fx = fixture("").await;
    for action in ["browser.page_auth.allow", "browser.agents.allow"] {
        let err = fx
            .call(mcp(), action, json!({"domain": "api.test"}))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "{action}");
    }
    let out = fx
        .call(
            cli(),
            "browser.page_auth.allow",
            json!({"domain": "api.test"}),
        )
        .await
        .unwrap();
    assert_eq!(out["settings"]["page_auth"], true);
}

#[tokio::test]
async fn screenshots_are_files() {
    let fx = fixture("").await;
    fx.call(cli(), "browser.session.start", json!({}))
        .await
        .unwrap();
    let shot = fx
        .call(
            cli(),
            "browser.screenshot",
            json!({"inline": true, "full_page": true}),
        )
        .await
        .unwrap();
    let path = std::path::PathBuf::from(shot["path"].as_str().unwrap());
    assert!(path.starts_with(fx.dir.path().join("data/screenshots")));
    assert_eq!(std::fs::read(&path).unwrap(), b"\x89PNG fake");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        BASE64.decode(shot["base64"].as_str().unwrap()).unwrap(),
        b"\x89PNG fake"
    );
    assert_eq!(shot["mime_type"], "image/png");
    let clip = &fx.fake.log("Page.captureScreenshot")[0]["clip"];
    assert_eq!(clip["height"], 2000.0);

    let waited = fx
        .call(cli(), "browser.wait_for", json!({"text": "Welcome"}))
        .await
        .unwrap();
    assert!(waited["elapsed_ms"].as_u64().is_some());
    let err = fx
        .call(cli(), "browser.wait_for", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
}

#[tokio::test]
async fn capture_over_cdp_masks_on_arrival() {
    let fx = fixture("").await;
    fx.call(cli(), "browser.session.start", json!({}))
        .await
        .unwrap();
    // No extension, but a session: capture works.
    fx.call(
        cli(),
        "browser.capture.start",
        json!({"domains": ["api.test"]}),
    )
    .await
    .unwrap();
    let s = "S-T0";
    fx.fake.event(
        s,
        "Network.requestWillBeSent",
        json!({
            "requestId": "r1", "type": "Fetch", "timestamp": 1.0, "wallTime": 1_700_000_000.0,
            "documentURL": "https://app.test/",
            "request": {"url": "https://api.test/v1/items", "method": "POST",
                "headers": {"Content-Type": "application/json", "Authorization": "Bearer s3cret"},
                "postData": "{\"password\":\"s3cret\",\"q\":1}", "hasPostData": true}
        }),
    );
    fx.fake.event(s, "Network.requestWillBeSentExtraInfo", json!({
        "requestId": "r1", "headers": {"Content-Type": "application/json", "Authorization": "Bearer s3cret", "Cookie": "SID=s3cret"}
    }));
    fx.fake.event(s, "Network.responseReceived", json!({
        "requestId": "r1", "type": "Fetch",
        "response": {"status": 201, "mimeType": "application/json", "headers": {"content-type": "application/json"}}
    }));
    fx.fake.event(
        s,
        "Network.loadingFinished",
        json!({"requestId": "r1", "timestamp": 1.5}),
    );
    let captures = tokio::time::timeout(WAIT, async {
        loop {
            let out = fx.call(cli(), "browser.captures", json!({})).await.unwrap();
            if out["total"] == 1 {
                return out;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let c = &captures["captures"][0];
    assert_eq!(c["source"], "cdp:s1");
    assert_eq!(c["status"], 201);
    assert_eq!(c["duration_ms"], 500.0);
    assert!(c["response_body"].as_str().unwrap().contains("items"));
    let text = captures.to_string();
    assert!(!text.contains("s3cret"), "{text}");
    let names: Vec<&str> = c["request_headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"Cookie"), "full headers: {names:?}");
}

/// A workspace with an in-page request to api.test.
fn workspace(fx: &Fixture) -> std::path::PathBuf {
    let ws = fx.dir.path().join("ws");
    std::fs::create_dir_all(ws.join("requests")).unwrap();
    std::fs::write(
        ws.join("dispatcher.toml"),
        "format = 1\nname = \"Test\"\nid = \"0f6c2d7e-1111-4222-8333-444455556666\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("requests/next.toml"),
        "name = \"Next\"\nmethod = \"POST\"\nurl = \"https://api.test/v1/next\"\nmode = \"in_page\"\n\n[body]\ntype = \"text\"\ncontent = \"{}\"\n",
    )
    .unwrap();
    ws
}

#[tokio::test]
async fn in_page_requests_open_a_background_tab_and_borrow_page_auth() {
    let fx = fixture("[domains.\"api.test\"]\nin_page = true\npage_auth = true\n").await;
    let ws = workspace(&fx);
    fx.call(cli(), "workspace.open", json!({"path": ws}))
        .await
        .unwrap();
    fx.call(cli(), "browser.session.start", json!({}))
        .await
        .unwrap();

    // The page's own request carries a computed header.
    fx.fake.event(
        "S-T0",
        "Network.requestWillBeSent",
        json!({
            "requestId": "p1", "type": "XHR", "timestamp": 1.0,
            "request": {"url": "https://api.test/v1/player", "method": "POST",
                "headers": {"Authorization": "SAPISIDHASH 123_abc"}}
        }),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;

    let sent = fx
        .call(cli(), "request.send", json!({"id": "next"}))
        .await
        .unwrap();
    assert_eq!(sent["status"], 200);
    // A background tab on the origin was opened.
    let created = fx.fake.log("Target.createTarget");
    assert_eq!(created.last().unwrap()["background"], true);
    let navs = fx.fake.log("Page.navigate");
    assert_eq!(navs.last().unwrap()["url"], "https://api.test/");
    // The fetch carried the borrowed header, in the browser only.
    let evals = fx.fake.log("Runtime.evaluate");
    let fetch = evals.last().unwrap()["expression"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(fetch.contains("SAPISIDHASH 123_abc"));
    assert_eq!(evals.last().unwrap()["contextId"], 7, "an isolated world");
    let response = fx
        .call(
            cli(),
            "response.get",
            json!({"response_id": sent["response_id"]}),
        )
        .await
        .unwrap();
    assert!(!response.to_string().contains("123_abc"));
    // The page echoed the borrowed header: masked like a secret.
    assert_eq!(response["body"], r#"{"ok":true,"auth":"••••"}"#);
    assert_eq!(response["secrets_masked"], true);
    let records = fx.audit.0.lock().unwrap().clone();
    let fetched = records
        .iter()
        .find(|r| r.action == "browser.in_page.fetch")
        .unwrap();
    assert_eq!(fetched.input["via"], "cdp:s1");
    assert_eq!(fetched.input["page_auth"], true);
    assert!(!serde_json::to_string(&records).unwrap().contains("123_abc"));

    // Revoked: forgotten and no longer added.
    fx.call(
        cli(),
        "browser.page_auth.revoke",
        json!({"domain": "api.test"}),
    )
    .await
    .unwrap();
    fx.call(cli(), "request.send", json!({"id": "next"}))
        .await
        .unwrap();
    let evals = fx.fake.log("Runtime.evaluate");
    assert!(
        !evals.last().unwrap()["expression"]
            .as_str()
            .unwrap()
            .contains("SAPISIDHASH")
    );
    assert_eq!(
        fx.fake.log("Target.createTarget").len(),
        created.len(),
        "the tab is reused"
    );
}

#[tokio::test]
async fn without_page_auth_nothing_is_borrowed() {
    let fx = fixture("[domains.\"api.test\"]\nin_page = true\n").await;
    let ws = workspace(&fx);
    fx.call(cli(), "workspace.open", json!({"path": ws}))
        .await
        .unwrap();
    fx.call(cli(), "browser.session.start", json!({}))
        .await
        .unwrap();
    fx.fake.event(
        "S-T0",
        "Network.requestWillBeSent",
        json!({
            "requestId": "p1", "type": "XHR", "timestamp": 1.0,
            "request": {"url": "https://api.test/v1/player", "method": "POST",
                "headers": {"Authorization": "SAPISIDHASH 123_abc"}}
        }),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    fx.call(cli(), "request.send", json!({"id": "next"}))
        .await
        .unwrap();
    let evals = fx.fake.log("Runtime.evaluate");
    assert!(
        !evals.last().unwrap()["expression"]
            .as_str()
            .unwrap()
            .contains("SAPISIDHASH")
    );
}

#[tokio::test]
async fn in_page_without_extension_or_session_explains() {
    let fx = fixture("[domains.\"api.test\"]\nin_page = true\n").await;
    let ws = workspace(&fx);
    fx.call(cli(), "workspace.open", json!({"path": ws}))
        .await
        .unwrap();
    let err = fx
        .call(cli(), "request.send", json!({"id": "next"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Transport);
}
