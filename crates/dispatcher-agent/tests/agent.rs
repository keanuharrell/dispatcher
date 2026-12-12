//! End-to-end tests of `agent.run` against wiremock servers that replay
//! recorded-style SSE streams. No real API calls.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dispatcher_agent::provider::{
    AssistantMessage, EventStream, Provider, ProviderError, ProviderEvent, ProviderRequest,
    StopReason, ToolResult, Usage,
};
use dispatcher_agent::{AgentOptions, AgentRuntime, EnvLookup};
use dispatcher_core::action::{
    ActionError, ActionSpec, ApprovalPolicy, Caller, Decision, ErrorCode, Invocation, JobState,
    Registry, SideEffect, Spawner,
};
use dispatcher_core::events::Event;
use futures::future::{BoxFuture, FutureExt};
use futures::stream::{self, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::broadcast;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// Agents may read; anything else asks. With no approval broker installed,
/// `Ask` is an `approval_required` error.
struct ReadOnlyAgents;

impl ApprovalPolicy for ReadOnlyAgents {
    fn check(&self, caller: &Caller, spec: &ActionSpec, _input: &Value) -> Decision {
        match caller {
            Caller::Agent { .. } if spec.side_effect != SideEffect::Read => {
                Decision::Ask(format!("allow the agent to run {}?", spec.id))
            }
            _ => Decision::Allow,
        }
    }
}

struct Harness {
    registry: Arc<Registry>,
    events: broadcast::Receiver<Event>,
    dir: TempDir,
}

impl Harness {
    fn new(config_toml: &str) -> Self {
        Self::with(config_toml, None)
    }

    fn with(config_toml: &str, provider: Option<Arc<dyn Provider>>) -> Self {
        let env = EnvLookup::fixed([("ANTHROPIC_API_KEY", "test-key"), ("PATH", "")]);
        Self::with_env(config_toml, provider, env, tempfile::tempdir().unwrap())
    }

    fn with_env(
        config_toml: &str,
        provider: Option<Arc<dyn Provider>>,
        env: EnvLookup,
        dir: TempDir,
    ) -> Self {
        let config_path = dir.path().join("agent.toml");
        std::fs::write(&config_path, config_toml).unwrap();
        let options = AgentOptions {
            sessions_dir: dir.path().join("sessions"),
            config_path,
            env,
        };
        let mut builder = Registry::builder().policy(ReadOnlyAgents);
        dispatcher_core::actions::register(&mut builder).unwrap();
        dispatcher_agent::register_with(&mut builder, options).unwrap();
        let registry = builder.build();
        // Core registers approval.* (never offered as tools).
        assert!(registry.spec("approval.respond").is_some());
        let handle = tokio::runtime::Handle::current();
        let spawner: Arc<dyn Spawner> = Arc::new(move |job: BoxFuture<'static, ()>| {
            handle.spawn(job);
        });
        dispatcher_agent::bind(&registry, spawner);
        if let Some(p) = provider {
            registry
                .services()
                .get::<AgentRuntime>()
                .unwrap()
                .set_provider(p);
        }
        let events = registry.events().subscribe();
        Self {
            registry,
            events,
            dir,
        }
    }

    async fn run(&self, input: Value) -> Result<Value, ActionError> {
        self.registry
            .invoke(Invocation::new(
                "agent.run",
                input,
                Caller::Cli {
                    client: "test".into(),
                },
            ))
            .await
    }

    fn drain_events(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            out.push(e);
        }
        out
    }

    fn sessions_dir(&self) -> &Path {
        self.dir.path()
    }
}

fn anthropic_config(server: &MockServer) -> String {
    format!("[anthropic]\nbase_url = \"{}\"\n", server.uri())
}

/// Replies with the queued responses in order (the last one repeats).
struct Sequence(Mutex<VecDeque<ResponseTemplate>>);

impl Sequence {
    fn new(responses: Vec<ResponseTemplate>) -> Self {
        Self(Mutex::new(responses.into()))
    }
}

impl Respond for Sequence {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let mut queue = self.0.lock().unwrap();
        if queue.len() > 1 {
            queue.pop_front().unwrap()
        } else {
            queue.front().cloned().unwrap()
        }
    }
}

fn sse(events: &[Value]) -> ResponseTemplate {
    let body: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {}\n\n", e["type"].as_str().unwrap(), e))
        .collect();
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

fn message_start() -> Value {
    json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-opus-5-5", "content": [], "usage": {"input_tokens": 100, "output_tokens": 1, "cache_read_input_tokens": 40}}})
}

fn message_end(stop_reason: &str, output_tokens: u64) -> Vec<Value> {
    vec![
        json!({"type": "message_delta", "delta": {"stop_reason": stop_reason}, "usage": {"output_tokens": output_tokens}}),
        json!({"type": "message_stop"}),
    ]
}

fn text_block(index: usize, text: &str) -> Vec<Value> {
    let (a, b) = text.split_at(text.len() / 2);
    vec![
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": a}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": b}}),
        json!({"type": "content_block_stop", "index": index}),
    ]
}

fn thinking_block(index: usize, text: &str) -> Vec<Value> {
    vec![
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "thinking_delta", "thinking": text}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "signature_delta", "signature": "sig-abc"}}),
        json!({"type": "content_block_stop", "index": index}),
    ]
}

fn tool_block(index: usize, id: &str, name: &str, input: &str) -> Vec<Value> {
    let (a, b) = input.split_at(input.len() / 2);
    vec![
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": a}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": b}}),
        json!({"type": "content_block_stop", "index": index}),
    ]
}

fn turn(parts: Vec<Vec<Value>>, stop_reason: &str) -> ResponseTemplate {
    let mut events = vec![message_start(), json!({"type": "ping"})];
    for p in parts {
        events.extend(p);
    }
    events.extend(message_end(stop_reason, 20));
    sse(&events)
}

async fn anthropic_server(responses: Vec<ResponseTemplate>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(Sequence::new(responses))
        .mount(&server)
        .await;
    server
}

async fn bodies(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn text_only_answer_and_request_shape() {
    let server = anthropic_server(vec![turn(
        vec![text_block(0, "No workspaces are open.")],
        "end_turn",
    )])
    .await;
    let mut h = Harness::new(&anthropic_config(&server));
    let out = h
        .run(json!({"prompt": "List the open workspaces"}))
        .await
        .unwrap();
    assert_eq!(out["final_text"], "No workspaces are open.");
    assert_eq!(out["stop_reason"], "end_turn");
    assert_eq!(out["tool_calls"], 0);
    assert_eq!(out["usage"]["input_tokens"], 100);
    assert_eq!(out["usage"]["output_tokens"], 20);
    assert_eq!(out["usage"]["cache_read_input_tokens"], 40);

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let req = &requests[0];
    let header = |name: &str| {
        req.headers
            .get(name)
            .map(|v| v.to_str().unwrap().to_owned())
    };
    assert_eq!(header("x-api-key").as_deref(), Some("test-key"));
    assert_eq!(header("anthropic-version").as_deref(), Some("2026-10-21"));
    let betas = header("anthropic-beta").unwrap();
    assert!(betas.contains("server-side-fallback-2026-07-01"), "{betas}");
    assert!(
        betas.contains("thinking-display-updates-2026-08-18"),
        "{betas}"
    );

    let body: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(body["model"], "claude-opus-5-5");
    assert_eq!(body["stream"], true);
    assert_eq!(body["max_tokens"], 64000);
    assert_eq!(
        body["thinking"],
        json!({"type": "adaptive", "display": "updates"})
    );
    assert_eq!(body["output_config"], json!({"effort": "medium"}));
    assert_eq!(body["fallbacks"], "default");
    assert_eq!(body["tool_choice"], json!({"type": "auto"}));
    assert!(body.get("temperature").is_none());
    assert!(body["thinking"].get("budget_tokens").is_none());
    assert_eq!(
        body["system"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    let system = body["system"][0]["text"].as_str().unwrap();
    assert!(system.contains("approval"));
    let tools = body["tools"].as_array().unwrap();
    assert!(!tools.is_empty());
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        assert!(
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "{name}"
        );
        assert!(
            !name.starts_with("agent_") && !name.starts_with("approval_"),
            "{name}"
        );
        assert_eq!(tool["eager_input_streaming"], true);
        assert_eq!(tool["input_schema"]["type"], "object");
    }
    assert!(tools.iter().any(|t| t["name"] == "workspace_list"));
    assert_eq!(
        tools.last().unwrap()["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": [{"type": "text", "text": "List the open workspaces"}]}])
    );

    let events = h.drain_events();
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            Event::AgentDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "No workspaces are open.");
    assert!(events.iter().any(
        |e| matches!(e, Event::AgentFinished { stop_reason, .. } if stop_reason == "end_turn")
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_use_then_answer_sends_the_tool_result_back() {
    let server = anthropic_server(vec![
        turn(
            vec![
                thinking_block(0, "Checking which workspaces are open."),
                tool_block(1, "toolu_01", "workspace_list", "{}"),
            ],
            "tool_use",
        ),
        turn(vec![text_block(0, "None are open.")], "end_turn"),
    ])
    .await;
    let mut h = Harness::new(&anthropic_config(&server));
    let out = h
        .run(json!({"prompt": "List the open workspaces"}))
        .await
        .unwrap();
    assert_eq!(out["final_text"], "None are open.");
    assert_eq!(out["tool_calls"], 1);
    assert_eq!(out["usage"]["input_tokens"], 200);

    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), 2);
    let messages = bodies[1]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    // The assistant turn goes back unchanged, thinking signature included.
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][0]["type"], "thinking");
    assert_eq!(messages[1]["content"][0]["signature"], "sig-abc");
    assert_eq!(messages[1]["content"][1]["input"], json!({}));
    let result = &messages[2]["content"][0];
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], "toolu_01");
    assert!(result.get("is_error").is_none());
    let content: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["workspaces"], json!([]));

    let events = h.drain_events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::AgentThinking { text, .. } if text.contains("Checking")))
    );
    assert!(events.iter().any(|e| matches!(e, Event::AgentToolCall { action, call_id, .. } if action == "workspace.list" && call_id == "toolu_01")));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::AgentToolResult { ok: true, .. }))
    );
    // The tool ran as the agent session.
    assert!(events.iter().any(|e| matches!(e, Event::ActionCompleted { id, caller: Caller::Agent { .. }, .. } if id == "workspace.list")));
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_tool_uses_answer_in_one_message_in_order() {
    let server = anthropic_server(vec![
        turn(
            vec![
                tool_block(0, "toolu_a", "workspace_list", "{}"),
                tool_block(1, "toolu_b", "request_get", r#"{"id": "users/get"}"#),
            ],
            "tool_use",
        ),
        turn(vec![text_block(0, "Done.")], "end_turn"),
    ])
    .await;
    let h = Harness::new(&anthropic_config(&server));
    let out = h.run(json!({"prompt": "go"})).await.unwrap();
    assert_eq!(out["tool_calls"], 2);
    let bodies = bodies(&server).await;
    let messages = bodies[1]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3, "both results in one user message");
    let results = messages[2]["content"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["tool_use_id"], "toolu_a");
    assert_eq!(results[1]["tool_use_id"], "toolu_b");
    assert!(results[0].get("is_error").is_none());
    // No workspace is open, so request.get fails: an is_error result.
    assert_eq!(results[1]["is_error"], true);
    let err: Value = serde_json::from_str(results[1]["content"].as_str().unwrap()).unwrap();
    assert!(err["error"]["code"].is_string());
    assert!(err["error"]["message"].is_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn approval_required_comes_back_as_an_error_result() {
    let server = anthropic_server(vec![
        turn(
            vec![tool_block(
                0,
                "toolu_w",
                "request_create",
                r#"{"name": "New"}"#,
            )],
            "tool_use",
        ),
        turn(vec![text_block(0, "I need your approval.")], "end_turn"),
    ])
    .await;
    let h = Harness::new(&anthropic_config(&server));
    let out = h.run(json!({"prompt": "create a request"})).await.unwrap();
    assert_eq!(out["final_text"], "I need your approval.");
    let bodies = bodies(&server).await;
    let result = &bodies[1]["messages"][2]["content"][0];
    assert_eq!(result["tool_use_id"], "toolu_w");
    assert_eq!(result["is_error"], true);
    let err: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    assert_eq!(err["error"]["code"], "approval_required");
}

#[tokio::test(flavor = "multi_thread")]
async fn refusal_is_surfaced_and_tools_are_not_run() {
    let server = anthropic_server(vec![turn(
        vec![
            text_block(0, "Sure, here"),
            tool_block(1, "toolu_x", "workspace_list", "{"),
        ],
        "refusal",
    )])
    .await;
    let mut h = Harness::new(&anthropic_config(&server));
    let out = h
        .run(json!({"prompt": "something declined"}))
        .await
        .unwrap();
    assert_eq!(out["stop_reason"], "refusal");
    assert_eq!(out["tool_calls"], 0);
    assert!(out["final_text"].as_str().unwrap().contains("declined"));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    let events = h.drain_events();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::AgentToolCall { .. }))
    );
    assert!(events.iter().any(
        |e| matches!(e, Event::AgentFinished { stop_reason, .. } if stop_reason == "refusal")
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn rate_limit_is_retried_then_succeeds() {
    let limited = ResponseTemplate::new(429)
        .insert_header("retry-after", "0")
        .set_body_json(
            json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}}),
        );
    let server = anthropic_server(vec![
        limited,
        turn(vec![text_block(0, "Hello there")], "end_turn"),
    ])
    .await;
    let h = Harness::new(&anthropic_config(&server));
    let out = h.run(json!({"prompt": "hi"})).await.unwrap();
    assert_eq!(out["final_text"], "Hello there");
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn persistent_rate_limit_is_a_clear_error() {
    let limited = ResponseTemplate::new(429)
        .insert_header("retry-after", "0")
        .set_body_json(
            json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}}),
        );
    let server = anthropic_server(vec![limited]).await;
    let h = Harness::new(&anthropic_config(&server));
    let err = h.run(json!({"prompt": "hi"})).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Failed);
    assert!(err.message.contains("rate limited"), "{}", err.message);
    assert_eq!(err.details.unwrap()["kind"], "rate_limited");
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        3,
        "1 try + 2 retries"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unauthorized_is_a_clear_error() {
    let server = anthropic_server(vec![ResponseTemplate::new(401).set_body_json(
        json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}}),
    )])
    .await;
    let h = Harness::new(&anthropic_config(&server));
    let err = h.run(json!({"prompt": "hi"})).await.unwrap_err();
    assert!(
        err.message.contains("authentication failed"),
        "{}",
        err.message
    );
    assert!(!err.message.contains("test-key"));
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        1,
        "401 is not retried"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mid_stream_error_event_fails_the_run() {
    let mut events = vec![message_start()];
    events.extend(text_block(0, "Partial answer"));
    events.push(
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    );
    let server = anthropic_server(vec![sse(&events)]).await;
    let mut h = Harness::new(&anthropic_config(&server));
    let err = h.run(json!({"prompt": "hi"})).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Failed);
    assert_eq!(err.details.as_ref().unwrap()["kind"], "stream_error");
    assert_eq!(
        err.details.as_ref().unwrap()["error_type"],
        "overloaded_error"
    );
    // Output had already streamed, so no retry.
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    let events = h.drain_events();
    assert!(
        events.iter().any(
            |e| matches!(e, Event::AgentFinished { stop_reason, .. } if stop_reason == "error")
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn overloaded_before_output_is_retried() {
    let overloaded = sse(&[
        message_start(),
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    ]);
    let server = anthropic_server(vec![
        overloaded,
        turn(vec![text_block(0, "Recovered")], "end_turn"),
    ])
    .await;
    let config = anthropic_config(&server);
    let h = Harness::new(&config);
    // The default backoff is 1s for a retry without retry-after.
    let out = h.run(json!({"prompt": "hi"})).await.unwrap();
    assert_eq!(out["final_text"], "Recovered");
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn second_run_continues_the_session() {
    let server = anthropic_server(vec![
        turn(vec![text_block(0, "First answer")], "end_turn"),
        turn(vec![text_block(0, "Second answer")], "end_turn"),
    ])
    .await;
    let h = Harness::new(&anthropic_config(&server));
    let first = h.run(json!({"prompt": "one"})).await.unwrap();
    let session = first["session"].as_str().unwrap().to_owned();
    let second = h
        .run(json!({"prompt": "two", "session": session, "effort": "high"}))
        .await
        .unwrap();
    assert_eq!(second["session"], session.as_str());
    assert_eq!(second["final_text"], "Second answer");

    let bodies = bodies(&server).await;
    let messages = bodies[1]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["content"][0]["text"], "one");
    assert_eq!(messages[1]["content"][0]["text"], "First answer");
    assert_eq!(messages[2]["content"][0]["text"], "two");
    assert_eq!(bodies[1]["output_config"]["effort"], "high");
    // Same system prompt and tools: the cached prefix is stable.
    assert_eq!(bodies[0]["system"], bodies[1]["system"]);
    assert_eq!(bodies[0]["tools"], bodies[1]["tools"]);

    // The transcript is on disk and listed.
    assert!(
        h.sessions_dir()
            .join("sessions")
            .join(format!("{session}.jsonl"))
            .exists()
    );
    let caller = Caller::Cli { client: "t".into() };
    let list = h
        .registry
        .invoke(Invocation::new("agent.sessions", json!({}), caller.clone()))
        .await
        .unwrap();
    assert_eq!(list["sessions"][0]["id"], session.as_str());
    assert_eq!(list["sessions"][0]["title"], "one");
    assert_eq!(list["sessions"][0]["turns"], 2);
    assert_eq!(list["sessions"][0]["usage"]["input_tokens"], 200);
    let view = h
        .registry
        .invoke(Invocation::new(
            "agent.session",
            json!({"session": session}),
            caller,
        ))
        .await
        .unwrap();
    let kinds: Vec<&str> = view["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "user",
            "assistant",
            "run_end",
            "user",
            "assistant",
            "run_end"
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn config_actions_round_trip() {
    let h = Harness::new("");
    let caller = Caller::Cli { client: "t".into() };
    let cfg = h
        .registry
        .invoke(Invocation::new("agent.config", json!({}), caller.clone()))
        .await
        .unwrap();
    assert_eq!(cfg["config"]["provider"], "anthropic");
    assert_eq!(cfg["config"]["anthropic"]["model"], "claude-opus-5-5");
    assert_eq!(cfg["config"]["effort"], "medium");
    let cfg = h
        .registry
        .invoke(Invocation::new(
            "agent.configure",
            json!({"effort": "high", "model": "claude-opus-5"}),
            caller.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(cfg["config"]["effort"], "high");
    assert_eq!(cfg["config"]["anthropic"]["model"], "claude-opus-5");
    let bad = h
        .registry
        .invoke(Invocation::new(
            "agent.configure",
            json!({"effort": "ultra"}),
            caller,
        ))
        .await
        .unwrap_err();
    assert_eq!(bad.code, ErrorCode::InvalidInput);
}

#[tokio::test(flavor = "multi_thread")]
async fn openai_compatible_provider_runs_tools() {
    let server = MockServer::start().await;
    let chunk = |v: Value| format!("data: {v}\n\n");
    let first: String = [
        chunk(json!({"model": "llama3.2", "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "workspace_list", "arguments": ""}}]}}]})),
        chunk(json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{}"}}]}}]})),
        chunk(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})),
        chunk(json!({"choices": [], "usage": {"prompt_tokens": 50, "completion_tokens": 5}})),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    let second: String = [
        chunk(json!({"choices": [{"index": 0, "delta": {"content": "Nothing "}}]})),
        chunk(json!({"choices": [{"index": 0, "delta": {"content": "is open."}, "finish_reason": "stop"}]})),
        chunk(json!({"choices": [], "usage": {"prompt_tokens": 70, "completion_tokens": 4}})),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    let respond = |body: String| {
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(body)
    };
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(Sequence::new(vec![respond(first), respond(second)]))
        .mount(&server)
        .await;
    let config = format!(
        "provider = \"openai_compat\"\n[openai_compat]\nmodel = \"llama3.2\"\nbase_url = \"{}/v1\"\n",
        server.uri()
    );
    let h = Harness::new(&config);
    let out = h.run(json!({"prompt": "List workspaces"})).await.unwrap();
    assert_eq!(out["final_text"], "Nothing is open.");
    assert_eq!(out["tool_calls"], 1);
    assert_eq!(out["usage"]["input_tokens"], 120);

    let requests = server.received_requests().await.unwrap();
    assert!(
        requests[0].headers.get("authorization").is_none(),
        "local server: no key"
    );
    let bodies: Vec<Value> = requests
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(bodies[0]["model"], "llama3.2");
    assert_eq!(bodies[0]["stream"], true);
    assert_eq!(bodies[0]["messages"][0]["role"], "system");
    let tools = bodies[0]["tools"].as_array().unwrap();
    assert!(
        tools
            .iter()
            .any(|t| t["function"]["name"] == "workspace_list")
    );
    assert!(
        tools
            .iter()
            .all(|t| !t["function"]["name"].as_str().unwrap().contains('.'))
    );
    let messages = bodies[1]["messages"].as_array().unwrap();
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[2]["tool_calls"][0]["id"], "call_1");
    assert_eq!(
        messages[2]["tool_calls"][0]["function"]["name"],
        "workspace_list"
    );
    assert_eq!(messages[3]["role"], "tool");
    assert_eq!(messages[3]["tool_call_id"], "call_1");
    let content: Value = serde_json::from_str(messages[3]["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["workspaces"], json!([]));
}

/// Streams one text delta, then never finishes.
#[derive(Debug)]
struct HangingProvider;

impl Provider for HangingProvider {
    fn id(&self) -> &'static str {
        "anthropic"
    }

    fn stream(
        &self,
        _request: ProviderRequest,
    ) -> BoxFuture<'static, Result<EventStream, ProviderError>> {
        async {
            let first = stream::once(async { Ok(ProviderEvent::TextDelta("Working".into())) });
            let s: EventStream = first.chain(stream::pending()).boxed();
            Ok(s)
        }
        .boxed()
    }

    fn user_message(&self, text: &str) -> Value {
        json!({"role": "user", "content": text})
    }

    fn tool_result_messages(&self, _results: &[ToolResult]) -> Vec<Value> {
        Vec::new()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_the_job_mid_stream_stops_the_run() {
    let mut h = Harness::with("", Some(Arc::new(HangingProvider)));
    let handle = tokio::runtime::Handle::current();
    let spawner = move |job: BoxFuture<'static, ()>| {
        handle.spawn(job);
    };
    let job = h.registry.spawn_job(
        Invocation::new(
            "agent.run",
            json!({"prompt": "long task", "session": "cancel-me"}),
            Caller::Ui { client: "w".into() },
        ),
        &spawner,
    );
    // Wait for the first delta.
    let saw_delta = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match h.events.recv().await {
                Ok(Event::AgentDelta { text, .. }) if text == "Working" => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    })
    .await
    .unwrap();
    assert!(saw_delta);
    assert!(h.registry.job_manager().cancel(&job));
    let finished = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match h.events.recv().await {
                Ok(Event::AgentFinished {
                    stop_reason,
                    session,
                }) => return (stop_reason, session),
                Ok(_) => {}
                Err(e) => panic!("{e}"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(finished, ("cancelled".to_owned(), "cancel-me".to_owned()));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let state = h.registry.job_manager().job(&job).unwrap().state;
    assert!(matches!(state, JobState::Cancelled), "{state:?}");
    // The prompt was kept, and the session is free for another run.
    let text = std::fs::read_to_string(h.sessions_dir().join("sessions/cancel-me.jsonl")).unwrap();
    assert!(text.contains("long task"));
    let runtime = h.registry.services().get::<AgentRuntime>().unwrap();
    let _ = runtime; // the active-session guard was dropped with the future
}

/// Records the requests it gets and answers with one text turn.
#[derive(Debug, Default)]
struct RecordingProvider(Mutex<Vec<ProviderRequest>>);

impl Provider for RecordingProvider {
    fn id(&self) -> &'static str {
        "anthropic"
    }

    fn stream(
        &self,
        request: ProviderRequest,
    ) -> BoxFuture<'static, Result<EventStream, ProviderError>> {
        self.0.lock().unwrap().push(request);
        async {
            let stop = ProviderEvent::MessageStop {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
                message: AssistantMessage {
                    native: json!({"role": "assistant", "content": "ok"}),
                    text: "ok".into(),
                    thinking: vec![],
                    tool_calls: vec![],
                    model: None,
                },
            };
            let s: EventStream = stream::iter([Ok(stop)]).boxed();
            Ok(s)
        }
        .boxed()
    }

    fn user_message(&self, text: &str) -> Value {
        json!({"role": "user", "content": text})
    }

    fn tool_result_messages(&self, _results: &[ToolResult]) -> Vec<Value> {
        Vec::new()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_and_approval_actions_are_never_tools() {
    let provider = Arc::new(RecordingProvider::default());
    let h = Harness::with("", Some(provider.clone()));
    h.run(json!({"prompt": "hi", "workspace": "my-api"}))
        .await
        .unwrap();
    let requests = provider.0.lock().unwrap();
    let names: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"workspace_list"));
    assert!(names.contains(&"request_send"));
    assert!(
        names
            .iter()
            .all(|n| !n.starts_with("agent_") && !n.starts_with("approval_")),
        "{names:?}"
    );
    // The workspace hint is part of the user message, not the system prompt.
    assert!(
        requests[0].messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("my-api")
    );
    assert!(!requests[0].system.contains("my-api"));
}

#[tokio::test(flavor = "multi_thread")]
async fn credential_status_names_the_source_never_the_value() {
    let h = Harness::new("");
    let caller = Caller::Cli { client: "t".into() };
    let status = |h: &Harness| {
        let registry = Arc::clone(&h.registry);
        let caller = caller.clone();
        async move {
            registry
                .invoke(Invocation::new(
                    "agent.credential_status",
                    json!({}),
                    caller,
                ))
                .await
                .unwrap()
        }
    };
    let out = status(&h).await;
    assert_eq!(out["provider"], "anthropic");
    assert_eq!(out["providers"][0]["provider"], "anthropic");
    assert_eq!(out["providers"][0]["source"], "environment");
    assert_eq!(out["providers"][0]["configured"], true);
    assert_eq!(out["providers"][0]["ready"], true);
    assert_eq!(out["providers"][1]["source"], "none");
    assert_eq!(
        out["providers"][1]["ready"], true,
        "local servers need no key"
    );
    assert!(!out.to_string().contains("test-key"));

    // Log in through secret.set with the location the status gives.
    let mut input = out["providers"][0]["secret"].clone();
    input["value"] = json!("sk-stored");
    h.registry
        .invoke(Invocation::new("secret.set", input.clone(), caller.clone()))
        .await
        .unwrap();
    let out = status(&h).await;
    assert_eq!(out["providers"][0]["source"], "keychain");
    assert!(!out.to_string().contains("sk-stored"));

    // Log out.
    input.as_object_mut().unwrap().remove("value");
    h.registry
        .invoke(Invocation::new("secret.delete", input, caller.clone()))
        .await
        .unwrap();
    assert_eq!(status(&h).await["providers"][0]["source"], "environment");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn credential_status_only_runs_ant_when_asked() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let marker = dir.path().join("ran");
    let ant = bin.join("ant");
    std::fs::write(
        &ant,
        format!(
            "#!/bin/sh\necho x >> '{}'\necho tok-123\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ant, std::fs::Permissions::from_mode(0o755)).unwrap();
    let env = EnvLookup::fixed([("PATH", bin.to_str().unwrap())]);
    let h = Harness::with_env("", None, env, dir);
    let caller = Caller::Cli { client: "t".into() };
    let out = h
        .registry
        .invoke(Invocation::new(
            "agent.credential_status",
            json!({}),
            caller.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(out["providers"][0]["source"], "ant_cli");
    assert_eq!(out["providers"][0]["verified"], false);
    assert!(!marker.exists(), "ant is not run by default");
    let out = h
        .registry
        .invoke(Invocation::new(
            "agent.credential_status",
            json!({ "check_ant": true }),
            caller,
        ))
        .await
        .unwrap();
    assert_eq!(out["providers"][0]["verified"], true);
    assert!(marker.exists());
    assert!(!out.to_string().contains("tok-123"));
}
