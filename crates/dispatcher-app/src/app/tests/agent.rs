//! The agent panel and approval cards against an embedded host with
//! interactive approvals and a wiremock Anthropic server replaying SSE (no
//! real API, no keychain).

use std::sync::{Arc, Mutex};

use dispatcher_agent::{AgentOptions, EnvLookup};
use dispatcher_core::action::{Caller, InteractivePolicy, Invocation, RegistryError};
use dispatcher_core::secrets::SecretKey;
use dispatcher_host::ApprovalMode;
use serde_json::Value;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;
use crate::transcript::{EndNote, Row, ToolState};

fn sse(events: &[Value]) -> ResponseTemplate {
    let body: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

fn turn(blocks: Vec<Value>, stop_reason: &str) -> ResponseTemplate {
    let mut events = vec![
        json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 10, "output_tokens": 1}}}),
    ];
    events.extend(blocks);
    events.push(json!({"type": "message_delta", "delta": {"stop_reason": stop_reason}, "usage": {"output_tokens": 5}}));
    events.push(json!({"type": "message_stop"}));
    sse(&events)
}

fn text_turn(text: &str) -> ResponseTemplate {
    turn(
        vec![
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
            json!({"type": "content_block_stop", "index": 0}),
        ],
        "end_turn",
    )
}

/// The scripted model: call `request_create` (unless `answer_only`), then
/// answer with `answer`. Records the `x-api-key` of every request.
struct Script {
    calls: Mutex<usize>,
    answer: &'static str,
    answer_only: bool,
    keys: Arc<Mutex<Vec<String>>>,
}

impl Script {
    fn new(answer: &'static str) -> Self {
        Self {
            calls: Mutex::new(0),
            answer,
            answer_only: false,
            keys: Arc::default(),
        }
    }
}

impl Respond for Script {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        if let Some(key) = request.headers.get("x-api-key") {
            self.keys
                .lock()
                .unwrap()
                .push(key.to_str().unwrap_or_default().to_owned());
        }
        let mut n = self.calls.lock().unwrap();
        *n += 1;
        if *n == 1 && !self.answer_only {
            turn(
                vec![
                    json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_c", "name": "request_create", "input": {}}}),
                    json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"name\": \"Agent Made\"}"}}),
                    json!({"type": "content_block_stop", "index": 0}),
                ],
                "tool_use",
            )
        } else {
            text_turn(self.answer)
        }
    }
}

struct AgentHarness<'a> {
    host: Host,
    app: Entity<DispatcherApp>,
    cx: &'a mut VisualTestContext,
    dir: tempfile::TempDir,
    /// `x-api-key` headers the model server saw.
    keys: Arc<Mutex<Vec<String>>>,
    /// The agent's config and sessions.
    _state: tempfile::TempDir,
    _server: MockServer,
    _runtime: tokio::runtime::Runtime,
}

/// The app on a copy of `basic`, the agent pointed at a wiremock server
/// replaying `script`. `api_key: false` leaves no credential anywhere.
fn open_agent(cx: &mut TestAppContext, script: Script, api_key: bool) -> AgentHarness<'_> {
    cx.executor().allow_parking();
    cx.update(init);
    // Settings → Advanced → "Show built-in agent".
    cx.update(|cx| cx.set_global(crate::app::ShowAgent(true)));
    let keys = script.keys.clone();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime.block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(script)
            .mount(&server)
            .await;
        server
    });
    let dir = fixture();
    let state = tempfile::tempdir().unwrap();
    let config_path = state.path().join("agent.toml");
    std::fs::write(
        &config_path,
        format!("[anthropic]\nbase_url = \"{}\"\n", server.uri()),
    )
    .unwrap();
    let env: Vec<(&str, &str)> = if api_key {
        vec![("ANTHROPIC_API_KEY", "test-key"), ("PATH", "")]
    } else {
        vec![("PATH", "")]
    };
    let options = AgentOptions {
        sessions_dir: state.path().join("sessions"),
        config_path,
        env: EnvLookup::fixed(env),
    };
    // Memory secrets: the real `secret.set` stores there, and the agent
    // reads its key from there first.
    let host = Host::builder()
        .memory_secrets()
        .http(false)
        .worker_threads(2)
        .policy(InteractivePolicy::new())
        .approvals(ApprovalMode::Interactive)
        .agent(false)
        .module(move |b| -> Result<(), RegistryError> {
            dispatcher_agent::register_with(b, options)
        })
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
    wait_long(cx, |cx| {
        app.read_with(cx, |app, cx| {
            app.request_editor.read(cx).request_id().is_some()
        })
    });
    app.update_in(cx, |app, window, cx| {
        app.toggle_agent_panel(&ToggleAgentPanel, window, cx);
    });
    cx.run_until_parked();
    AgentHarness {
        host,
        app,
        cx,
        dir,
        keys,
        _state: state,
        _server: server,
        _runtime: runtime,
    }
}

/// [`wait_until`] with room for a whole agent run in a debug build.
fn wait_long(cx: &mut VisualTestContext, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    for _ in 0..1500 {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for the agent");
}

impl AgentHarness<'_> {
    fn rows(&mut self) -> Vec<Row> {
        self.app.read_with(self.cx, |app, cx| {
            app.agent_panel.read(cx).transcript.rows.clone()
        })
    }

    fn pending(&mut self) -> usize {
        self.app
            .read_with(self.cx, |app, cx| app.approvals.read(cx).count())
    }

    /// Types `prompt` into the panel and presses Enter.
    fn ask(&mut self, prompt: &str) {
        let focus = self
            .app
            .read_with(self.cx, |app, cx| app.agent_panel.read(cx).prompt_focus(cx));
        self.cx.update(|window, cx| focus.focus(window, cx));
        self.cx.simulate_input(prompt);
        self.cx.simulate_keystrokes("enter");
    }

    fn wait_for_approval(&mut self) {
        let app = self.app.clone();
        wait_long(self.cx, |cx| {
            app.read_with(cx, |app, cx| app.approvals.read(cx).count() == 1)
        });
        // The tool card says it is waiting.
        let app = self.app.clone();
        wait_long(self.cx, |cx| {
            app.read_with(cx, |app, cx| {
                app.agent_panel.read(cx).transcript.rows.iter().any(|r| {
                    matches!(
                        r,
                        Row::Tool {
                            state: ToolState::WaitingApproval(_),
                            ..
                        }
                    )
                })
            })
        });
    }

    fn wait_for_answer(&mut self, answer: &str) {
        let app = self.app.clone();
        wait_long(self.cx, |cx| {
            app.read_with(cx, |app, cx| {
                let panel = app.agent_panel.read(cx);
                !panel.is_running()
                    && panel
                        .transcript
                        .rows
                        .iter()
                        .any(|r| *r == Row::Assistant(answer.to_owned()))
            })
        });
    }

    fn tool_state(&mut self) -> ToolState {
        self.rows()
            .into_iter()
            .find_map(|r| match r {
                Row::Tool { state, .. } => Some(state),
                _ => None,
            })
            .unwrap()
    }
}

fn primary(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("cmd-{key}")
    } else {
        format!("ctrl-{key}")
    }
}

#[gpui::test]
fn allow_once_runs_the_tool_and_the_sidebar_updates(cx: &mut TestAppContext) {
    let mut h = open_agent(cx, Script::new("Created it."), true);
    h.ask("Create a request called Agent Made");
    h.wait_for_approval();
    assert_eq!(
        h.rows()[0],
        Row::User("Create a request called Agent Made".into())
    );
    let caller = h.app.read_with(h.cx, |app, cx| {
        app.approvals.read(cx).pending()[0].caller.clone()
    });
    let session = h.app.read_with(h.cx, |app, cx| {
        app.agent_panel.read(cx).session().map(str::to_owned)
    });
    assert_eq!(
        caller,
        Caller::Agent {
            session: session.unwrap()
        }
    );

    // Focus the card and press ⌘↵: allow once.
    let focus = h.app.read_with(h.cx, |app, cx| {
        app.approvals.read(cx).first_focus().unwrap()
    });
    h.cx.update(|window, cx| focus.focus(window, cx));
    h.cx.simulate_keystrokes(&primary("enter"));

    h.wait_for_answer("Created it.");
    assert!(matches!(h.tool_state(), ToolState::Done { ok: true, .. }));
    assert_eq!(h.pending(), 0);
    let sent = h
        .app
        .read_with(h.cx, |app, cx| app.approvals.read(cx).sent.clone());
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].1,
        dispatcher_core::action::ApprovalDecision::AllowOnce
    );
    assert!(h.dir.path().join("requests/agent-made.toml").exists());

    // The agent's write emitted RequestChanged: the sidebar shows it.
    let app = h.app.clone();
    wait_long(h.cx, |cx| {
        app.read_with(cx, |app, cx| {
            app.sidebar
                .read(cx)
                .request_ids()
                .iter()
                .any(|id| id == "agent-made")
        })
    });
    // And the session is listed.
    let app = h.app.clone();
    wait_long(h.cx, |cx| {
        app.read_with(cx, |app, cx| app.agent_panel.read(cx).sessions().len() == 1)
    });
}

#[gpui::test]
fn deny_marks_the_tool_failed_and_the_agent_answers(cx: &mut TestAppContext) {
    let mut h = open_agent(cx, Script::new("Understood, I did not create it."), true);
    h.ask("Create a request called Agent Made");
    h.wait_for_approval();
    let id = h.app.read_with(h.cx, |app, cx| {
        app.approvals.read(cx).pending()[0].approval_id.clone()
    });
    let approvals = h.app.read_with(h.cx, |app, _| app.approvals.clone());
    approvals.update_in(h.cx, |a, window, cx| {
        a.respond(
            &id,
            dispatcher_core::action::ApprovalDecision::Deny,
            window,
            cx,
        );
    });
    h.wait_for_answer("Understood, I did not create it.");
    assert!(matches!(h.tool_state(), ToolState::Done { ok: false, .. }));
    assert!(!h.dir.path().join("requests/agent-made.toml").exists());
    assert_eq!(h.pending(), 0);
}

#[gpui::test]
fn a_card_answered_elsewhere_goes_away(cx: &mut TestAppContext) {
    let mut h = open_agent(cx, Script::new("Created it."), true);
    h.ask("Create a request called Agent Made");
    h.wait_for_approval();
    let id = h.app.read_with(h.cx, |app, cx| {
        app.approvals.read(cx).pending()[0].approval_id.clone()
    });
    // `dispatch approvals` in a terminal answers first.
    let respond = h.host.invoke(Invocation::new(
        "approval.respond",
        json!({ "approval_id": id, "decision": "allow_once" }),
        Caller::Cli {
            client: "terminal".into(),
        },
    ));
    futures::executor::block_on(respond).unwrap();
    let app = h.app.clone();
    wait_long(h.cx, |cx| {
        app.read_with(cx, |app, cx| app.approvals.read(cx).count() == 0)
    });
    h.wait_for_answer("Created it.");
    // This window never answered.
    let sent = h
        .app
        .read_with(h.cx, |app, cx| app.approvals.read(cx).sent.clone());
    assert!(sent.is_empty());
}

#[gpui::test]
fn missing_credentials_show_setup_steps_and_a_key_can_be_stored(cx: &mut TestAppContext) {
    let script = Script {
        answer_only: true,
        ..Script::new("Hello back.")
    };
    let mut h = open_agent(cx, script, false);
    h.ask("Hello");
    let app = h.app.clone();
    wait_long(h.cx, |cx| {
        app.read_with(cx, |app, cx| {
            let panel = app.agent_panel.read(cx);
            !panel.is_running()
                && panel.transcript.rows.last() == Some(&Row::End(EndNote::NoCredentials))
        })
    });
    let lines = EndNote::NoCredentials.lines();
    assert!(lines[0].contains("ant auth login") && lines[1].contains("ANTHROPIC_API_KEY"));

    // "Set API key…" stores the key through `secret.set` as the UI.
    let panel = h.app.read_with(h.cx, |app, _| app.agent_panel.clone());
    panel.update_in(h.cx, |p, window, cx| {
        p.save_api_key(" sk-ant-test ".into(), window, cx);
    });
    let app = h.app.clone();
    wait_long(h.cx, |cx| {
        app.read_with(cx, |app, _| {
            app.notices
                .iter()
                .any(|n| n == "API key saved to the keychain")
        })
    });
    // Stored, trimmed, where the agent reads it.
    let key = SecretKey {
        workspace_id: "providers".into(),
        environment: "api-key".into(),
        name: "anthropic".into(),
    };
    let stored = h.host.secrets().get(&key).unwrap().unwrap();
    assert_eq!(stored.expose(), "sk-ant-test");
    assert_eq!(key, dispatcher_agent::credentials::secret_key("anthropic"));
    // The key is never echoed in a notice.
    let notices = h.app.read_with(h.cx, |app, _| app.notices.clone());
    assert!(notices.iter().all(|n| !n.contains("sk-ant-test")));

    // The next run picks it up.
    h.ask("Hello again");
    h.wait_for_answer("Hello back.");
    assert_eq!(*h.keys.lock().unwrap(), ["sk-ant-test"]);
}

#[test]
fn key_storage_errors_read_as_unavailable() {
    use crate::agent_panel::api_key_error;
    use dispatcher_core::action::ActionError;
    let unavailable = "Cannot save the API key: secret storage unavailable";
    // A backend without `secret.set`, and a store that cannot save.
    assert_eq!(
        api_key_error(&ActionError::not_found("unknown action secret.set")),
        unavailable
    );
    assert_eq!(
        api_key_error(&ActionError::unsupported("env-only secrets")),
        unavailable
    );
    assert_eq!(
        api_key_error(&ActionError::failed("keychain locked")),
        "Cannot save the API key: Error: failed: keychain locked"
    );
}

#[gpui::test]
fn cmd_i_toggles_the_agent_panel(cx: &mut TestAppContext) {
    let h = open(cx);
    assert!(!h.app.read_with(h.cx, |app, _| app.agent_visible));
    let focus = h.app.read_with(h.cx, |app, _| app.focus_handle.clone());
    h.cx.update(|window, cx| focus.focus(window, cx));
    // The built-in agent is parked: hidden by default, ⌘I does nothing.
    h.cx.simulate_keystrokes(&primary("i"));
    assert!(!h.app.read_with(h.cx, |app, _| app.agent_visible));
    // Settings → Advanced → "Show built-in agent".
    h.cx.update(|_, cx| cx.set_global(crate::app::ShowAgent(true)));
    h.cx.simulate_keystrokes(&primary("i"));
    assert!(h.app.read_with(h.cx, |app, _| app.agent_visible));
}
