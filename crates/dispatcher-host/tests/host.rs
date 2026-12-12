//! Host integration tests. They use the in-memory secret store and never
//! touch the OS keychain.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dispatcher_core::action::{
    Action, ActionContext, ActionError, AuditRecord, AuditSink, Caller, CancellationToken,
    ErrorCode, Invocation, JobState, JobStatus, RegistryError,
};
use dispatcher_core::action::{InteractivePolicy, REDACTED};
use dispatcher_core::actions::{OpenWorkspace, OpenWorkspaceInput};
use dispatcher_core::entitlements::Entitlements;
use dispatcher_core::events::Event;
use dispatcher_core::model::SendMode;
use dispatcher_core::secrets::{MemorySecretStore, SecretKey, SecretStore};
use dispatcher_core::transport::Transports;
use dispatcher_host::{ApprovalMode, FileAudit, Host, HostBuilder};
use futures::FutureExt;
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::TryRecvError;

const TIMEOUT: Duration = Duration::from_secs(10);

fn caller() -> Caller {
    Caller::Cli {
        client: "host-test".into(),
    }
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// A temp copy of `tests/fixtures/basic`; the `TempDir` must outlive its use.
fn temp_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("basic");
    copy_dir(&fixture(), &root);
    (dir, root)
}

fn memory_host() -> HostBuilder {
    Host::builder().memory_secrets().worker_threads(2)
}

fn open(root: &Path) -> Invocation {
    Invocation::new(
        "workspace.open",
        json!({ "path": root.to_string_lossy() }),
        caller(),
    )
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Empty {}

/// Waits until cancelled.
struct Wait;

impl Action for Wait {
    const ID: &'static str = "test.wait";
    const TITLE: &'static str = "Wait";
    const DESCRIPTION: &'static str = "Never finishes on its own.";
    const SIDE_EFFECT: dispatcher_core::action::SideEffect =
        dispatcher_core::action::SideEffect::External;
    const LONG_RUNNING: bool = true;
    type Input = Empty;
    type Output = Empty;

    fn run(
        &self,
        _cx: ActionContext,
        _input: Empty,
    ) -> BoxFuture<'static, Result<Empty, ActionError>> {
        futures::future::pending().boxed()
    }
}

fn with_wait(builder: HostBuilder) -> HostBuilder {
    builder.module(|b| -> Result<(), RegistryError> {
        b.register(Wait)?;
        Ok(())
    })
}

/// Receives events until `pred` matches one, without any async runtime.
fn wait_for(rx: &mut broadcast::Receiver<Event>, pred: impl Fn(&Event) -> bool) -> Event {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match rx.try_recv() {
            Ok(event) if pred(&event) => return event,
            Ok(_) => {}
            Err(TryRecvError::Empty) => {
                assert!(Instant::now() < deadline, "timed out waiting for an event");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("event bus: {e}"),
        }
    }
}

#[test]
fn invoke_from_a_non_tokio_executor() {
    let (_dir, root) = temp_workspace();
    let host = memory_host().build().unwrap();
    // No tokio runtime on this thread: the future is a oneshot receiver.
    let out = futures::executor::block_on(host.invoke(open(&root))).unwrap();
    assert_eq!(out["workspace"]["name"], "Basic API");
    assert_eq!(
        out["workspace"]["id"],
        "6f1c2d7e-3b4a-4c5d-8e9f-0a1b2c3d4e5f"
    );
    assert!(!out["tree"].as_array().unwrap().is_empty());
}

#[test]
fn typed_call() {
    let (_dir, root) = temp_workspace();
    let host = memory_host().build().unwrap();
    let out = futures::executor::block_on(
        host.call::<OpenWorkspace>(OpenWorkspaceInput { path: root }, caller()),
    )
    .unwrap();
    assert_eq!(out.workspace.name, "Basic API");
}

#[test]
fn unknown_action_is_not_found() {
    let host = memory_host().build().unwrap();
    let err = futures::executor::block_on(host.invoke(Invocation::new(
        "nope.nothing",
        json!({}),
        caller(),
    )))
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_handle_on_a_multi_thread_runtime() {
    let (_dir, root) = temp_workspace();
    let host = Host::builder()
        .memory_secrets()
        .with_handle(tokio::runtime::Handle::current())
        .build()
        .unwrap();
    let out = host.invoke(open(&root)).await.unwrap();
    assert_eq!(out["workspace"]["name"], "Basic API");
    // Dropping a host that borrows a runtime must not shut that runtime down.
    drop(host);
    tokio::task::yield_now().await;
}

#[tokio::test]
async fn with_handle_on_a_current_thread_runtime() {
    let (_dir, root) = temp_workspace();
    let host = Host::builder()
        .memory_secrets()
        .with_handle(tokio::runtime::Handle::current())
        .build()
        .unwrap();
    let out = host.invoke(open(&root)).await.unwrap();
    assert_eq!(out["workspace"]["name"], "Basic API");
}

#[test]
fn events_reach_subscribers() {
    let (_dir, root) = temp_workspace();
    let host = memory_host().build().unwrap();
    let mut rx = host.subscribe();
    futures::executor::block_on(host.invoke(open(&root))).unwrap();

    let mut seen = Vec::new();
    while let Ok(event) = rx.try_recv() {
        seen.push(event);
    }
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::WorkspaceOpened { workspace_id, .. }
                if workspace_id == "6f1c2d7e-3b4a-4c5d-8e9f-0a1b2c3d4e5f"
        )),
        "{seen:?}"
    );
    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::ActionCompleted { id, .. } if id == "workspace.open")),
        "{seen:?}"
    );
}

#[test]
fn run_and_cancel_a_job() {
    let host = with_wait(memory_host()).build().unwrap();
    let mut rx = host.subscribe();
    let id = host.spawn_job(Invocation::new("test.wait", json!({}), caller()));

    wait_for(
        &mut rx,
        |e| matches!(e, Event::JobStarted { job_id, .. } if *job_id == id),
    );
    assert_eq!(host.job(&id).unwrap().state, JobState::Running);
    assert!(host.jobs().iter().any(|j| j.id == id));

    assert!(host.cancel_job(&id));
    let finished = wait_for(
        &mut rx,
        |e| matches!(e, Event::JobFinished { job_id, .. } if *job_id == id),
    );
    assert!(matches!(
        finished,
        Event::JobFinished {
            status: JobStatus::Cancelled,
            ..
        }
    ));
    assert_eq!(host.job(&id).unwrap().state, JobState::Cancelled);
    assert!(!host.cancel_job(&id), "already finished");
}

#[test]
fn a_job_runs_to_completion() {
    let (_dir, root) = temp_workspace();
    let host = memory_host().build().unwrap();
    let mut rx = host.subscribe();
    let id = host.spawn_job(open(&root));
    wait_for(
        &mut rx,
        |e| matches!(e, Event::JobFinished { job_id, .. } if *job_id == id),
    );
    match host.job(&id).unwrap().state {
        JobState::Succeeded(out) => assert_eq!(out["workspace"]["name"], "Basic API"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn cancel_an_invocation() {
    let host = with_wait(memory_host()).build().unwrap();
    let cancel = CancellationToken::new();
    let pending =
        host.invoke(Invocation::new("test.wait", json!({}), caller()).with_cancel(cancel.clone()));
    cancel.cancel();
    let err = futures::executor::block_on(pending).unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);
}

#[test]
fn dropping_the_host_shuts_the_runtime_down() {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let host = with_wait(memory_host()).build().unwrap();
        let pending = host.invoke(Invocation::new("test.wait", json!({}), caller()));
        drop(host);
        // The runtime is gone, so the pending invocation resolves at once.
        let _ = tx.send(futures::executor::block_on(pending));
    });
    let result = rx.recv_timeout(TIMEOUT).expect("dropping the host hung");
    assert_eq!(result.unwrap_err().code, ErrorCode::Cancelled);
}

#[test]
fn dropping_the_last_clone_inside_the_runtime_does_not_panic() {
    let host = memory_host().build().unwrap();
    let handle = host.handle().clone();
    let (tx, rx) = mpsc::channel();
    handle.spawn(async move {
        drop(host);
        let _ = tx.send(());
    });
    rx.recv_timeout(TIMEOUT)
        .expect("the task dropping the host never finished");
}

#[test]
fn services_are_installed() {
    let store = Arc::new(MemorySecretStore::new());
    let host = memory_host()
        .secret_store(Arc::clone(&store) as Arc<dyn SecretStore>)
        .build()
        .unwrap();
    let services = host.registry().services();

    let key = SecretKey::new("ws", "dev", "token");
    store.set(&key, &"s3cret".into()).unwrap();
    // request.send reads `cx.service::<Arc<dyn SecretStore>>()`: it must be
    // exactly the store the host was given, not core's empty fallback.
    let shared = services.get::<Arc<dyn SecretStore>>().unwrap();
    assert!(std::ptr::addr_eq(
        Arc::as_ptr(&*shared),
        Arc::as_ptr(&store)
    ));
    assert_eq!(shared.get(&key).unwrap().unwrap().expose(), "s3cret");
    assert_eq!(
        host.secrets().get(&key).unwrap().unwrap().expose(),
        "s3cret"
    );

    let entitlements = services.get::<Arc<dyn Entitlements>>().unwrap();
    assert!(entitlements.has("anything"));

    let transports = services.get::<Transports>().unwrap();
    assert!(transports.get(SendMode::Direct).is_ok());
    // The impersonated transport comes with the `impersonate` feature.
    assert_eq!(
        transports.get(SendMode::Impersonated).is_ok(),
        cfg!(feature = "impersonate")
    );
}

#[test]
fn http_can_be_disabled() {
    let host = memory_host().http(false).build().unwrap();
    let transports = host.registry().services().get::<Transports>().unwrap();
    assert!(transports.get(SendMode::Direct).is_err());
}

#[test]
fn agent_actions_are_registered_and_can_be_disabled() {
    let has_agent = |host: &Host| host.specs().iter().any(|s| s.id.as_str() == "agent.run");
    assert!(has_agent(&memory_host().build().unwrap()));
    assert!(!has_agent(&memory_host().agent(false).build().unwrap()));
}

fn call(host: &Host, action: &str, input: Value) -> Result<Value, ActionError> {
    futures::executor::block_on(host.invoke(Invocation::new(action, input, caller())))
}

#[test]
fn browser_module_is_installed_and_can_be_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let host = memory_host()
        .browser_config(dir.path().join("browser.toml"))
        .build()
        .unwrap();
    assert!(
        host.specs()
            .iter()
            .any(|s| s.id.as_str() == "browser.status")
    );
    let transports = host.registry().services().get::<Transports>().unwrap();
    assert!(transports.get(SendMode::InPage).is_ok());
    // request.send's per-domain consent and synced cookies.
    assert!(
        host.registry()
            .services()
            .get::<Arc<dyn dispatcher_core::session::BrowserSession>>()
            .is_some()
    );
    // Embedded: no bridge socket, so the status says to start the daemon.
    let status = call(&host, "browser.status", json!({})).unwrap();
    assert_eq!(status["connected"], false);
    assert!(status["hint"].as_str().unwrap().contains("daemon"));
    // Consent goes to the given file.
    call(
        &host,
        "browser.cookies.allow",
        json!({"domain": "example.com"}),
    )
    .unwrap();
    let text = std::fs::read_to_string(dir.path().join("browser.toml")).unwrap();
    assert!(text.contains("[domains.\"example.com\"]"), "{text}");

    let host = memory_host().browser(false).build().unwrap();
    assert!(
        !host
            .specs()
            .iter()
            .any(|s| s.id.as_str().starts_with("browser."))
    );
}

#[test]
fn browser_sessions_need_approval_despite_user_rules() {
    let dir = tempfile::tempdir().unwrap();
    // A user rule allowing every action for every agent.
    let policy = InteractivePolicy::from_toml(
        "[[rule]]\ncaller = \"*\"\naction = \"*\"\ndecision = \"allow\"\n",
    )
    .unwrap();
    let host = memory_host()
        .browser_config(dir.path().join("browser.toml"))
        .policy(policy)
        .build()
        .unwrap();
    let agent = Caller::Agent {
        session: "s".into(),
    };
    let invoke = |action: &str| {
        futures::executor::block_on(host.invoke(Invocation::new(
            action,
            json!({"domain": "example.com"}),
            agent.clone(),
        )))
    };
    // Still asked (and denied at once: no responder in an embedded host).
    let err = invoke("browser.cookies.sync").unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(err.message.contains("approve"), "{}", err.message);
    // Consent is the user's alone.
    let err = invoke("browser.cookies.allow").unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(
        err.message.contains("only you can grant"),
        "{}",
        err.message
    );
    // Everything else follows the user's rule.
    invoke("browser.status").map(|_| ()).unwrap_or_else(|e| {
        assert_ne!(e.code, ErrorCode::Denied, "{e:?}");
    });
}

#[test]
fn specs_list_the_core_actions() {
    let host = memory_host().build().unwrap();
    let ids: Vec<String> = host
        .specs()
        .into_iter()
        .map(|s| s.id.as_str().to_owned())
        .collect();
    for id in [
        "workspace.open",
        "workspace.list",
        "request.get",
        "response.get",
    ] {
        assert!(ids.iter().any(|i| i == id), "{id} missing from {ids:?}");
    }
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<String>>>);

impl AuditSink for Recorder {
    fn record(&self, record: &AuditRecord) {
        self.0.lock().unwrap().push(record.action.clone());
    }
}

#[test]
fn custom_policy_and_audit() {
    struct DenyAll;
    impl dispatcher_core::action::ApprovalPolicy for DenyAll {
        fn check(
            &self,
            _caller: &Caller,
            _spec: &dispatcher_core::action::ActionSpec,
            _input: &Value,
        ) -> dispatcher_core::action::Decision {
            dispatcher_core::action::Decision::Deny("no".into())
        }
    }

    let recorder = Recorder::default();
    let host = memory_host()
        .policy(DenyAll)
        .audit(recorder.clone())
        .build()
        .unwrap();
    let err = futures::executor::block_on(host.invoke(Invocation::new(
        "workspace.list",
        json!({}),
        caller(),
    )))
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert_eq!(
        *recorder.0.lock().unwrap(),
        vec!["workspace.list".to_owned()]
    );
}

/// A full HTTP round trip through the host: the secret comes from the store
/// the host was built with, through the `Arc<dyn SecretStore>` service that
/// `request.send` reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_send_uses_the_host_secret_store() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .and(header("authorization", "Bearer s3cret"))
        .respond_with(ResponseTemplate::new(200).set_body_string("[]"))
        .expect(1)
        .mount(&server)
        .await;

    let store = MemorySecretStore::new().with(
        SecretKey::new("6f1c2d7e-3b4a-4c5d-8e9f-0a1b2c3d4e5f", "dev", "token"),
        "s3cret",
    );
    // The host owns its runtime; this test's runtime only drives wiremock.
    let host = memory_host().secret_store(Arc::new(store)).build().unwrap();
    let (_dir, root) = temp_workspace();
    host.invoke(open(&root)).await.unwrap();

    let out = host
        .invoke(Invocation::new(
            "request.send",
            json!({ "id": "users/list-users", "vars": { "base_url": server.uri() } }),
            caller(),
        ))
        .await
        .unwrap();
    assert_eq!(out["status"], 200);
}

// ---- approvals and audit ----

/// A `write` action, so agents and MCP clients are asked.
struct Touch;

impl Action for Touch {
    const ID: &'static str = "test.touch";
    const TITLE: &'static str = "Touch";
    const DESCRIPTION: &'static str = "Changes nothing, but says it writes.";
    const SIDE_EFFECT: dispatcher_core::action::SideEffect =
        dispatcher_core::action::SideEffect::Write;
    type Input = TouchInput;
    type Output = Empty;

    fn run(
        &self,
        _cx: ActionContext,
        _input: TouchInput,
    ) -> BoxFuture<'static, Result<Empty, ActionError>> {
        futures::future::ready(Ok(Empty {})).boxed()
    }
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct TouchInput {
    note: String,
    token: String,
}

fn approvals_host(mode: ApprovalMode) -> HostBuilder {
    memory_host()
        .policy(InteractivePolicy::new())
        .approvals(mode)
        .module(|b| -> Result<(), RegistryError> {
            b.register(Touch)?;
            Ok(())
        })
}

fn mcp() -> Caller {
    Caller::Mcp {
        client: "claude".into(),
    }
}

fn touch(caller: Caller) -> Invocation {
    Invocation::new("test.touch", json!({"note": "x", "token": "t0k"}), caller)
}

#[test]
fn embedded_default_denies_prompts_at_once() {
    let host = approvals_host(ApprovalMode::default()).build().unwrap();
    let err = futures::executor::block_on(host.invoke(touch(mcp()))).unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(
        err.message.contains("dispatch approvals"),
        "{}",
        err.message
    );
    // The user's own clients aren't asked.
    futures::executor::block_on(host.invoke(touch(caller()))).unwrap();
}

#[test]
fn disabled_approvals_keep_approval_required() {
    let host = approvals_host(ApprovalMode::Disabled).build().unwrap();
    assert!(host.approvals().is_none());
    let err = futures::executor::block_on(host.invoke(touch(mcp()))).unwrap_err();
    assert_eq!(err.code, ErrorCode::ApprovalRequired);
}

/// Shares one `FileAudit` between the host and the test.
struct SharedAudit(Arc<FileAudit>);

impl AuditSink for SharedAudit {
    fn record(&self, record: &AuditRecord) {
        self.0.record(record);
    }
}

#[test]
fn interactive_approval_with_audit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit.jsonl");
    let audit = Arc::new(FileAudit::open(&path).unwrap());
    let host = approvals_host(ApprovalMode::Interactive)
        .audit(SharedAudit(Arc::clone(&audit)))
        .build()
        .unwrap();
    let mut rx = host.subscribe();
    let waiting = host.invoke(touch(mcp()));
    let event = wait_for(&mut rx, |e| matches!(e, Event::ApprovalRequested { .. }));
    let Event::ApprovalRequested {
        approval_id, input, ..
    } = event
    else {
        unreachable!()
    };
    assert_eq!(input["token"], REDACTED);
    let ui = Caller::Ui { client: "w".into() };
    futures::executor::block_on(host.invoke(Invocation::new(
        "approval.respond",
        json!({"approval_id": approval_id, "decision": "allow_once"}),
        ui,
    )))
    .unwrap();
    futures::executor::block_on(waiting).unwrap();

    audit.flush();
    let lines: Vec<Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // The approver's call and the call it unblocks finish on separate tasks,
    // so their records can land in either order.
    assert_eq!(lines.len(), 2, "{lines:?}");
    let by_action = |action: &str| {
        lines
            .iter()
            .find(|l| l["action"] == action)
            .unwrap_or_else(|| panic!("no audit record for {action}: {lines:?}"))
    };
    let respond = by_action("approval.respond");
    let touch = by_action("test.touch");
    assert_eq!(respond["caller"]["kind"], "ui");
    assert_eq!(touch["caller"]["kind"], "mcp");
    assert_eq!(touch["input"]["token"], REDACTED);
    assert_eq!(touch["outcome"]["status"], "completed");
}

#[test]
fn interactive_approvals_expire_on_the_host_timer() {
    let host = approvals_host(ApprovalMode::Interactive)
        .approval_timeout(Duration::from_millis(50))
        .build()
        .unwrap();
    let started = Instant::now();
    let err = futures::executor::block_on(host.invoke(touch(mcp()))).unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(err.message.contains("expired"), "{}", err.message);
    assert!(started.elapsed() < TIMEOUT);
    assert!(host.approvals().unwrap().pending().is_empty());
}

/// An agent's redirect to a host the policy doesn't allow is not followed:
/// the 3xx comes back instead. The user's own sends follow it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_dont_follow_redirects_the_policy_would_ask_about() {
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let a = MockServer::start().await;
    let b = MockServer::start().await;
    let other = format!("http://localhost:{}/land", b.address().port());
    Mock::given(path("/go"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", other.as_str()))
        .mount(&a)
        .await;
    Mock::given(path("/land"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&b)
        .await;
    // 127.0.0.1 is allowed (loopback); `localhost` asks.
    let policy = InteractivePolicy::from_toml(
        "[[rule]]\nid = \"named\"\nhost = \"localhost\"\ndecision = \"ask\"\n",
    )
    .unwrap();
    let host = Host::builder()
        .memory_secrets()
        .with_handle(tokio::runtime::Handle::current())
        .policy(policy)
        .build()
        .unwrap();
    let send = |caller: Caller| {
        host.invoke(Invocation::new(
            "request.send",
            json!({ "request": { "url": format!("{}/go", a.uri()) } }),
            caller,
        ))
    };
    let out = send(Caller::Mcp {
        client: "claude".into(),
    })
    .await
    .unwrap();
    assert_eq!(out["status"], 302);
    assert_eq!(out["redirects"], 0);
    assert!(b.received_requests().await.unwrap().is_empty());
    let out = send(caller()).await.unwrap();
    assert_eq!(out["status"], 200);
}
