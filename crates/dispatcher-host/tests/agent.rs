//! The built-in agent in an embedded host with interactive approvals: a
//! write tool call parks, a UI approves it, the agent finishes. The model is
//! a wiremock server replaying Anthropic SSE; no real API, no keychain.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use dispatcher_agent::{AgentOptions, EnvLookup};
use dispatcher_core::action::{Caller, InteractivePolicy, Invocation, RegistryError};
use dispatcher_core::events::Event;
use dispatcher_host::{ApprovalMode, Host};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const TIMEOUT: Duration = Duration::from_secs(10);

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

fn sse(events: &[Value]) -> ResponseTemplate {
    let body: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

fn start() -> Value {
    json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 10, "output_tokens": 1}}})
}

fn end(stop_reason: &str) -> [Value; 2] {
    [
        json!({"type": "message_delta", "delta": {"stop_reason": stop_reason}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ]
}

/// The scripted model: call `request_create`, then answer.
struct Script(Mutex<usize>);

impl Respond for Script {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let mut n = self.0.lock().unwrap();
        *n += 1;
        if *n == 1 {
            let [delta, stop] = end("tool_use");
            sse(&[
                start(),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_c", "name": "request_create", "input": {}}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"name\": \"Agent Made\"}"}}),
                json!({"type": "content_block_stop", "index": 0}),
                delta,
                stop,
            ])
        } else {
            let [delta, stop] = end("end_turn");
            sse(&[
                start(),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Created it."}}),
                json!({"type": "content_block_stop", "index": 0}),
                delta,
                stop,
            ])
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_write_waits_for_ui_approval_then_finishes() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(Script(Mutex::new(0)))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("basic");
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic"),
        &root,
    );
    let config_path = dir.path().join("agent.toml");
    std::fs::write(
        &config_path,
        format!("[anthropic]\nbase_url = \"{}\"\n", server.uri()),
    )
    .unwrap();
    let options = AgentOptions {
        sessions_dir: dir.path().join("sessions"),
        config_path,
        env: EnvLookup::fixed([("ANTHROPIC_API_KEY", "test-key"), ("PATH", "")]),
    };
    let host = Host::builder()
        .memory_secrets()
        .worker_threads(2)
        .policy(InteractivePolicy::new())
        .approvals(ApprovalMode::Interactive)
        .agent(false)
        .module(move |b| -> Result<(), RegistryError> {
            dispatcher_agent::register_with(b, options)
        })
        .build()
        .unwrap();
    let ui = Caller::Ui { client: "w".into() };
    host.invoke(Invocation::new(
        "workspace.open",
        json!({"path": root.to_string_lossy()}),
        ui.clone(),
    ))
    .await
    .unwrap();

    let mut rx = host.subscribe();
    let run = host.invoke(Invocation::new(
        "agent.run",
        json!({"prompt": "Create a request called Agent Made"}),
        ui.clone(),
    ));
    let run = tokio::spawn(run);

    let approval_id = tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Event::ApprovalRequested {
                approval_id,
                caller,
                action,
                ..
            } = rx.recv().await.unwrap()
            {
                assert!(matches!(caller, Caller::Agent { .. }), "{caller:?}");
                assert_eq!(action, "request.create");
                return approval_id;
            }
        }
    })
    .await
    .expect("no approval was requested");

    host.invoke(Invocation::new(
        "approval.respond",
        json!({"approval_id": approval_id, "decision": "allow_once"}),
        ui,
    ))
    .await
    .unwrap();

    let out = tokio::time::timeout(TIMEOUT, run)
        .await
        .expect("the agent never finished")
        .unwrap()
        .unwrap();
    assert_eq!(out["final_text"], "Created it.");
    assert_eq!(out["stop_reason"], "end_turn");
    assert_eq!(out["tool_calls"], 1);

    // The tool call completed: the model got a successful result.
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let result = &body["messages"][2]["content"][0];
    assert_eq!(result["tool_use_id"], "toolu_c");
    assert!(result.get("is_error").is_none(), "{result}");
    let content: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["id"], "agent-made");
    assert!(root.join("requests/agent-made.toml").exists());
}
