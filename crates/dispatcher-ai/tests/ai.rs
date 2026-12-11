//! The `prompt.*` and `eval.*` actions end to end, against wiremock servers
//! that replay Messages API streams. No real API calls, no keychain.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dispatcher_agent::EnvLookup;
use dispatcher_ai::AiOptions;
use dispatcher_ai::grade::JUDGE_SYSTEM;
use dispatcher_core::action::{
    ActionError, ActionSpec, ApprovalPolicy, Caller, Decision, ErrorCode, Invocation, Registry,
    SideEffect, Spawner,
};
use dispatcher_core::events::Event;
use dispatcher_core::{FsStore, MemorySecretStore, SecretKey, SecretStore, Workspace};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::broadcast;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// Agents (action-bound prompt tools) may read; anything else is denied.
struct ReadOnlyAgents;

impl ApprovalPolicy for ReadOnlyAgents {
    fn check(&self, caller: &Caller, spec: &ActionSpec, _input: &Value) -> Decision {
        match caller {
            Caller::Agent { .. } if spec.side_effect != SideEffect::Read => {
                Decision::Deny("agents may only read here".into())
            }
            _ => Decision::Allow,
        }
    }
}

struct Harness {
    registry: Arc<Registry>,
    events: broadcast::Receiver<Event>,
    root: TempDir,
    _config: TempDir,
}

impl Harness {
    async fn new(server: &MockServer) -> Self {
        let root = tempfile::tempdir().unwrap();
        let ws = Workspace::init(Arc::new(FsStore::new(root.path())), "AI test").unwrap();
        let workspace_id = ws.manifest().id.clone();
        std::fs::write(
            root.path().join("environments/dev.toml"),
            "name = \"Development\"\n\n[vars]\nproduct = \"Dispatcher\"\n\n[secrets]\napi_token = { description = \"x\" }\n",
        )
        .unwrap();
        let secrets = MemorySecretStore::new().with(
            SecretKey::new(&workspace_id, "dev", "api_token"),
            "tok-s3cret",
        );

        let config = tempfile::tempdir().unwrap();
        let config_path = config.path().join("agent.toml");
        std::fs::write(
            &config_path,
            format!("[anthropic]\nbase_url = \"{}\"\n", server.uri()),
        )
        .unwrap();

        let mut builder = Registry::builder().policy(ReadOnlyAgents);
        builder.insert_service::<Arc<dyn SecretStore>>(Arc::new(secrets));
        dispatcher_core::actions::register(&mut builder).unwrap();
        dispatcher_ai::register_with(
            &mut builder,
            AiOptions {
                config_path,
                env: EnvLookup::fixed([("ANTHROPIC_API_KEY", "test-key"), ("PATH", "")]),
            },
        )
        .unwrap();
        let registry = builder.build();
        let handle = tokio::runtime::Handle::current();
        let spawner: Arc<dyn Spawner> = Arc::new(move |job: BoxFuture<'static, ()>| {
            handle.spawn(job);
        });
        dispatcher_ai::bind(&registry, spawner);
        let events = registry.events().subscribe();
        let h = Self {
            registry,
            events,
            root,
            _config: config,
        };
        h.call(
            "workspace.open",
            json!({"path": h.root.path().display().to_string()}),
        )
        .await
        .unwrap();
        h
    }

    async fn call(&self, action: &str, input: Value) -> Result<Value, ActionError> {
        self.registry
            .invoke(Invocation::new(
                action,
                input,
                Caller::Cli {
                    client: "test".into(),
                },
            ))
            .await
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.root.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root.path().join(rel)).unwrap()
    }

    fn drain(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            out.push(e);
        }
        out
    }

    fn root(&self) -> &Path {
        self.root.path()
    }
}

// ------------------------------------------------------------- SSE replay

fn sse(events: &[Value]) -> ResponseTemplate {
    let body: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {}\n\n", e["type"].as_str().unwrap(), e))
        .collect();
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

fn text_turn(model: &str, text: &str) -> ResponseTemplate {
    let (a, b) = text.split_at(text.len() / 2);
    sse(&[
        json!({"type": "message_start", "message": {"model": model, "usage": {"input_tokens": 50, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": a}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": b}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 12}}),
        json!({"type": "message_stop"}),
    ])
}

fn tool_turn(id: &str, name: &str, input: &str) -> ResponseTemplate {
    sse(&[
        json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 60, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": input}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 8}}),
        json!({"type": "message_stop"}),
    ])
}

/// Answers by a function of the request body.
struct ByBody<F>(F);

impl<F> Respond for ByBody<F>
where
    F: Fn(&Value) -> ResponseTemplate + Send + Sync + 'static,
{
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        (self.0)(&body)
    }
}

async fn server_with<F>(f: F) -> MockServer
where
    F: Fn(&Value) -> ResponseTemplate + Send + Sync + 'static,
{
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ByBody(f))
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

/// Whether any message so far carries a tool result.
fn has_tool_result(body: &Value) -> bool {
    body["messages"].as_array().unwrap().iter().any(|m| {
        m["content"]
            .as_array()
            .is_some_and(|c| c.iter().any(|b| b["type"] == "tool_result"))
    })
}

const TRIAGE: &str = r#"# Triage prompt (hand-written comment)
name = "Triage"
model = "claude-sonnet-5-5"
system = "You triage tickets for {{product}}."

[params]
max_tokens = 512
effort = "low"

[vars]
ticket = "default ticket"

[[messages]]
role = "user"
content = "Ticket: {{ticket}}"
"#;

// ------------------------------------------------------------- files

#[tokio::test(flavor = "multi_thread")]
async fn prompt_files_round_trip_and_keep_comments() {
    let server = server_with(|_| text_turn("m", "x")).await;
    let mut h = Harness::new(&server).await;
    h.write("prompts/support/triage.toml", TRIAGE);
    h.write("prompts/broken.toml", "name = ");

    let list = h.call("prompt.list", json!({})).await.unwrap();
    assert_eq!(list["prompts"].as_array().unwrap().len(), 1);
    assert_eq!(list["prompts"][0]["id"], "support/triage");
    assert_eq!(list["prompts"][0]["model"], "claude-sonnet-5-5");
    assert_eq!(list["diagnostics"][0]["severity"], "error");
    assert!(
        list["diagnostics"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("broken.toml")
    );

    let got = h
        .call("prompt.get", json!({"id": "support/triage"}))
        .await
        .unwrap();
    assert_eq!(got["prompt"]["params"]["max_tokens"], 512);
    let rev = got["revision"].clone();

    // A no-op update is byte-identical.
    h.call(
        "prompt.update",
        json!({"id": "support/triage", "patch": {}, "expected_revision": rev}),
    )
    .await
    .unwrap();
    assert_eq!(h.read("prompts/support/triage.toml"), TRIAGE);

    // A change keeps the comment and key order.
    h.drain();
    let updated = h
        .call(
            "prompt.update",
            json!({"id": "support/triage", "patch": {"system": "Be brief."}, "expected_revision": rev}),
        )
        .await
        .unwrap();
    let text = h.read("prompts/support/triage.toml");
    assert!(text.starts_with("# Triage prompt (hand-written comment)\nname = \"Triage\""));
    assert!(text.contains("system = \"Be brief.\""));
    assert!(text.contains("[vars]\nticket = \"default ticket\""));
    assert!(h.drain().iter().any(|e| matches!(e,
        Event::WorkspaceChanged { path, .. } if path == "prompts/support/triage.toml")));

    // The old revision is now stale.
    let err = h
        .call(
            "prompt.update",
            json!({"id": "support/triage", "patch": {"name": "X"}, "expected_revision": rev}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert_eq!(
        err.details.unwrap()["current_revision"],
        updated["revision"]
    );

    // Create derives the id; a second one with the same name gets -2.
    let a = h
        .call(
            "prompt.create",
            json!({"folder": "support", "name": "Summarize Ticket"}),
        )
        .await
        .unwrap();
    assert_eq!(a["id"], "support/summarize-ticket");
    let b = h
        .call(
            "prompt.create",
            json!({"folder": "support", "name": "Summarize Ticket"}),
        )
        .await
        .unwrap();
    assert_eq!(b["id"], "support/summarize-ticket-2");
    assert!(
        h.root()
            .join("prompts/support/summarize-ticket-2.toml")
            .exists()
    );

    h.call("prompt.delete", json!({"id": "support/summarize-ticket-2"}))
        .await
        .unwrap();
    let err = h
        .call("prompt.get", json!({"id": "support/summarize-ticket-2"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

// ------------------------------------------------------------- prompt.run

#[tokio::test(flavor = "multi_thread")]
async fn run_records_request_usage_and_streams() {
    let server = server_with(|_| text_turn("claude-sonnet-5-5", "Billing question.")).await;
    let mut h = Harness::new(&server).await;
    h.write("prompts/support/triage.toml", TRIAGE);
    h.drain();

    let record = h
        .call(
            "prompt.run",
            json!({"id": "support/triage", "vars": {"ticket": "I was charged twice"}, "run_id": "run-1"}),
        )
        .await
        .unwrap();
    assert_eq!(record["run_id"], "run-1");
    assert_eq!(record["ok"], true);
    assert_eq!(record["text"], "Billing question.");
    assert_eq!(record["stop_reason"], "end_turn");
    assert_eq!(record["model"], "claude-sonnet-5-5");
    assert_eq!(record["model_used"], "claude-sonnet-5-5");
    assert_eq!(record["usage"]["input_tokens"], 50);
    assert_eq!(record["usage"]["output_tokens"], 12);
    assert!(record["ttft_ms"].is_u64());
    assert_eq!(record["turns"].as_array().unwrap().len(), 1);

    // The recorded request is the body that was sent.
    let sent = bodies(&server).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(record["turns"][0]["request"], sent[0]);
    assert_eq!(sent[0]["model"], "claude-sonnet-5-5");
    assert_eq!(sent[0]["max_tokens"], 512);
    assert_eq!(sent[0]["output_config"]["effort"], "low");
    assert!(sent[0].get("temperature").is_none());
    // {{product}} came from the default environment, {{ticket}} from the run.
    assert_eq!(
        sent[0]["system"][0]["text"],
        "You triage tickets for Dispatcher."
    );
    assert_eq!(
        sent[0]["messages"][0]["content"][0]["text"],
        "Ticket: I was charged twice"
    );

    let events = h.drain();
    let deltas: String = events
        .iter()
        .filter_map(|e| match e {
            Event::PromptRunDelta { run_id, text } if run_id == "run-1" => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, "Billing question.");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::PromptRunStarted { run_id, .. } if run_id == "run-1"))
    );
    assert!(events.iter().any(|e| matches!(e,
        Event::PromptRunFinished { run_id, ok: true, stop_reason, .. } if run_id == "run-1" && stop_reason == "end_turn")));

    // Kept in memory.
    let again = h
        .call("prompt.result", json!({"run_id": "run-1"}))
        .await
        .unwrap();
    assert_eq!(again, record);
    let runs = h
        .call("prompt.runs", json!({"prompt": "support/triage"}))
        .await
        .unwrap();
    assert_eq!(runs["runs"][0]["run_id"], "run-1");
    assert_eq!(runs["runs"][0]["preview"], "Billing question.");
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_variables_and_bad_prompts_are_invalid_input() {
    let server = server_with(|_| text_turn("m", "x")).await;
    let h = Harness::new(&server).await;
    let err = h
        .call(
            "prompt.run",
            json!({"prompt": {"messages": [{"role": "user", "content": "{{a}} and {{b}}"}]}}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert_eq!(err.details.unwrap()["missing"], json!(["a", "b"]));

    let err = h
        .call(
            "prompt.run",
            json!({"prompt": {"messages": [{"role": "assistant", "content": "prefill"}]}}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);

    let err = h
        .call("prompt.run", json!({"id": "nope"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    assert!(bodies(&server).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn secrets_are_masked_in_records_and_events() {
    let server = server_with(|_| text_turn("m", "Your token is tok-s3cret.")).await;
    let mut h = Harness::new(&server).await;
    h.drain();
    let record = h
        .call(
            "prompt.run",
            json!({"prompt": {"model": "claude-haiku-5-5", "messages": [{"role": "user", "content": "Use {{api_token}}"}]}, "env": "dev"}),
        )
        .await
        .unwrap();
    // The model saw the value...
    let sent = bodies(&server).await;
    assert_eq!(
        sent[0]["messages"][0]["content"][0]["text"],
        "Use tok-s3cret"
    );
    // ...but nothing Dispatcher returns or emits contains it.
    let text = record.to_string();
    assert!(!text.contains("tok-s3cret"), "{text}");
    assert!(text.contains("Use ••••"));
    assert_eq!(record["text"], "Your token is ••••.");
    for e in h.drain() {
        assert!(!serde_json::to_string(&e).unwrap().contains("tok-s3cret"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn provider_errors_fail_the_run_but_keep_the_record() {
    let server = server_with(|_| {
        ResponseTemplate::new(400).set_body_json(
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "bad model"}}),
        )
    })
    .await;
    let h = Harness::new(&server).await;
    let err = h
        .call(
            "prompt.run",
            json!({"prompt": {"messages": [{"role": "user", "content": "hi"}]}, "run_id": "bad-1"}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Failed);
    let details = err.details.unwrap();
    assert_eq!(details["kind"], "api_error");
    assert_eq!(details["run_id"], "bad-1");
    let record = h
        .call("prompt.result", json!({"run_id": "bad-1"}))
        .await
        .unwrap();
    assert_eq!(record["ok"], false);
    assert_eq!(record["stop_reason"], "error");
    assert_eq!(record["error"]["details"]["status"], 400);
}

// ------------------------------------------------------------- tool calls

#[tokio::test(flavor = "multi_thread")]
async fn canned_tool_results_continue_the_run() {
    let server = server_with(|body| {
        if has_tool_result(body) {
            text_turn("claude-opus-5-5", "Order 42 has shipped.")
        } else {
            tool_turn("toolu_1", "lookup_order", r#"{"id": "42"}"#)
        }
    })
    .await;
    let mut h = Harness::new(&server).await;
    h.drain();
    let record = h
        .call(
            "prompt.run",
            json!({"prompt": {
                "messages": [{"role": "user", "content": "Where is order 42?"}],
                "tools": [{
                    "name": "lookup_order",
                    "description": "Looks up an order",
                    "input_schema": "{\"type\": \"object\", \"properties\": {\"id\": {\"type\": \"string\"}}}",
                    "response": "{\"status\": \"shipped\"}"
                }]
            }}),
        )
        .await
        .unwrap();
    assert_eq!(record["stop_reason"], "end_turn");
    assert_eq!(record["text"], "Order 42 has shipped.");
    assert_eq!(record["turns"].as_array().unwrap().len(), 2);
    let call = &record["tool_calls"][0];
    assert_eq!(call["name"], "lookup_order");
    assert_eq!(call["input"], json!({"id": "42"}));
    assert_eq!(call["source"], "mock");
    assert_eq!(call["output"], json!({"status": "shipped"}));
    assert_eq!(call["is_error"], false);
    // Usage adds up over both calls.
    assert_eq!(record["usage"]["input_tokens"], 110);

    let sent = bodies(&server).await;
    assert_eq!(sent[0]["tools"][0]["name"], "lookup_order");
    let result_block = &sent[1]["messages"][2]["content"][0];
    assert_eq!(result_block["type"], "tool_result");
    assert_eq!(result_block["tool_use_id"], "toolu_1");
    assert_eq!(result_block["content"], "{\"status\": \"shipped\"}");
    assert!(h.drain().iter().any(|e| matches!(e,
        Event::PromptRunToolCall { name, .. } if name == "lookup_order")));
}

#[tokio::test(flavor = "multi_thread")]
async fn unanswered_tools_stop_for_inspection() {
    let server = server_with(|_| tool_turn("toolu_9", "search", r#"{"q": "refunds"}"#)).await;
    let h = Harness::new(&server).await;
    let record = h
        .call(
            "prompt.run",
            json!({"prompt": {
                "messages": [{"role": "user", "content": "Find refund docs"}],
                "tools": [{"name": "search"}]
            }}),
        )
        .await
        .unwrap();
    assert_eq!(record["ok"], true);
    assert_eq!(record["stop_reason"], "tool_use");
    assert_eq!(record["tool_calls"][0]["source"], "none");
    assert_eq!(record["tool_calls"][0]["input"], json!({"q": "refunds"}));
    assert_eq!(record["tool_calls"][0]["output"], Value::Null);
    assert_eq!(bodies(&server).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn action_tools_run_through_the_registry_as_an_agent() {
    let server = server_with(|body| {
        if has_tool_result(body) {
            text_turn("claude-opus-5-5", "One workspace.")
        } else if body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "create")
        {
            tool_turn("toolu_c", "create", r#"{"name": "x"}"#)
        } else {
            tool_turn("toolu_w", "workspaces", "{}")
        }
    })
    .await;
    let h = Harness::new(&server).await;
    let record = h
        .call(
            "prompt.run",
            json!({"prompt": {
                "messages": [{"role": "user", "content": "How many workspaces?"}],
                "tools": [{"name": "workspaces", "action": "workspace.list"}]
            }}),
        )
        .await
        .unwrap();
    let call = &record["tool_calls"][0];
    assert_eq!(call["source"], "action");
    assert_eq!(call["output"]["workspaces"][0]["name"], "AI test");
    // The action's own schema and description were offered.
    let sent = bodies(&server).await;
    assert_eq!(sent[0]["tools"][0]["input_schema"]["type"], "object");
    assert!(
        !sent[0]["tools"][0]["description"]
            .as_str()
            .unwrap()
            .is_empty()
    );

    // A write action is subject to the policy: the agent caller is denied,
    // and the model gets the error as the tool result.
    let record = h
        .call(
            "prompt.run",
            json!({"prompt": {
                "messages": [{"role": "user", "content": "Create a request"}],
                "tools": [{"name": "create", "action": "request.create"}]
            }}),
        )
        .await
        .unwrap();
    let call = &record["tool_calls"][0];
    assert_eq!(call["is_error"], true);
    assert_eq!(call["output"]["error"]["code"], "denied");
    assert!(!h.root().join("requests/x.toml").exists());
}

// ------------------------------------------------------------- compare

#[tokio::test(flavor = "multi_thread")]
async fn compare_runs_models_in_parallel_side_by_side() {
    let server = server_with(|body| {
        let model = body["model"].as_str().unwrap().to_owned();
        if model == "claude-broken" {
            return ResponseTemplate::new(404).set_body_json(
                json!({"type": "error", "error": {"type": "not_found_error", "message": "model not found"}}),
            );
        }
        text_turn(&model, &format!("answer from {model}")).set_delay(Duration::from_millis(400))
    })
    .await;
    let mut h = Harness::new(&server).await;
    h.write("prompts/support/triage.toml", TRIAGE);
    h.drain();
    let started = Instant::now();
    let out = h
        .call(
            "prompt.compare",
            json!({
                "id": "support/triage",
                "models": ["claude-haiku-5-5", "claude-sonnet-5-5", "anthropic:claude-opus-5-5", "claude-broken"],
                "group_id": "cmp-1"
            }),
        )
        .await
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1100),
        "three 400 ms calls took {elapsed:?}: not parallel"
    );
    assert_eq!(out["group_id"], "cmp-1");
    let runs = out["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 4);
    for (run, model) in
        runs.iter()
            .zip(["claude-haiku-5-5", "claude-sonnet-5-5", "claude-opus-5-5"])
    {
        assert_eq!(run["model"], model);
        assert_eq!(run["text"], format!("answer from {model}"));
        assert_eq!(run["group"], "cmp-1");
        assert_eq!(run["ok"], true);
    }
    assert_eq!(runs[3]["ok"], false);
    assert_eq!(runs[3]["error"]["details"]["status"], 404);

    let listed = h
        .call("prompt.runs", json!({"group": "cmp-1"}))
        .await
        .unwrap();
    assert_eq!(listed["runs"].as_array().unwrap().len(), 4);
    let started_events = h
        .drain()
        .into_iter()
        .filter(|e| matches!(e, Event::PromptRunStarted { group: Some(g), .. } if g == "cmp-1"))
        .count();
    assert_eq!(started_events, 4);
}

// ------------------------------------------------------------- evals

const EVAL: &str = r#"name = "Triage accuracy"
prompt = "support/triage"
models = ["claude-haiku-5-5"]
judge_model = "claude-sonnet-5-5"

[[assert]]
type = "not_contains"
value = "sorry"
case_sensitive = false

[[cases]]
name = "refund"
vars = { ticket = "I want my money back" }

[[cases.assert]]
type = "contains"
value = "refund"

[[cases.assert]]
type = "llm_judge"
rubric = "Classifies the ticket as a refund."

[[cases]]
name = "bug"
vars = { ticket = "The app crashes" }

[[cases.assert]]
type = "regex"
pattern = "^bug"
"#;

#[tokio::test(flavor = "multi_thread")]
async fn eval_runs_cases_and_grades_them() {
    let server = server_with(|body| {
        if body["system"][0]["text"] == JUDGE_SYSTEM {
            assert_eq!(body["model"], "claude-sonnet-5-5");
            return text_turn("claude-sonnet-5-5", "PASS\nIt says refund.");
        }
        let prompt = body["messages"][0]["content"][0]["text"].as_str().unwrap();
        if prompt.contains("money back") {
            text_turn("claude-haiku-5-5", "refund request")
        } else {
            text_turn("claude-haiku-5-5", "Sorry, a crash report.")
        }
    })
    .await;
    let mut h = Harness::new(&server).await;
    h.write("prompts/support/triage.toml", TRIAGE);
    h.write("evals/triage.toml", EVAL);

    let list = h.call("eval.list", json!({})).await.unwrap();
    assert_eq!(list["evals"][0]["id"], "triage");
    assert_eq!(list["evals"][0]["cases"], 2);
    h.drain();

    let result = h
        .call("eval.run", json!({"id": "triage", "eval_run_id": "ev-1"}))
        .await
        .unwrap();
    let summary = &result["summary"];
    assert_eq!(summary["total"], 2);
    assert_eq!(summary["passed"], 1);
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["errored"], 0);
    assert_eq!(summary["ok"], false);
    assert_eq!(summary["pass_rate"], 0.5);

    let refund = &result["results"][0];
    assert_eq!(refund["case"], "refund");
    assert_eq!(refund["model"], "claude-haiku-5-5");
    assert_eq!(refund["passed"], true);
    let kinds: Vec<&str> = refund["assertions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["not_contains", "contains", "llm_judge"]);
    assert_eq!(refund["assertions"][2]["message"], "It says refund.");

    let bug = &result["results"][1];
    assert_eq!(bug["passed"], false);
    assert_eq!(bug["assertions"][0]["passed"], false); // "Sorry"
    assert_eq!(bug["assertions"][1]["passed"], false); // regex
    // Judge tokens are counted.
    assert_eq!(summary["usage"]["input_tokens"], 150);

    let finished: Vec<(String, bool)> = h
        .drain()
        .into_iter()
        .filter_map(|e| match e {
            Event::EvalCaseFinished {
                eval_run_id,
                case,
                passed,
                ..
            } if eval_run_id == "ev-1" => Some((case, passed)),
            _ => None,
        })
        .collect();
    assert_eq!(finished.len(), 2);

    let stored = h
        .call("eval.result", json!({"eval_run_id": "ev-1"}))
        .await
        .unwrap();
    assert_eq!(stored, result);

    // Models can be overridden; a missing variable fails before any call.
    h.write(
        "evals/broken.toml",
        "prompt = \"support/triage\"\n[[cases]]\nvars = { other = \"x\" }\n",
    );
    h.write(
        "prompts/support/triage.toml",
        &TRIAGE.replace("ticket = \"default ticket\"\n", ""),
    );
    let calls_before = bodies(&server).await.len();
    let err = h
        .call("eval.run", json!({"id": "broken"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert!(err.message.contains("case-1"), "{}", err.message);
    assert_eq!(bodies(&server).await.len(), calls_before);
}
