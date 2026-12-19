//! End-to-end tests: a real `Registry` with test actions, served on a real
//! Unix socket in a temp dir, driven by `Client` and by raw JSON lines.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use dispatcher_core::action::ActionContextExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dispatcher_core::action::{
    Action, ActionContext, ActionError, Caller, CancellationToken, ErrorCode, Invocation, JobId,
    JobState, Registry,
};
use dispatcher_core::events::Event;
use dispatcher_protocol::wire::{self, error_codes, methods};
use dispatcher_protocol::{
    Backend, BuildInfo, BusyProbe, Client, ClientConfig, ClientError, ClientInfo, ClientKind,
    DISPATCHER, EventStream, Freshness, Outcome, PROTOCOL_VERSION, RegistryBackend, ServerConfig,
    ServerInfo, event_stream, replace_if_outdated, serve_with_config,
};
use futures::StreamExt;
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

const TIMEOUT: Duration = Duration::from_secs(5);

// ---- test actions -------------------------------------------------------

#[derive(Serialize, Deserialize, JsonSchema)]
struct Text {
    text: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct NoInput {}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Millis {
    ms: u64,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Count {
    count: u32,
}

struct Echo;
impl Action for Echo {
    const ID: &'static str = "test.echo";
    const TITLE: &'static str = "Echo";
    const DESCRIPTION: &'static str = "Returns its input.";
    const SIDE_EFFECT: dispatcher_core::action::SideEffect =
        dispatcher_core::action::SideEffect::Read;
    type Input = Text;
    type Output = Text;
    fn run(
        &self,
        _cx: ActionContext,
        input: Text,
    ) -> BoxFuture<'static, Result<Text, ActionError>> {
        async move { Ok(input) }.boxed()
    }
}

struct WhoAmI;
impl Action for WhoAmI {
    const ID: &'static str = "test.whoami";
    const TITLE: &'static str = "Who am I";
    const DESCRIPTION: &'static str = "Returns the caller.";
    const SIDE_EFFECT: dispatcher_core::action::SideEffect =
        dispatcher_core::action::SideEffect::Read;
    type Input = NoInput;
    type Output = Value;
    fn run(
        &self,
        cx: ActionContext,
        _input: NoInput,
    ) -> BoxFuture<'static, Result<Value, ActionError>> {
        let caller = serde_json::to_value(cx.caller()).unwrap_or_default();
        async move { Ok(caller) }.boxed()
    }
}

struct Fail;
impl Action for Fail {
    const ID: &'static str = "test.fail";
    const TITLE: &'static str = "Fail";
    const DESCRIPTION: &'static str = "Always fails.";
    const SIDE_EFFECT: dispatcher_core::action::SideEffect =
        dispatcher_core::action::SideEffect::Read;
    type Input = NoInput;
    type Output = NoInput;
    fn run(
        &self,
        _cx: ActionContext,
        _input: NoInput,
    ) -> BoxFuture<'static, Result<NoInput, ActionError>> {
        async move { Err(ActionError::failed("nope").with_details(json!({"why": "test"}))) }.boxed()
    }
}

struct Sleep;
impl Action for Sleep {
    const ID: &'static str = "test.sleep";
    const TITLE: &'static str = "Sleep";
    const DESCRIPTION: &'static str = "Sleeps, then returns.";
    const SIDE_EFFECT: dispatcher_core::action::SideEffect =
        dispatcher_core::action::SideEffect::Read;
    type Input = Millis;
    type Output = Millis;
    fn run(
        &self,
        _cx: ActionContext,
        input: Millis,
    ) -> BoxFuture<'static, Result<Millis, ActionError>> {
        async move {
            tokio::time::sleep(Duration::from_millis(input.ms)).await;
            Ok(input)
        }
        .boxed()
    }
}

/// Never finishes on its own.
struct Wait;
impl Action for Wait {
    const ID: &'static str = "test.wait";
    const TITLE: &'static str = "Wait";
    const DESCRIPTION: &'static str = "Waits until cancelled.";
    const SIDE_EFFECT: dispatcher_core::action::SideEffect =
        dispatcher_core::action::SideEffect::Read;
    type Input = NoInput;
    type Output = NoInput;
    fn run(
        &self,
        _cx: ActionContext,
        _input: NoInput,
    ) -> BoxFuture<'static, Result<NoInput, ActionError>> {
        futures::future::pending().boxed()
    }
}

/// Emits `count` `RequestChanged` events.
struct Emit;
impl Action for Emit {
    const ID: &'static str = "test.emit";
    const TITLE: &'static str = "Emit";
    const DESCRIPTION: &'static str = "Emits events.";
    const SIDE_EFFECT: dispatcher_core::action::SideEffect =
        dispatcher_core::action::SideEffect::Read;
    type Input = Count;
    type Output = Count;
    fn run(
        &self,
        cx: ActionContext,
        input: Count,
    ) -> BoxFuture<'static, Result<Count, ActionError>> {
        for i in 0..input.count {
            cx.events().emit(Event::RequestChanged {
                workspace_id: "w".into(),
                id: format!("r{i}"),
            });
        }
        async move { Ok(input) }.boxed()
    }
}

fn registry() -> Arc<Registry> {
    let mut builder = Registry::builder();
    builder.register(Echo).unwrap();
    builder.register(WhoAmI).unwrap();
    builder.register(Fail).unwrap();
    builder.register(Sleep).unwrap();
    builder.register(Wait).unwrap();
    builder.register(Emit).unwrap();
    builder.build()
}

// ---- harness ------------------------------------------------------------

struct Harness {
    _dir: tempfile::TempDir,
    path: PathBuf,
    registry: Arc<Registry>,
    shutdown: CancellationToken,
    server: JoinHandle<std::io::Result<()>>,
}

async fn start() -> Harness {
    start_with(ServerConfig::new(&DISPATCHER), |b| Arc::new(b)).await
}

async fn start_with(
    config: ServerConfig,
    wrap: impl FnOnce(RegistryBackend) -> Arc<dyn Backend>,
) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = registry();
    let backend = wrap(RegistryBackend::tokio(Arc::clone(&registry)));
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(serve_with_config(
        listener,
        backend,
        shutdown.clone(),
        config,
    ));
    Harness {
        _dir: dir,
        path,
        registry,
        shutdown,
        server,
    }
}

impl Harness {
    async fn client(&self, name: &str, kind: ClientKind) -> Client {
        let client = Client::connect(&self.path).await.unwrap();
        client
            .initialize(ClientInfo::new(name, kind, "0.0.0"))
            .await
            .unwrap();
        client
    }

    async fn raw(&self) -> Raw {
        let (read, write) = UnixStream::connect(&self.path).await.unwrap().into_split();
        Raw {
            read: BufReader::new(read),
            write,
        }
    }
}

/// A connection driven with hand-written JSON lines.
struct Raw {
    read: BufReader<OwnedReadHalf>,
    write: OwnedWriteHalf,
}

impl Raw {
    async fn send(&mut self, msg: Value) {
        self.send_bytes(&serde_json::to_vec(&msg).unwrap()).await;
    }

    async fn send_bytes(&mut self, bytes: &[u8]) {
        self.write.write_all(bytes).await.unwrap();
        self.write.write_all(b"\n").await.unwrap();
    }

    async fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = tokio::time::timeout(TIMEOUT, self.read.read_line(&mut line))
            .await
            .expect("timed out waiting for a message")
            .unwrap();
        assert!(n > 0, "connection closed");
        serde_json::from_str(&line).unwrap()
    }

    async fn initialize(&mut self, kind: &str) -> Value {
        self.send(wire::request(
            &json!(0),
            methods::INITIALIZE,
            json!({"protocol_version": PROTOCOL_VERSION, "client": {"name": "raw", "kind": kind}}),
        ))
        .await;
        self.recv().await
    }
}

async fn within<T>(fut: impl Future<Output = T>) -> T {
    tokio::time::timeout(TIMEOUT, fut).await.expect("timed out")
}

/// Waits for an event matching `pred` on a registry-side subscription.
async fn wait_for(rx: &mut broadcast::Receiver<Event>, pred: impl Fn(&Event) -> bool) -> Event {
    within(async {
        loop {
            let event = rx.recv().await.unwrap();
            if pred(&event) {
                return event;
            }
        }
    })
    .await
}

async fn wait_finished(client: &Client, id: &JobId) -> JobState {
    within(async {
        loop {
            let job = client.job(id).await.unwrap().expect("job exists");
            if job.state.is_finished() {
                return job.state;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

// ---- tests --------------------------------------------------------------

#[tokio::test]
async fn initialize_derives_the_caller() {
    let h = start().await;
    let client = Client::connect(&h.path).await.unwrap();
    let init = client
        .initialize(ClientInfo::new("term-1", ClientKind::Cli, "1.2.3"))
        .await
        .unwrap();
    assert_eq!(init.protocol_version, PROTOCOL_VERSION);
    assert_eq!(init.server.pid, std::process::id());
    assert!(init.capabilities.events && init.capabilities.detach);
    let cli = Caller::Cli {
        client: "term-1".into(),
    };
    assert_eq!(init.caller, cli);
    assert_eq!(client.caller(), Some(cli.clone()));

    // The action sees the connection's caller.
    let who = client.invoke("test.whoami", json!({})).await.unwrap();
    assert_eq!(who, serde_json::to_value(&cli).unwrap());

    // A second initialize can't change it.
    let again = client
        .initialize(ClientInfo::new("app", ClientKind::Ui, "1"))
        .await
        .unwrap_err();
    assert!(
        matches!(&again, ClientError::Rpc(e) if e.code == error_codes::ALREADY_INITIALIZED),
        "{again:?}"
    );
    let who = client.invoke("test.whoami", json!({})).await.unwrap();
    assert_eq!(who, serde_json::to_value(&cli).unwrap());

    // An MCP connection is an MCP caller, so the M1 policy denies it.
    let mcp = h.client("claude", ClientKind::Mcp).await;
    let err = mcp
        .invoke("test.echo", json!({"text": "x"}))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ClientError::Action(e) if e.code == ErrorCode::Denied),
        "{err:?}"
    );
}

#[tokio::test]
async fn requests_before_initialize_are_rejected() {
    let h = start().await;
    let mut raw = h.raw().await;
    raw.send(wire::request(&json!(1), methods::ACTIONS_LIST, json!({})))
        .await;
    let reply = raw.recv().await;
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["error"]["code"], error_codes::NOT_INITIALIZED);
}

#[tokio::test]
async fn version_mismatch_is_rejected() {
    let h = start().await;
    let mut raw = h.raw().await;
    raw.send(wire::request(
        &json!("init"),
        methods::INITIALIZE,
        json!({"protocol_version": PROTOCOL_VERSION + 1, "client": {"name": "new", "kind": "cli"}}),
    ))
    .await;
    let reply = raw.recv().await;
    assert_eq!(reply["id"], "init");
    assert_eq!(reply["error"]["code"], error_codes::VERSION_MISMATCH);
    assert_eq!(
        reply["error"]["data"]["supported"],
        json!([PROTOCOL_VERSION])
    );

    // The connection stays uninitialized; the right version still works.
    let reply = raw.initialize("cli").await;
    assert_eq!(reply["result"]["protocol_version"], PROTOCOL_VERSION);
}

#[tokio::test]
async fn list_and_invoke() {
    let h = start().await;
    let client = h.client("t", ClientKind::Cli).await;
    let ids: Vec<_> = client
        .actions()
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.id.to_string())
        .collect();
    assert!(ids.contains(&"test.echo".to_owned()), "{ids:?}");

    let out = client
        .invoke("test.echo", json!({"text": "hi"}))
        .await
        .unwrap();
    assert_eq!(out, json!({"text": "hi"}));

    let err = client.invoke("test.fail", json!({})).await.unwrap_err();
    let ClientError::Action(err) = err else {
        panic!("expected an action error, got {err:?}");
    };
    assert_eq!(err.code, ErrorCode::Failed);
    assert_eq!(err.message, "nope");
    assert_eq!(err.details, Some(json!({"why": "test"})));

    let err = client.invoke("test.echo", json!({})).await.unwrap_err();
    assert!(
        matches!(&err, ClientError::Action(e) if e.code == ErrorCode::InvalidInput),
        "{err:?}"
    );
    let err = client.invoke("no.such", json!({})).await.unwrap_err();
    assert!(
        matches!(&err, ClientError::Action(e) if e.code == ErrorCode::NotFound),
        "{err:?}"
    );

    // The raw error: code -32000, data = ActionError.
    let mut raw = h.raw().await;
    raw.initialize("cli").await;
    raw.send(wire::request(
        &json!(7),
        methods::ACTIONS_INVOKE,
        json!({"action": "test.fail"}),
    ))
    .await;
    let reply = raw.recv().await;
    assert_eq!(reply["error"]["code"], error_codes::ACTION_ERROR);
    assert_eq!(
        reply["error"]["data"],
        json!({"code": "failed", "message": "nope", "details": {"why": "test"}})
    );
}

#[tokio::test]
async fn detached_job_runs_to_completion() {
    let h = start().await;
    let client = h.client("t", ClientKind::Cli).await;
    let id = client
        .invoke_detached("test.sleep", json!({"ms": 30}))
        .await
        .unwrap();
    assert!(client.jobs().await.unwrap().iter().any(|j| j.id == id));
    let state = wait_finished(&client, &id).await;
    assert_eq!(state, JobState::Succeeded(json!({"ms": 30})));
    let job = client.job(&id).await.unwrap().unwrap();
    assert_eq!(job.action, "test.sleep");
    assert_eq!(job.caller, Caller::Cli { client: "t".into() });
    assert!(job.finished_ms.is_some());

    assert_eq!(client.job(&JobId::from_string("nope")).await.unwrap(), None);
}

#[tokio::test]
async fn cancel_job_and_cancel_request() {
    let h = start().await;
    let client = h.client("t", ClientKind::Cli).await;

    let id = client
        .invoke_detached("test.wait", json!({}))
        .await
        .unwrap();
    // Wait until it runs, then cancel it.
    within(async {
        while !matches!(
            client.job(&id).await.unwrap().map(|j| j.state),
            Some(JobState::Running)
        ) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(client.cancel_job(&id).await.unwrap());
    assert_eq!(wait_finished(&client, &id).await, JobState::Cancelled);
    assert!(!client.cancel_job(&id).await.unwrap(), "already finished");

    // Through the Backend trait, an Invocation's token cancels the remote
    // call ($/cancelRequest).
    let mut events = h.registry.events().subscribe();
    let token = CancellationToken::new();
    let invocation = Invocation::new(
        "test.wait",
        json!({}),
        Caller::Ui {
            client: "ignored".into(),
        },
    )
    .with_cancel(token.clone());
    let call = windlass_protocol::Backend::invoke(&client, invocation);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        token.cancel();
    });
    let err = within(call).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);
    // The daemon side was cancelled too, as the connection's caller.
    let failed = wait_for(
        &mut events,
        |e| matches!(e, Event::ActionFailed { id, .. } if id == "test.wait"),
    )
    .await;
    let Event::ActionFailed { invocation_id, .. } = &failed else {
        unreachable!()
    };
    assert!(invocation_id.is_some());
    assert_eq!(
        failed,
        Event::ActionFailed {
            id: "test.wait".into(),
            caller: Caller::Cli { client: "t".into() },
            code: ErrorCode::Cancelled,
            invocation_id: *invocation_id,
        }
    );
}

#[tokio::test]
async fn events_are_pushed_and_filtered() {
    let h = start().await;
    let client = h.client("t", ClientKind::Ui).await;
    let mut events = client.events();
    client
        .subscribe_events(Some(vec!["request_changed".into()]))
        .await
        .unwrap();
    client
        .invoke("test.emit", json!({"count": 3}))
        .await
        .unwrap();
    for i in 0..3 {
        let event = within(events.next()).await.unwrap();
        assert_eq!(
            event,
            Event::RequestChanged {
                workspace_id: "w".into(),
                id: format!("r{i}")
            }
        );
    }

    // Without a filter, action_completed arrives too.
    client.subscribe_events(None).await.unwrap();
    client
        .invoke("test.echo", json!({"text": "x"}))
        .await
        .unwrap();
    let event = within(events.next()).await.unwrap();
    assert!(
        matches!(&event, Event::ActionCompleted { id, .. } if id == "test.echo"),
        "{event:?}"
    );

    // After unsubscribing nothing more is delivered.
    client.unsubscribe_events().await.unwrap();
    client
        .invoke("test.emit", json!({"count": 1}))
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), events.next())
            .await
            .is_err()
    );
}

/// A backend whose event bus is tiny, to make a slow subscriber lag.
struct TinyBus {
    inner: RegistryBackend,
    tx: broadcast::Sender<Event>,
}

impl windlass_protocol::Backend for TinyBus {
    type Event = dispatcher_core::events::Event;

    fn specs(
        &self,
    ) -> BoxFuture<'static, Result<Vec<dispatcher_core::action::ActionSpec>, ActionError>> {
        self.inner.specs()
    }
    fn invoke(&self, i: Invocation) -> BoxFuture<'static, Result<Value, ActionError>> {
        self.inner.invoke(i)
    }
    fn spawn_job(&self, i: Invocation) -> BoxFuture<'static, Result<JobId, ActionError>> {
        self.inner.spawn_job(i)
    }
    fn jobs(&self) -> BoxFuture<'static, Result<Vec<dispatcher_core::action::Job>, ActionError>> {
        self.inner.jobs()
    }
    fn job(
        &self,
        id: JobId,
    ) -> BoxFuture<'static, Result<Option<dispatcher_core::action::Job>, ActionError>> {
        self.inner.job(id)
    }
    fn cancel_job(&self, id: JobId) -> BoxFuture<'static, Result<bool, ActionError>> {
        self.inner.cancel_job(id)
    }
    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream, ActionError>> {
        futures::future::ready(Ok(event_stream(self.tx.subscribe()))).boxed()
    }
}

#[tokio::test]
async fn slow_subscriber_gets_lagged_notice() {
    let (tx, _) = broadcast::channel(4);
    let bus = tx.clone();
    let config = ServerConfig {
        write_queue: 1,
        ..ServerConfig::new(&DISPATCHER)
    };
    let h = start_with(config, move |inner| Arc::new(TinyBus { inner, tx })).await;
    let mut raw = h.raw().await;
    raw.initialize("ui").await;
    raw.send(wire::request(
        &json!(1),
        methods::EVENTS_SUBSCRIBE,
        json!({}),
    ))
    .await;
    assert_eq!(raw.recv().await["result"], json!({}));

    // Flood the bus without reading.
    for i in 0..20_000 {
        bus.send(Event::RequestChanged {
            workspace_id: "w".into(),
            id: format!("r{i}"),
        })
        .ok();
        if i % 1000 == 0 {
            tokio::task::yield_now().await;
        }
    }
    let lagged = within(async {
        loop {
            let msg = raw.recv().await;
            if msg["method"] == "events.lagged" {
                return msg;
            }
        }
    })
    .await;
    assert!(lagged["params"]["missed"].as_u64().unwrap() > 0);

    // The connection is still alive.
    raw.send(wire::request(&json!(2), methods::DAEMON_STATUS, json!({})))
        .await;
    let status = within(async {
        loop {
            let msg = raw.recv().await;
            if msg["id"] == 2 {
                return msg;
            }
        }
    })
    .await;
    assert_eq!(status["result"]["clients"], 1);
}

#[tokio::test]
async fn responses_come_back_out_of_order() {
    let h = start().await;
    let mut raw = h.raw().await;
    raw.initialize("cli").await;
    raw.send(wire::request(
        &json!(1),
        methods::ACTIONS_INVOKE,
        json!({"action": "test.sleep", "input": {"ms": 300}}),
    ))
    .await;
    raw.send(wire::request(
        &json!("two"),
        methods::ACTIONS_INVOKE,
        json!({"action": "test.echo", "input": {"text": "fast"}}),
    ))
    .await;
    let first = raw.recv().await;
    assert_eq!(first["id"], "two");
    assert_eq!(first["result"], json!({"text": "fast"}));
    let second = raw.recv().await;
    assert_eq!(second["id"], 1);
    assert_eq!(second["result"], json!({"ms": 300}));

    // The same through one shared Client, from concurrent tasks.
    let client = h.client("t", ClientKind::Cli).await;
    let slow = {
        let c = client.clone();
        tokio::spawn(async move { c.invoke("test.sleep", json!({"ms": 300})).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    let fast = client
        .invoke("test.echo", json!({"text": "f"}))
        .await
        .unwrap();
    assert_eq!(fast, json!({"text": "f"}));
    assert!(
        !slow.is_finished(),
        "the fast call didn't wait for the slow one"
    );
    assert_eq!(slow.await.unwrap().unwrap(), json!({"ms": 300}));
}

#[tokio::test]
async fn disconnect_cancels_inflight_but_not_jobs() {
    let h = start().await;
    let mut events = h.registry.events().subscribe();
    let mut raw = h.raw().await;
    raw.initialize("cli").await;
    raw.send(wire::request(
        &json!(1),
        methods::ACTIONS_INVOKE,
        json!({"action": "test.sleep", "input": {"ms": 200}, "detach": true}),
    ))
    .await;
    let job_id: JobId =
        serde_json::from_value(raw.recv().await["result"]["job_id"].clone()).unwrap();
    raw.send(wire::request(
        &json!(2),
        methods::ACTIONS_INVOKE,
        json!({"action": "test.wait"}),
    ))
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(raw);

    let failed = wait_for(
        &mut events,
        |e| matches!(e, Event::ActionFailed { id, .. } if id == "test.wait"),
    )
    .await;
    assert!(
        matches!(
            failed,
            Event::ActionFailed {
                code: ErrorCode::Cancelled,
                ..
            }
        ),
        "{failed:?}"
    );
    // The detached job outlives the connection.
    wait_for(
        &mut events,
        |e| matches!(e, Event::JobFinished { job_id: finished, .. } if *finished == job_id),
    )
    .await;
    let job = h.registry.job_manager().job(&job_id).unwrap();
    assert_eq!(job.state, JobState::Succeeded(json!({"ms": 200})));
}

#[tokio::test]
async fn oversized_messages_are_rejected() {
    let config = ServerConfig {
        max_message_bytes: 1024,
        ..ServerConfig::new(&DISPATCHER)
    };
    let h = start_with(config, |b| Arc::new(b)).await;
    let mut raw = h.raw().await;
    raw.initialize("cli").await;
    let big = json!({"jsonrpc": "2.0", "id": 9, "method": "actions.invoke",
        "params": {"action": "test.echo", "input": {"text": "x".repeat(4096)}}});
    raw.send(big).await;
    let reply = raw.recv().await;
    assert_eq!(reply["id"], Value::Null);
    assert_eq!(reply["error"]["code"], error_codes::MESSAGE_TOO_LARGE);
    assert_eq!(reply["error"]["data"]["max_bytes"], 1024);

    // The connection resynchronizes on the next line.
    raw.send(wire::request(
        &json!(10),
        methods::ACTIONS_INVOKE,
        json!({"action": "test.echo", "input": {"text": "ok"}}),
    ))
    .await;
    assert_eq!(raw.recv().await["result"], json!({"text": "ok"}));

    // A response that would be too large becomes an error for its id.
    raw.send(wire::request(&json!(11), methods::ACTIONS_LIST, json!({})))
        .await;
    let reply = raw.recv().await;
    assert_eq!(reply["id"], 11);
    assert_eq!(reply["error"]["code"], error_codes::MESSAGE_TOO_LARGE);

    // The client refuses to send oversized messages itself.
    let client = Client::connect_with(
        &h.path,
        ClientConfig {
            max_message_bytes: 1024,
        },
    )
    .await
    .unwrap();
    let err = client
        .invoke("test.echo", json!({"text": "x".repeat(4096)}))
        .await
        .unwrap_err();
    assert!(matches!(err, ClientError::TooLarge { .. }), "{err:?}");
}

#[tokio::test]
async fn two_clients_at_once() {
    let h = start().await;
    let cli = h.client("term", ClientKind::Cli).await;
    let ui = h.client("window-1", ClientKind::Ui).await;
    let mut ui_events = ui.events();
    ui.subscribe_events(Some(vec!["action_completed".into()]))
        .await
        .unwrap();

    let (a, b) = tokio::join!(
        cli.invoke("test.whoami", json!({})),
        ui.invoke("test.whoami", json!({}))
    );
    assert_eq!(a.unwrap(), json!({"kind": "cli", "client": "term"}));
    assert_eq!(b.unwrap(), json!({"kind": "ui", "client": "window-1"}));

    // The UI sees what the CLI did.
    cli.invoke("test.echo", json!({"text": "x"})).await.unwrap();
    let seen = within(async {
        loop {
            if let Some(Event::ActionCompleted { id, caller, .. }) = ui_events.next().await
                && id == "test.echo"
            {
                return caller;
            }
        }
    })
    .await;
    assert_eq!(
        seen,
        Caller::Cli {
            client: "term".into()
        }
    );
    assert_eq!(cli.status().await.unwrap().clients, 2);
}

/// The same code runs against the in-process and the remote backend.
async fn exercise(backend: &dyn Backend) -> (Value, JobState) {
    let caller = Caller::Cli { client: "t".into() };
    let mut events = backend.subscribe().await.unwrap();
    let specs = backend.specs().await.unwrap();
    assert!(specs.iter().any(|s| s.id.as_str() == "test.echo"));
    let out = backend
        .invoke(Invocation::new(
            "test.echo",
            json!({"text": "same"}),
            caller.clone(),
        ))
        .await
        .unwrap();
    let id = backend
        .spawn_job(Invocation::new("test.sleep", json!({"ms": 5}), caller))
        .await
        .unwrap();
    within(async {
        while let Some(item) = events.next().await {
            if let Ok(Event::JobFinished { job_id, .. }) = item
                && job_id == id
            {
                return;
            }
        }
    })
    .await;
    let state = backend.job(id).await.unwrap().unwrap().state;
    (out, state)
}

#[tokio::test]
async fn backend_is_interchangeable() {
    let h = start().await;
    let local = RegistryBackend::tokio(Arc::clone(&h.registry));
    let remote = h.client("t", ClientKind::Cli).await;
    let a = exercise(&local).await;
    let b = exercise(&remote).await;
    assert_eq!(a, b);
    assert_eq!(a.0, json!({"text": "same"}));
}

#[tokio::test]
async fn status_and_shutdown() {
    let h = start().await;
    let client = h.client("t", ClientKind::Cli).await;
    let status = client.status().await.unwrap();
    assert_eq!(status.clients, 1);
    assert_eq!(status.jobs_running, 0);
    assert_eq!(status.open_workspaces, None, "no Workspaces service here");
    assert_eq!(status.server.pid, std::process::id());

    client.shutdown().await.unwrap();
    within(h.server).await.unwrap().unwrap();
    assert!(h.shutdown.is_cancelled());
    // The connection is closed afterwards.
    let err = client.status().await.unwrap_err();
    assert!(
        matches!(err, ClientError::Closed | ClientError::Lost),
        "{err:?}"
    );
}

#[tokio::test]
async fn connect_or_spawn_retries_until_the_daemon_is_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("late.sock");
    let spawn_path = path.clone();
    let spawned = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&spawned);
    let client = dispatcher_protocol::connect_or_spawn(&path, move || {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        // "Start the daemon" a little later, in the background.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let listener = UnixListener::bind(&spawn_path).unwrap();
            let backend = Arc::new(RegistryBackend::tokio(registry()));
            dispatcher_protocol::serve(listener, backend, CancellationToken::new()).await
        });
        Ok(())
    })
    .await
    .unwrap();
    assert!(spawned.load(std::sync::atomic::Ordering::SeqCst));
    client
        .initialize(ClientInfo::new("t", ClientKind::Cli, "0"))
        .await
        .unwrap();

    // Nothing comes up: the helper gives up after its budget.
    let missing = dir.path().join("never.sock");
    let err =
        dispatcher_protocol::connect_or_spawn_with(&missing, || Ok(()), Duration::from_millis(100))
            .await
            .unwrap_err();
    assert!(matches!(err, ClientError::Connect { .. }), "{err:?}");
}

// ---- upgrades -----------------------------------------------------------

fn build_config(version: &str, build_id: Option<&str>) -> ServerConfig {
    ServerConfig {
        server_version: version.into(),
        build_id: build_id.map(str::to_owned),
        exe: None,
        ..ServerConfig::new(&DISPATCHER)
    }
}

fn local_build(version: &str, build_id: &str) -> BuildInfo {
    BuildInfo {
        version: version.into(),
        build_id: build_id.into(),
        exe: None,
        exe_fingerprint: None,
    }
}

#[tokio::test]
async fn handshake_reports_build_and_exe() {
    let mut config = build_config("1.2.3", Some("b1"));
    config.exe = Some(PathBuf::from("/opt/dispatch"));
    let h = start_with(config, |b| Arc::new(b)).await;
    let client = h.client("t", ClientKind::Cli).await;
    let server = client.server().unwrap().server;
    assert_eq!(server.version, "1.2.3");
    assert_eq!(server.build_id.as_deref(), Some("b1"));
    assert_eq!(server.exe, Some(PathBuf::from("/opt/dispatch")));
    assert_eq!(server.label(), "1.2.3+b1");
    let status = client.status().await.unwrap();
    assert_eq!(status.server.build_id.as_deref(), Some("b1"));

    // A daemon from before build ids sends neither field; it still parses.
    let legacy: ServerInfo =
        serde_json::from_value(json!({"name": "dispatcher", "version": "0.1.0", "pid": 7}))
            .unwrap();
    assert_eq!(legacy.build_id, None);
    assert_eq!(legacy.exe, None);
    // And without them, nothing new is sent (old clients see the old shape).
    assert_eq!(
        serde_json::to_value(&legacy).unwrap(),
        json!({"name": "dispatcher", "version": "0.1.0", "pid": 7})
    );
}

#[tokio::test]
async fn shutdown_if_idle_waits_for_clients_jobs_and_the_probe() {
    let blocked = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = Arc::clone(&blocked);
    let mut config = build_config("1.0.0", Some("b"));
    config.busy = Some(BusyProbe::new(move || {
        if flag.load(std::sync::atomic::Ordering::SeqCst) {
            vec!["1 pending approval".to_owned()]
        } else {
            Vec::new()
        }
    }));
    let h = start_with(config, |b| Arc::new(b)).await;
    let client = h.client("t", ClientKind::Cli).await;
    let other = h.client("other", ClientKind::Ui).await;
    let job = other.invoke_detached("test.wait", json!({})).await.unwrap();

    let idle = client.shutdown_if_idle().await.unwrap();
    assert!(!idle.shutdown);
    assert_eq!(
        idle.busy,
        ["1 running job", "1 other client", "1 pending approval"]
    );

    other.cancel_job(&job).await.unwrap();
    wait_finished(&other, &job).await;
    drop(other);
    blocked.store(false, std::sync::atomic::Ordering::SeqCst);
    // The other connection's close is noticed asynchronously.
    let idle = within(async {
        loop {
            let idle = client.shutdown_if_idle().await.unwrap();
            if idle.shutdown {
                return idle;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(idle.busy.is_empty());
    within(h.server).await.unwrap().unwrap();
    assert!(h.shutdown.is_cancelled());
}

/// Serves `build_id` on `path` (replacing a stale socket file) until a
/// client shuts it down.
fn serve_build(path: &std::path::Path, version: &str, build_id: Option<&str>) -> JoinHandle<()> {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).unwrap();
    let backend = Arc::new(RegistryBackend::tokio(registry()));
    let config = build_config(version, build_id);
    tokio::spawn(async move {
        serve_with_config(listener, backend, CancellationToken::new(), config)
            .await
            .unwrap();
    })
}

async fn connect_init(path: &std::path::Path) -> (Client, dispatcher_protocol::InitializeResult) {
    let client = Client::connect(path).await.unwrap();
    let init = client
        .initialize(ClientInfo::new("t", ClientKind::Cli, "0"))
        .await
        .unwrap();
    (client, init)
}

#[tokio::test]
async fn outdated_idle_daemon_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.sock");
    let old = serve_build(&path, "1.0.0", Some("old"));
    let (client, init) = connect_init(&path).await;

    let respawn = path.clone();
    let checked = replace_if_outdated(
        client,
        init,
        &path,
        &local_build("1.0.0", "new"),
        ClientInfo::new("t", ClientKind::Cli, "0"),
        move || {
            serve_build(&respawn, "1.0.0", Some("new"));
            Ok(())
        },
        TIMEOUT,
    )
    .await
    .unwrap();
    within(old).await.unwrap();
    let Outcome::Restarted { was } = checked.outcome else {
        panic!("expected a restart, got {:?}", checked.outcome);
    };
    assert_eq!(was.build_id.as_deref(), Some("old"));
    assert_eq!(checked.init.server.build_id.as_deref(), Some("new"));
    checked.client.status().await.unwrap();
}

#[tokio::test]
async fn busy_newer_and_current_daemons_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.sock");
    let _server = serve_build(&path, "2.0.0", Some("x"));
    let never = || -> std::io::Result<()> { panic!("must not spawn") };
    let info = || ClientInfo::new("t", ClientKind::Cli, "0");

    // Newer version: never replaced.
    let (client, init) = connect_init(&path).await;
    let checked = replace_if_outdated(
        client,
        init,
        &path,
        &local_build("1.0.0", "y"),
        info(),
        never,
        TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(checked.outcome, Outcome::NotOlder(Freshness::Newer));

    // Same build: nothing to do.
    let checked = replace_if_outdated(
        checked.client,
        checked.init,
        &path,
        &local_build("2.0.0", "x"),
        info(),
        never,
        TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(checked.outcome, Outcome::Current);

    // Outdated, but another client is connected: kept.
    let _other = connect_init(&path).await;
    let checked = replace_if_outdated(
        checked.client,
        checked.init,
        &path,
        &local_build("3.0.0", "z"),
        info(),
        never,
        TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(
        checked.outcome,
        Outcome::Busy {
            busy: vec!["1 other client".to_owned()]
        }
    );
    checked.client.status().await.unwrap();
}

/// A daemon from before build ids: no `build_id`/`exe` in the handshake and
/// no `daemon.shutdown_if_idle` (`-32601`). It is treated as outdated and
/// stopped through `daemon.status` + `daemon.shutdown`.
#[tokio::test]
async fn legacy_daemon_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = Arc::clone(&seen);
    let legacy = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let method = msg["method"].as_str().unwrap_or_default().to_owned();
            log.lock().unwrap().push(method.clone());
            let id = msg["id"].clone();
            let server = json!({"name": "dispatcher", "version": "0.1.0", "pid": 1});
            let result = match method.as_str() {
                methods::INITIALIZE => Ok(json!({
                    "protocol_version": PROTOCOL_VERSION,
                    "server": server,
                    "capabilities": {"events": true, "detach": true, "cancel_request": true, "max_message_bytes": 1024},
                    "caller": {"kind": "cli", "client": "t"},
                })),
                methods::DAEMON_STATUS => Ok(json!({
                    "server": server, "uptime_ms": 1, "clients": 1,
                    "open_workspaces": 0, "jobs_running": 0,
                })),
                methods::JOBS_LIST => Ok(json!([])),
                methods::DAEMON_SHUTDOWN => Ok(json!({})),
                _ => Err(wire::RpcError::new(
                    error_codes::METHOD_NOT_FOUND,
                    "unknown method",
                )),
            };
            let reply = serde_json::to_vec(&wire::response(&id, result)).unwrap();
            write.write_all(&reply).await.unwrap();
            write.write_all(b"\n").await.unwrap();
            if method == methods::DAEMON_SHUTDOWN {
                break;
            }
        }
        // Exits, leaving its socket file behind like a crash would.
        drop(listener);
    });
    let (client, init) = connect_init(&path).await;
    assert_eq!(init.server.build_id, None);

    let respawn = path.clone();
    let checked = replace_if_outdated(
        client,
        init,
        &path,
        &local_build("0.1.0", "new"),
        ClientInfo::new("t", ClientKind::Cli, "0"),
        move || {
            serve_build(&respawn, "0.1.0", Some("new"));
            Ok(())
        },
        TIMEOUT,
    )
    .await
    .unwrap();
    within(legacy).await.unwrap();
    assert!(
        matches!(checked.outcome, Outcome::Restarted { .. }),
        "{:?}",
        checked.outcome
    );
    assert_eq!(checked.init.server.build_id.as_deref(), Some("new"));
    assert_eq!(
        *seen.lock().unwrap(),
        [
            methods::INITIALIZE,
            methods::DAEMON_SHUTDOWN_IF_IDLE,
            methods::DAEMON_STATUS,
            methods::JOBS_LIST,
            methods::DAEMON_SHUTDOWN
        ]
    );
}

/// While draining, no new work starts; a busy `shutdown_if_idle` stops
/// draining again.
#[tokio::test]
async fn draining_rejects_new_work() {
    let stats = dispatcher_protocol::ServerStats::new();
    let mut config = build_config("1.0.0", Some("b"));
    config.stats = stats.clone();
    let h = start_with(config, |b| Arc::new(b)).await;
    let client = h.client("t", ClientKind::Cli).await;

    stats.set_draining(true);
    for detach in [false, true] {
        let err = if detach {
            client
                .invoke_detached("test.echo", json!({"text": "x"}))
                .await
                .map(|_| ())
                .unwrap_err()
        } else {
            client
                .invoke("test.echo", json!({"text": "x"}))
                .await
                .map(|_| ())
                .unwrap_err()
        };
        let ClientError::Action(e) = err else {
            panic!("{err:?}")
        };
        assert_eq!(e.code, ErrorCode::Transport);
        assert!(e.message.contains("restart"), "{}", e.message);
    }
    stats.set_draining(false);

    let _other = h.client("other", ClientKind::Ui).await;
    let idle = client.shutdown_if_idle().await.unwrap();
    assert!(!idle.shutdown);
    assert!(!stats.draining());
    client
        .invoke("test.echo", json!({"text": "x"}))
        .await
        .unwrap();
}

/// A client that declares `reconnects` keeps the daemon only while it has a
/// request in flight; its event subscription doesn't count.
#[tokio::test]
async fn reconnecting_clients_pin_only_while_busy() {
    let stats = dispatcher_protocol::ServerStats::new();
    let mut config = build_config("1.0.0", Some("b"));
    config.stats = stats.clone();
    let h = start_with(config, |b| Arc::new(b)).await;

    let proxy = Client::connect(&h.path).await.unwrap();
    proxy
        // The default policy here denies MCP callers; the flag is what counts.
        .initialize(ClientInfo::new("proxy", ClientKind::Cli, "0").with_reconnects(true))
        .await
        .unwrap();
    proxy.subscribe_events(None).await.unwrap();
    let plain = h.client("app", ClientKind::Ui).await;
    assert_eq!(stats.clients(), 2);
    assert_eq!(stats.pinning_clients(), 1, "only the app pins");
    drop(plain);
    within(async {
        while stats.pinning_clients() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;

    // A call in flight pins it.
    let busy = proxy.clone();
    let call = tokio::spawn(async move { busy.invoke("test.sleep", json!({"ms": 500})).await });
    within(async {
        while stats.pinning_clients() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let cli = h.client("cli", ClientKind::Cli).await;
    let idle = cli.shutdown_if_idle().await.unwrap();
    assert_eq!(idle.busy, ["1 other client"]);
    call.await.unwrap().unwrap();

    // Idle again: the daemon may go, and the proxy's next call says it
    // never reached a daemon.
    let idle = cli.shutdown_if_idle().await.unwrap();
    assert!(idle.shutdown, "{:?}", idle.busy);
    within(h.server).await.unwrap().unwrap();
    let err = within(async {
        loop {
            match proxy.invoke("test.echo", json!({"text": "x"})).await {
                Err(ClientError::Closed) => return ClientError::Closed,
                Err(other) => return other,
                Ok(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await;
    let action = err.into_action_error();
    assert!(dispatcher_protocol::is_retryable(&action), "{action:?}");
}

#[test]
fn only_calls_that_never_ran_are_retryable() {
    use dispatcher_protocol::is_retryable;
    assert!(is_retryable(&ClientError::Closed.into_action_error()));
    assert!(!is_retryable(&ClientError::Lost.into_action_error()));
    assert!(!is_retryable(&ActionError::transport("daemon: boom")));
    assert!(!is_retryable(
        &ActionError::failed("x").with_details(json!({"daemon": "unreachable"}))
    ));
}
