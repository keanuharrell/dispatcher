//! The prompt playground against an embedded host whose AI module points at
//! a wiremock Anthropic server (no real API, no keychain).

use dispatcher_agent::EnvLookup;
use dispatcher_ai::AiOptions;
use dispatcher_core::action::RegistryError;
use serde_json::Value;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;

/// Answers `[model] <system> / <user text>`.
struct Echo;

impl Respond for Echo {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let model = body["model"].as_str().unwrap_or_default();
        let system = body["system"][0]["text"].as_str().unwrap_or_default();
        let user = body["messages"][0]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        let text = format!("[{model}] {system} / {user}");
        let events = [
            json!({"type": "message_start", "message": {"model": model, "usage": {"input_tokens": 20, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 6}}),
            json!({"type": "message_stop"}),
        ];
        let body: String = events
            .iter()
            .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
            .collect();
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(body)
    }
}

const PROMPT: &str = "# kept\nname = \"Greet\"\nmodel = \"claude-haiku-5-5\"\nsystem = \"Be kind.\"\n\n[[messages]]\nrole = \"user\"\ncontent = \"Hi {{who}}\"\n";

#[gpui::test]
fn playground_runs_and_compares_prompts(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    cx.update(init);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime.block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(Echo)
            .mount(&server)
            .await;
        server
    });
    let dir = fixture();
    std::fs::create_dir_all(dir.path().join("prompts")).unwrap();
    std::fs::write(dir.path().join("prompts/greet.toml"), PROMPT).unwrap();
    let state = tempfile::tempdir().unwrap();
    let config_path = state.path().join("agent.toml");
    std::fs::write(
        &config_path,
        format!("[anthropic]\nbase_url = \"{}\"\n", server.uri()),
    )
    .unwrap();
    let options = AiOptions {
        config_path,
        env: EnvLookup::fixed([("ANTHROPIC_API_KEY", "test-key"), ("PATH", "")]),
    };
    let host = Host::builder()
        .memory_secrets()
        .http(false)
        .agent(false)
        .ai(false)
        .worker_threads(2)
        .module(move |b| -> Result<(), RegistryError> { dispatcher_ai::register_with(b, options) })
        .build()
        .unwrap();
    let api = Api::embedded(Arc::new(host.clone()), "test");
    let path = dir.path().to_owned();
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let app_slot = slot.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let app = cx.new(|cx| {
            let mut app = DispatcherApp::new(api, false, window, cx);
            app.open_workspace(path, window, cx);
            app
        });
        *app_slot.borrow_mut() = Some(app.clone());
        ui::Root::new(app, window, cx)
    });
    let app: Entity<DispatcherApp> = slot.borrow_mut().take().unwrap();
    app.update_in(cx, |app, window, cx| {
        app.toggle_playground(&TogglePlayground, window, cx);
    });
    let playground = app.read_with(cx, |app, _| app.playground.clone());
    wait_until(cx, |cx| {
        playground.read_with(cx, |p, _| p.loaded_id() == Some("greet"))
    });
    assert_eq!(
        playground.read_with(cx, |p, _| p.prompt_ids().to_vec()),
        ["greet"]
    );

    // Edit the system prompt and run: the edit is saved first (keeping the
    // file's comment), then the run streams in.
    playground.update_in(cx, |p, window, cx| {
        p.set_texts(Some("Be brief."), Some("who=Ada"), None, window, cx);
        p.run(false, window, cx);
    });
    wait_until(cx, |cx| {
        playground.read_with(cx, |p, _| {
            p.runs().views.len() == 1 && p.runs().views[0].record.is_some()
        })
    });
    let view = playground.read_with(cx, |p, _| p.runs().views[0].clone());
    assert_eq!(view.text, "[claude-haiku-5-5] Be brief. / Hi Ada");
    assert_eq!(view.ok, Some(true));
    assert_eq!(
        view.stats().unwrap(),
        format!(
            "end_turn · {} ms · ttft {} ms · 20 in / 6 out",
            view.record.as_ref().unwrap().latency_ms,
            view.record.as_ref().unwrap().ttft_ms.unwrap()
        )
    );
    let saved = std::fs::read_to_string(dir.path().join("prompts/greet.toml")).unwrap();
    assert!(saved.starts_with("# kept\n"), "{saved}");
    assert!(saved.contains("system = \"Be brief.\""), "{saved}");

    // Compare two models side by side.
    playground.update_in(cx, |p, window, cx| {
        p.set_texts(
            None,
            None,
            Some("claude-haiku-5-5, anthropic:claude-opus-5-5"),
            window,
            cx,
        );
        p.run(true, window, cx);
    });
    wait_until(cx, |cx| {
        playground.read_with(cx, |p, _| {
            p.runs().views.len() == 2 && p.runs().views.iter().all(|v| v.record.is_some())
        })
    });
    let views = playground.read_with(cx, |p, _| p.runs().views.clone());
    assert_eq!(views[0].text, "[claude-haiku-5-5] Be brief. / Hi Ada");
    assert_eq!(views[1].text, "[claude-opus-5-5] Be brief. / Hi Ada");
    assert_eq!(views[1].requested, "anthropic:claude-opus-5-5");
    drop(host);
}
