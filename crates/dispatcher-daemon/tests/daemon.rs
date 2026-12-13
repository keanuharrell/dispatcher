//! End-to-end tests: a real daemon on a temp socket, real clients, real file
//! watching. Filesystem events can lag (macOS FSEvents by up to ~500 ms), so
//! waits are generous and disk edits are retried until the watcher reports
//! them.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use dispatcher_core::events::Event;
use dispatcher_daemon::{DaemonConfig, DaemonError, run};
use dispatcher_host::Host;
use dispatcher_protocol::{Client, ClientInfo, ClientKind};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::json;
use tempfile::TempDir;
use tokio::task::JoinHandle;

const READY_TIMEOUT: Duration = Duration::from_secs(5);
const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

type Events = BoxStream<'static, Event>;

struct Daemon {
    socket: PathBuf,
    task: JoinHandle<Result<(), DaemonError>>,
    _dir: TempDir,
}

impl Daemon {
    async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    async fn start_with(adjust: impl FnOnce(&mut DaemonConfig)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let task = spawn_daemon(config(&socket, adjust));
        wait_ready(&socket).await;
        Self {
            socket,
            task,
            _dir: dir,
        }
    }

    async fn client(&self) -> (Client, Events) {
        let client = Client::connect(&self.socket).await.unwrap();
        client
            .initialize(ClientInfo::new("daemon-test", ClientKind::Cli, "0"))
            .await
            .unwrap();
        // Created before subscribing so nothing is missed.
        let events = client.events();
        client.subscribe_events(None).await.unwrap();
        (client, events)
    }

    async fn stopped(self) -> Result<(), DaemonError> {
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("daemon exits in time")
            .expect("daemon task doesn't panic")
    }
}

fn config(socket: &Path, adjust: impl FnOnce(&mut DaemonConfig)) -> DaemonConfig {
    let mut config = DaemonConfig::new(socket);
    config.handle_signals = false;
    config.idle_timeout = None;
    config.debounce = Duration::from_millis(50);
    adjust(&mut config);
    config
}

fn spawn_daemon(config: DaemonConfig) -> JoinHandle<Result<(), DaemonError>> {
    let host = Host::builder()
        .memory_secrets()
        .with_handle(tokio::runtime::Handle::current())
        .build()
        .unwrap();
    tokio::spawn(run(config, host))
}

async fn wait_ready(socket: &Path) {
    let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
    while Client::connect(socket).await.is_err() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "daemon didn't start listening"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A fresh copy of `tests/fixtures/basic`.
fn workspace_copy() -> TempDir {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic");
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&src, dir.path());
    dir
}

fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

async fn open(client: &Client, root: &Path) {
    client
        .invoke("workspace.open", json!({ "path": root }))
        .await
        .unwrap();
}

/// Waits for an event matching `pred`, recording every event seen.
async fn wait_for(
    events: &mut Events,
    timeout: Duration,
    seen: &mut Vec<Event>,
    pred: impl Fn(&Event) -> bool,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, events.next()).await {
            Ok(Some(event)) => {
                let hit = pred(&event);
                seen.push(event);
                if hit {
                    return true;
                }
            }
            Ok(None) | Err(_) => return false,
        }
    }
}

fn request_changed(event: &Event, request: &str) -> bool {
    matches!(event, Event::RequestChanged { id, .. } if id == request)
}

/// Rewrites a request file on disk until the watcher reports it (the watch
/// may not be installed yet right after `workspace.open`).
async fn edit_until_reported(
    events: &mut Events,
    root: &Path,
    request: &str,
    seen: &mut Vec<Event>,
) {
    let file = root.join("requests").join(format!("{request}.toml"));
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    for attempt in 0.. {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no RequestChanged for {request} after editing it on disk"
        );
        let content = format!(
            "name = \"Edited\"\nmethod = \"GET\"\nurl = \"http://example.test/{attempt}\"\n"
        );
        fs::write(&file, content).unwrap();
        if wait_for(events, Duration::from_millis(1500), seen, |e| {
            request_changed(e, request)
        })
        .await
        {
            return;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn external_edit_emits_request_changed() {
    let daemon = Daemon::start().await;
    let ws = workspace_copy();
    let (client, mut events) = daemon.client().await;
    open(&client, ws.path()).await;
    let mut seen = Vec::new();
    edit_until_reported(&mut events, ws.path(), "health", &mut seen).await;
    // The daemon's copy was reloaded.
    let got = client
        .invoke("request.get", json!({ "id": "health" }))
        .await
        .unwrap();
    assert_eq!(got["request"]["name"], "Edited");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn environment_edit_emits_workspace_changed() {
    let daemon = Daemon::start().await;
    let ws = workspace_copy();
    let (client, mut events) = daemon.client().await;
    open(&client, ws.path()).await;
    let mut seen = Vec::new();
    // Make sure the watch is live first.
    edit_until_reported(&mut events, ws.path(), "health", &mut seen).await;
    let file = ws.path().join("environments/dev.toml");
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    for attempt in 0.. {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no WorkspaceChanged"
        );
        fs::write(
            &file,
            format!("name = \"Dev {attempt}\"\n\n[vars]\nbase_url = \"http://x\"\n"),
        )
        .unwrap();
        let hit = wait_for(&mut events, Duration::from_millis(1500), &mut seen, |e| {
            matches!(e, Event::WorkspaceChanged { path, .. } if path == "environments/dev.toml")
        })
        .await;
        if hit {
            break;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn folder_toml_edit_emits_workspace_changed() {
    let daemon = Daemon::start().await;
    let ws = workspace_copy();
    let (client, mut events) = daemon.client().await;
    open(&client, ws.path()).await;
    let mut seen = Vec::new();
    // Make sure the watch is live first.
    edit_until_reported(&mut events, ws.path(), "health", &mut seen).await;
    let file = ws.path().join("requests/users/folder.toml");
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    let mut name = String::new();
    for attempt in 0.. {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no WorkspaceChanged"
        );
        name = format!("People {attempt}");
        fs::write(&file, format!("name = \"{name}\"\n")).unwrap();
        let hit = wait_for(&mut events, Duration::from_millis(1500), &mut seen, |e| {
            matches!(e, Event::WorkspaceChanged { path, .. } if path == "requests/users/folder.toml")
        })
        .await;
        if hit {
            break;
        }
    }
    // The daemon's tree shows the folder's display name.
    let out = client
        .invoke("workspace.open", json!({ "path": ws.path() }))
        .await
        .unwrap();
    let tree = out["tree"].as_array().unwrap();
    assert!(
        tree.iter()
            .any(|n| n["path"] == "users" && n["name"] == name.as_str()),
        "{tree:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn own_writes_are_not_reported_twice() {
    let daemon = Daemon::start().await;
    let ws = workspace_copy();
    let (client, mut events) = daemon.client().await;
    open(&client, ws.path()).await;
    let mut warmup = Vec::new();
    edit_until_reported(&mut events, ws.path(), "health", &mut warmup).await;

    client
        .invoke(
            "request.update",
            json!({ "id": "users/list-users", "patch": { "url": "http://changed.test" } }),
        )
        .await
        .unwrap();
    // Barrier: once the watcher reports a later disk edit, it has handled the
    // update's file events too.
    let mut seen = Vec::new();
    edit_until_reported(&mut events, ws.path(), "forms/login", &mut seen).await;
    // And a little extra for stragglers.
    wait_for(&mut events, Duration::from_millis(500), &mut seen, |_| {
        false
    })
    .await;
    let count = seen
        .iter()
        .filter(|e| request_changed(e, "users/list-users"))
        .count();
    assert_eq!(count, 1, "events: {seen:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_clients_both_receive_events() {
    let daemon = Daemon::start().await;
    let ws = workspace_copy();
    let (a, mut a_events) = daemon.client().await;
    let (_b, mut b_events) = daemon.client().await;
    open(&a, ws.path()).await;
    a.invoke(
        "request.update",
        json!({ "id": "health", "patch": { "name": "Renamed" } }),
    )
    .await
    .unwrap();
    for events in [&mut a_events, &mut b_events] {
        let mut seen = Vec::new();
        assert!(
            wait_for(events, EVENT_TIMEOUT, &mut seen, |e| request_changed(
                e, "health"
            ))
            .await
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_daemon_on_the_same_socket_is_refused() {
    let daemon = Daemon::start().await;
    let second = spawn_daemon(config(&daemon.socket, |_| {}));
    let result = tokio::time::timeout(READY_TIMEOUT, second)
        .await
        .unwrap()
        .unwrap();
    match result {
        Err(DaemonError::AlreadyRunning { pid, .. }) => {
            assert_eq!(pid, Some(std::process::id()));
        }
        other => panic!("expected AlreadyRunning, got {other:?}"),
    }
    // The first daemon still serves.
    let (client, _) = daemon.client().await;
    client.status().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_socket_file_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    // A socket file left behind by a daemon that died.
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    assert!(socket.exists());
    assert!(Client::connect(&socket).await.is_err());
    let task = spawn_daemon(config(&socket, |_| {}));
    wait_ready(&socket).await;
    let client = Client::connect(&socket).await.unwrap();
    client
        .initialize(ClientInfo::new("t", ClientKind::Cli, "0"))
        .await
        .unwrap();
    client.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn socket_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let daemon = Daemon::start().await;
    let mode = fs::metadata(&daemon.socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    // The browser bridge sits next to it, just as private.
    let bridge = dispatcher_browser::bridge_socket_path(&daemon.socket);
    assert_eq!(bridge.file_name().unwrap(), "daemon.browser.sock");
    let mode = fs::metadata(&bridge).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let dir_mode = fs::metadata(daemon.socket.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_timeout_fires_once_clients_leave() {
    let daemon = Daemon::start_with(|c| c.idle_timeout = Some(Duration::from_millis(300))).await;
    let (client, _) = daemon.client().await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(
        !daemon.task.is_finished(),
        "a connected client keeps the daemon alive"
    );
    drop(client);
    let socket = daemon.socket.clone();
    daemon.stopped().await.unwrap();
    assert!(!socket.exists(), "the socket is removed on exit");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_removes_the_socket() {
    let daemon = Daemon::start().await;
    let (client, _) = daemon.client().await;
    client.shutdown().await.unwrap();
    let socket = daemon.socket.clone();
    daemon.stopped().await.unwrap();
    assert!(!socket.exists());
    assert!(Client::connect(&socket).await.is_err());
    assert!(!dispatcher_browser::bridge_socket_path(&socket).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_jobs_are_collected_after_retention() {
    let daemon = Daemon::start_with(|c| c.job_retention = Duration::from_millis(200)).await;
    let (client, _) = daemon.client().await;
    let job = client
        .invoke_detached("workspace.list", json!({}))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    let mut finished = false;
    while tokio::time::Instant::now() < deadline {
        match client.job(&job).await.unwrap() {
            Some(j) if j.state.is_finished() => finished = true,
            Some(_) => {}
            None if finished => return,
            None => panic!("job vanished before it was seen finished"),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("finished job was never collected (finished: {finished})");
}

/// An MCP client's write waits for approval; a UI client approves it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_write_is_approved_by_a_ui_client() {
    use dispatcher_core::action::{ApprovalOutcome, Caller, InteractivePolicy};
    use dispatcher_host::{ApprovalMode, FileAudit};

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let audit_path = dir.path().join("state/audit.jsonl");
    let host = Host::builder()
        .memory_secrets()
        .with_handle(tokio::runtime::Handle::current())
        .policy(InteractivePolicy::new())
        .approvals(ApprovalMode::Interactive)
        .audit(FileAudit::open(&audit_path).unwrap())
        .build()
        .unwrap();
    let task = tokio::spawn(run(config(&socket, |_| {}), host));
    wait_ready(&socket).await;

    let ws = workspace_copy();
    let ui = Client::connect(&socket).await.unwrap();
    ui.initialize(ClientInfo::new("app", ClientKind::Ui, "0"))
        .await
        .unwrap();
    let mut events = ui.events();
    ui.subscribe_events(None).await.unwrap();
    open(&ui, ws.path()).await;

    let mcp = Client::connect(&socket).await.unwrap();
    mcp.initialize(ClientInfo::new("claude", ClientKind::Mcp, "0"))
        .await
        .unwrap();
    // Reads need no approval.
    mcp.invoke("workspace.list", json!({})).await.unwrap();
    let pending = tokio::spawn(async move {
        let result = mcp
            .invoke("request.create", json!({ "name": "From MCP" }))
            .await;
        (mcp, result)
    });

    let mut seen = Vec::new();
    assert!(
        wait_for(&mut events, EVENT_TIMEOUT, &mut seen, |e| matches!(
            e,
            Event::ApprovalRequested { .. }
        ))
        .await,
        "no approval_requested: {seen:?}"
    );
    let Some(Event::ApprovalRequested {
        approval_id,
        caller,
        action,
        ..
    }) = seen.pop()
    else {
        unreachable!()
    };
    assert_eq!(
        caller,
        Caller::Mcp {
            client: "claude".into()
        }
    );
    assert_eq!(action, "request.create");
    let listed = ui.invoke("approval.list", json!({})).await.unwrap();
    assert_eq!(listed["approvals"][0]["approval_id"], approval_id);

    ui.invoke(
        "approval.respond",
        json!({ "approval_id": approval_id, "decision": "allow_once" }),
    )
    .await
    .unwrap();
    let (mcp, result) = tokio::time::timeout(EVENT_TIMEOUT, pending)
        .await
        .expect("the approved call finishes")
        .unwrap();
    let created = result.unwrap();
    assert_eq!(created["request"]["name"], "From MCP");
    assert!(
        wait_for(&mut events, EVENT_TIMEOUT, &mut seen, |e| matches!(
            e,
            Event::ApprovalResolved {
                decision: ApprovalOutcome::AllowOnce,
                by: Some(Caller::Ui { .. }),
                ..
            }
        ))
        .await,
        "no approval_resolved: {seen:?}"
    );

    // The MCP client can't answer approvals itself.
    let err = mcp
        .invoke(
            "approval.respond",
            json!({ "approval_id": "x", "decision": "allow_once" }),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("denied"), "{err}");

    // The audit log is written on a background thread: poll it. The UI's
    // own calls are not audited, except approval.respond. Records are
    // written when an invocation ends, so the UI's answer comes first.
    let expected = [
        "workspace.list",   // MCP read
        "approval.respond", // UI answer
        "request.create",   // the approved MCP write
        "approval.respond", // the MCP client's denied attempt
    ];
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        let actions: Vec<String> = fs::read_to_string(&audit_path)
            .unwrap_or_default()
            .lines()
            .map(|l| {
                let record: serde_json::Value = serde_json::from_str(l).unwrap();
                record["action"].as_str().unwrap().to_owned()
            })
            .collect();
        if actions.len() >= expected.len() {
            assert_eq!(actions, expected);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "audit log incomplete: {actions:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    ui.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handshake_reports_the_configured_executable() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("dispatch");
    fs::write(&exe, b"v1").unwrap();
    let path = exe.clone();
    let daemon = Daemon::start_with(move |c| c.exe = Some(path)).await;
    let (client, _) = daemon.client().await;
    let server = client.server().unwrap().server;
    assert_eq!(server.exe.as_deref(), Some(exe.as_path()));
    assert!(server.build_id.is_some());
}

/// A daemon started by hand (not replaceable) never exits for a client of
/// another build; a pending approval keeps a replaceable one too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_if_idle_reports_why_the_daemon_stays() {
    use dispatcher_core::action::InteractivePolicy;
    use dispatcher_host::ApprovalMode;

    let manual = Daemon::start().await;
    let (client, _) = manual.client().await;
    let idle = client.shutdown_if_idle().await.unwrap();
    assert!(!idle.shutdown);
    assert_eq!(
        idle.busy,
        ["it was started by hand (foreground or custom options)"]
    );
    client.shutdown().await.unwrap();
    manual.stopped().await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let host = Host::builder()
        .memory_secrets()
        .with_handle(tokio::runtime::Handle::current())
        .policy(InteractivePolicy::new())
        .approvals(ApprovalMode::Interactive)
        .build()
        .unwrap();
    let task = tokio::spawn(run(config(&socket, |c| c.replaceable = true), host));
    wait_ready(&socket).await;
    let ws = workspace_copy();
    // The user opens the workspace first: agents may only open known ones.
    let user = Client::connect(&socket).await.unwrap();
    user.initialize(ClientInfo::new("dispatch", ClientKind::Cli, "0"))
        .await
        .unwrap();
    open(&user, ws.path()).await;
    drop(user);
    let mcp = Client::connect(&socket).await.unwrap();
    mcp.initialize(ClientInfo::new("claude", ClientKind::Mcp, "0"))
        .await
        .unwrap();
    open(&mcp, ws.path()).await;
    // A write from MCP waits for approval, as a job that outlives the
    // connection.
    mcp.invoke_detached("request.create", json!({ "name": "From MCP" }))
        .await
        .unwrap();
    drop(mcp);

    let cli = Client::connect(&socket).await.unwrap();
    cli.initialize(ClientInfo::new("cli", ClientKind::Cli, "0"))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    let idle = loop {
        let idle = cli.shutdown_if_idle().await.unwrap();
        if idle.busy.iter().any(|b| b == "1 pending approval")
            || tokio::time::Instant::now() > deadline
        {
            break idle;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(!idle.shutdown);
    assert!(
        idle.busy.contains(&"1 pending approval".to_owned()),
        "{:?}",
        idle.busy
    );
    assert!(
        idle.busy.contains(&"1 running job".to_owned()),
        "{:?}",
        idle.busy
    );
    cli.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// A replaceable daemon exits by itself once its executable changes on
/// disk and nobody uses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replaceable_daemon_exits_after_its_executable_changes() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("dispatch");
    fs::write(&exe, b"v1").unwrap();
    let path = exe.clone();
    let daemon = Daemon::start_with(move |c| {
        c.replaceable = true;
        c.exe = Some(path);
        c.exe_poll = Duration::from_millis(50);
    })
    .await;
    let (client, _) = daemon.client().await;
    // An upgrade replaces the binary while a client is connected.
    fs::remove_file(&exe).unwrap();
    fs::write(&exe, b"version two").unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!daemon.task.is_finished(), "a connected client keeps it");
    drop(client);
    let socket = daemon.socket.clone();
    daemon.stopped().await.unwrap();
    assert!(!socket.exists());
}

/// A daemon that isn't replaceable ignores changes to its executable.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn manual_daemon_ignores_executable_changes() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("dispatch");
    fs::write(&exe, b"v1").unwrap();
    let path = exe.clone();
    let daemon = Daemon::start_with(move |c| {
        c.exe = Some(path);
        c.exe_poll = Duration::from_millis(50);
    })
    .await;
    fs::remove_file(&exe).unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!daemon.task.is_finished());
    let (client, _) = daemon.client().await;
    client.shutdown().await.unwrap();
    daemon.stopped().await.unwrap();
}

/// A daemon that is slow to wind down after `shutdown_if_idle` (its socket
/// is gone, its lock still held) is still replaced: the new daemon waits for
/// the lock instead of failing with `AlreadyRunning`. The old daemon holds
/// its lock until the test removes its exit gate, after the replacement
/// started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_shutdown_is_waited_out_by_the_replacement() {
    use dispatcher_protocol::{BuildInfo, Outcome, replace_if_outdated};
    use std::sync::{Arc, Mutex};

    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("dispatch");
    fs::write(&exe, b"v1").unwrap();
    let gate = dir.path().join("exit-gate");
    fs::write(&gate, b"").unwrap();
    let path = exe.clone();
    let exit_gate = gate.clone();
    let old = Daemon::start_with(move |c| {
        c.replaceable = true;
        c.exe = Some(path);
        c.exit_gate = Some(exit_gate);
    })
    .await;
    let client = Client::connect(&old.socket).await.unwrap();
    let init = client
        .initialize(ClientInfo::new("cli", ClientKind::Cli, "0"))
        .await
        .unwrap();

    let socket = old.socket.clone();
    let replacement: Arc<Mutex<Option<JoinHandle<_>>>> = Arc::default();
    let spawned = Arc::new(tokio::sync::Notify::new());
    let local = BuildInfo {
        version: init.server.version.clone(),
        build_id: "newer-build".into(),
        exe: Some(exe.clone()),
        exe_fingerprint: None,
    };
    let replace = replace_if_outdated(
        client,
        init,
        &socket,
        &local,
        ClientInfo::new("cli", ClientKind::Cli, "0"),
        || {
            // Started while the old daemon still holds the lock. Its socket
            // file may still be there (it stops listening first, and a
            // refused connection counts as released).
            assert!(dispatcher_daemon::lock_holder(&socket).is_some());
            *replacement.lock().unwrap() =
                Some(spawn_daemon(config(&socket, |c| c.replaceable = true)));
            spawned.notify_one();
            Ok(())
        },
        Duration::from_secs(15),
    );
    let release = async {
        spawned.notified().await;
        // Give the replacement a moment to reach the held lock; it must
        // still be waiting (not failed), and the old lock still held.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let finished = replacement.lock().unwrap().as_ref().unwrap().is_finished();
        assert!(!finished, "the replacement waits for the lock");
        assert!(dispatcher_daemon::lock_holder(&socket).is_some());
        fs::remove_file(&gate).unwrap();
    };
    let (checked, ()) = tokio::join!(replace, release);
    let checked = checked.unwrap();
    assert!(
        matches!(checked.outcome, Outcome::Restarted { .. }),
        "{:?}",
        checked.outcome
    );
    assert_ne!(checked.init.server.pid, 0);
    old.stopped().await.unwrap();

    checked.client.shutdown().await.unwrap();
    let replacement = replacement.lock().unwrap().take().unwrap();
    tokio::time::timeout(Duration::from_secs(10), replacement)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// A daemon starting while another holds the lock and has stopped
/// listening, but not yet removed its socket file, waits for the lock
/// rather than failing: a client that saw the connection refused may start
/// the replacement in that moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_socket_nobody_listens_on_does_not_refuse_the_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    // The exiting daemon: it holds the lock, and its socket file is still
    // there with nobody listening.
    let held = fs::File::create(dispatcher_daemon::lock_path(&socket)).unwrap();
    held.try_lock().unwrap();
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let replacement = spawn_daemon(config(&socket, |_| {}));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!replacement.is_finished(), "it waits for the lock");
    // The exiting daemon removes its socket, then lets go of the lock.
    fs::remove_file(&socket).unwrap();
    drop(held);
    wait_ready(&socket).await;
    let client = Client::connect(&socket).await.unwrap();
    client
        .initialize(ClientInfo::new("t", ClientKind::Cli, "0"))
        .await
        .unwrap();
    client.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), replacement)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// With nobody to answer, an agent's prompt is denied within seconds and
/// says what to do; once a window is connected, "Allow for session" covers
/// one host, environment and method class only.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_responder_fails_fast_and_session_grants_are_scoped() {
    use dispatcher_core::action::{ErrorCode, InteractivePolicy};
    use dispatcher_host::ApprovalMode;
    use dispatcher_protocol::ClientError;

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    // Loopback is allowed by default; ask for it so the sends can fail fast
    // on a closed local port instead of reaching the network.
    let policy = InteractivePolicy::from_toml(
        "[[rule]]\nid = \"local\"\nhost = \"loopback\"\ndecision = \"ask\"\n",
    )
    .unwrap();
    let host = Host::builder()
        .memory_secrets()
        .with_handle(tokio::runtime::Handle::current())
        .policy(policy)
        .approvals(ApprovalMode::Interactive)
        .no_responder_timeout(Duration::from_millis(300))
        .build()
        .unwrap();
    let task = tokio::spawn(run(config(&socket, |_| {}), host));
    wait_ready(&socket).await;

    let mcp = Client::connect(&socket).await.unwrap();
    mcp.initialize(ClientInfo::new("claude", ClientKind::Mcp, "0"))
        .await
        .unwrap();
    let send = |method: &str, url: &str| json!({ "request": { "method": method, "url": url } });
    let denied_code = |e: &ClientError| match e {
        ClientError::Action(a) => Some(a.code),
        _ => None,
    };

    // Nobody connected: denied after the short wait, with what to do.
    let started = tokio::time::Instant::now();
    let err = mcp
        .invoke("request.send", send("GET", "http://127.0.0.1:1/x"))
        .await
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(denied_code(&err), Some(ErrorCode::Denied), "{err}");
    let text = err.to_string();
    assert!(text.contains("to 127.0.0.1: GET /x"), "{text}");
    assert!(text.contains("dispatch approvals watch"), "{text}");
    // No hint for the agent on how to loosen the policy.
    assert!(!text.contains("rules add"), "{text}");

    // A window connects and answers.
    let ui = Client::connect(&socket).await.unwrap();
    ui.initialize(ClientInfo::new("app", ClientKind::Ui, "0"))
        .await
        .unwrap();
    let mut events = ui.events();
    ui.subscribe_events(None).await.unwrap();

    async fn next_approval(events: &mut Events) -> (String, Option<String>, String) {
        let mut seen = Vec::new();
        assert!(
            wait_for(events, EVENT_TIMEOUT, &mut seen, |e| matches!(
                e,
                Event::ApprovalRequested { .. }
            ))
            .await,
            "no approval_requested: {seen:?}"
        );
        let Some(Event::ApprovalRequested {
            approval_id,
            grant_scope,
            summary,
            ..
        }) = seen.pop()
        else {
            unreachable!()
        };
        (approval_id, grant_scope, summary)
    }

    let mcp = std::sync::Arc::new(mcp);
    let call = |method: &'static str, url: &'static str| {
        let mcp = std::sync::Arc::clone(&mcp);
        tokio::spawn(async move { mcp.invoke("request.send", send(method, url)).await })
    };
    let pending = call("GET", "http://127.0.0.1:1/a");
    let (id, scope, summary) = next_approval(&mut events).await;
    assert_eq!(
        scope.as_deref(),
        Some("read requests to 127.0.0.1 (no environment)")
    );
    assert!(summary.contains("Asked by user:local"), "{summary}");
    ui.invoke(
        "approval.respond",
        json!({ "approval_id": id, "decision": "allow_session" }),
    )
    .await
    .unwrap();
    // Allowed: the send itself fails on the closed port.
    let err = pending.await.unwrap().unwrap_err();
    assert_ne!(denied_code(&err), Some(ErrorCode::Denied), "{err}");

    // Another read to the same host: no prompt.
    let result = tokio::time::timeout(Duration::from_secs(5), call("GET", "http://127.0.0.1:1/b"))
        .await
        .expect("a granted read doesn't wait")
        .unwrap();
    assert_ne!(denied_code(&result.unwrap_err()), Some(ErrorCode::Denied));

    // A write to the same host, and a read to another host, ask again.
    for (method, url, shown) in [
        ("POST", "http://127.0.0.1:1/c", "to 127.0.0.1: POST /c"),
        ("GET", "http://localhost:1/d", "to localhost: GET /d"),
    ] {
        let pending = call(method, url);
        let (id, _, summary) = next_approval(&mut events).await;
        assert!(summary.contains(shown), "{summary}");
        ui.invoke(
            "approval.respond",
            json!({ "approval_id": id, "decision": "deny" }),
        )
        .await
        .unwrap();
        let err = pending.await.unwrap().unwrap_err();
        assert_eq!(denied_code(&err), Some(ErrorCode::Denied), "{err}");
    }
    let grants = ui.invoke("approval.grants", json!({})).await.unwrap();
    assert_eq!(grants["grants"].as_array().unwrap().len(), 1);

    ui.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
