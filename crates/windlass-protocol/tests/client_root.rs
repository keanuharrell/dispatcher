//! The client root a connection declares in `initialize` reaches every
//! handler of the calls made on it.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt;
use serde_json::{Value, json};
use tokio::net::UnixListener;
use windlass_core::Product;
use windlass_core::action::{
    ActionContext, ActionError, ActionSpec, CancellationToken, Registry, SideEffect,
};
use windlass_core::events::Event;
use windlass_protocol::{
    AppIdentity, Backend, Client, ClientInfo, ClientKind, RegistryBackend, ServerConfig,
    serve_with_config,
};

enum Notes {}

impl Product for Notes {
    type Event = Event;
    const NO_RESPONDER_MESSAGE: &'static str = "nobody can answer";
    const APPROVAL_HINT: &'static str = "answer in Notes";
    const NO_RESPONDER_REASON: &'static str = "no Notes window is open";
    const NO_RESPONDER_ADVICE: &'static str = "Ask the user to open Notes, then retry.";
    const SECRET_ENV_PREFIX: &'static str = "NOTES_SECRET_";
}

const NOTES: AppIdentity = AppIdentity::new("notes", "Notes", "NOTES", "0.1.0");

fn registry() -> Arc<Registry<Notes>> {
    let spec = ActionSpec {
        id: "notes.root".parse().unwrap(),
        title: "Root".into(),
        description: "The client's root.".into(),
        side_effect: SideEffect::Read,
        long_running: false,
        input_schema: json!({ "type": "object" }),
        output_schema: json!({}),
    };
    let handler = |cx: ActionContext, _: Value| {
        let root = cx.client_root().map(|p| p.display().to_string());
        async move { Ok::<_, ActionError>(json!({ "root": root })) }.boxed()
    };
    let mut builder = Registry::<Notes>::builder();
    builder.register_dynamic(spec, Arc::new(handler)).unwrap();
    builder.build()
}

#[tokio::test]
async fn the_handshake_root_reaches_the_handler() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let backend: Arc<dyn Backend<Event = Event>> = Arc::new(RegistryBackend::tokio(registry()));
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(serve_with_config(
        listener,
        backend,
        shutdown.clone(),
        ServerConfig::new(&NOTES),
    ));

    let with_root = Client::<Event>::connect(&path).await.unwrap();
    with_root
        .initialize(
            ClientInfo::new("t", ClientKind::Cli, "0").with_root(Some(PathBuf::from("/w/notes"))),
        )
        .await
        .unwrap();
    let out = with_root.invoke("notes.root", json!({})).await.unwrap();
    assert_eq!(out, json!({ "root": "/w/notes" }));

    // Without one (an older client), handlers see none.
    let plain = Client::<Event>::connect(&path).await.unwrap();
    plain
        .initialize(ClientInfo::new("t2", ClientKind::Cli, "0"))
        .await
        .unwrap();
    let out = plain.invoke("notes.root", json!({})).await.unwrap();
    assert_eq!(out, json!({ "root": null }));

    // The field is left out of the wire form when unset.
    let wire = serde_json::to_value(ClientInfo::new("t", ClientKind::Cli, "0")).unwrap();
    assert!(wire.get("root").is_none(), "{wire}");

    shutdown.cancel();
    drop((with_root, plain));
    let _ = server.await;
}

/// In-process, the backend's own root stands in for a connection's; an
/// invocation that names one keeps it.
#[tokio::test]
async fn an_in_process_backend_gives_its_root() {
    use windlass_core::action::{Caller, Invocation};
    let backend = RegistryBackend::try_tokio(registry())
        .unwrap()
        .with_client_root(Some(PathBuf::from("/w/here")));
    let caller = Caller::Cli { client: "t".into() };
    let out = backend
        .invoke(Invocation::new("notes.root", json!({}), caller.clone()))
        .await
        .unwrap();
    assert_eq!(out, json!({ "root": "/w/here" }));
    let named = Invocation::new("notes.root", json!({}), caller)
        .with_client_root(Some(PathBuf::from("/w/named")));
    let out = backend.invoke(named).await.unwrap();
    assert_eq!(out, json!({ "root": "/w/named" }));
}

/// Outside a runtime, `try_tokio` says so and `tokio` doesn't panic: its
/// jobs run on the runtime current when they start.
#[test]
fn outside_a_runtime() {
    use windlass_core::action::{Caller, Invocation, JobState};
    let error = RegistryBackend::try_tokio(registry()).unwrap_err();
    assert!(error.to_string().contains("no tokio runtime"), "{error}");
    let backend = RegistryBackend::tokio(registry());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let caller = Caller::Cli { client: "t".into() };
        let id = backend
            .spawn_job(Invocation::new("notes.root", json!({}), caller))
            .await
            .unwrap();
        for _ in 0..200 {
            let job = backend.job(id.clone()).await.unwrap().unwrap();
            if matches!(job.state, JobState::Succeeded(_)) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the job never finished");
    });
}
