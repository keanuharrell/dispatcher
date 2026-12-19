//! The approval flow: `InteractivePolicy`, `ApprovalBroker` and the
//! `approval.*` actions, through the registry pipeline.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use dispatcher_core::action::{
    Action, ActionContext, ActionError, ActionSpec, ApprovalBroker, ApprovalOutcome,
    ApprovalPolicy, Caller, CancellationToken, Decision, ErrorCode, InteractivePolicy, Invocation,
    NO_RESPONDER_MESSAGE, PolicyFileError, REDACTED, Registry, SideEffect, glob_matches,
};
use dispatcher_core::actions::{
    ListApprovals, ListApprovalsOutput, ListGrantsOutput, RespondApprovalOutput,
};
use dispatcher_core::events::Event;
use futures::executor::block_on;
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(5);

fn ui() -> Caller {
    Caller::Ui {
        client: "window-1".into(),
    }
}

fn agent(session: &str) -> Caller {
    Caller::Agent {
        session: session.into(),
    }
}

fn mcp(client: &str) -> Caller {
    Caller::Mcp {
        client: client.into(),
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct NoteInput {
    text: String,
    #[serde(default)]
    api_token: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct NoteOutput {
    saved: String,
}

/// A `write` action: agents must be asked.
struct Note;

impl Action for Note {
    const ID: &'static str = "test.note";
    const TITLE: &'static str = "Note";
    const DESCRIPTION: &'static str = "Saves a note.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = NoteInput;
    type Output = NoteOutput;

    fn run(
        &self,
        _cx: ActionContext,
        input: NoteInput,
    ) -> BoxFuture<'static, Result<NoteOutput, ActionError>> {
        async move { Ok(NoteOutput { saved: input.text }) }.boxed()
    }
}

/// A `read` action: agents may run it.
struct Peek;

impl Action for Peek {
    const ID: &'static str = "test.peek";
    const TITLE: &'static str = "Peek";
    const DESCRIPTION: &'static str = "Reads a note.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = NoteInput;
    type Output = NoteOutput;

    fn run(
        &self,
        _cx: ActionContext,
        input: NoteInput,
    ) -> BoxFuture<'static, Result<NoteOutput, ActionError>> {
        async move { Ok(NoteOutput { saved: input.text }) }.boxed()
    }
}

fn registry_with(broker: Option<ApprovalBroker>) -> Arc<Registry> {
    let mut b = Registry::builder().policy(InteractivePolicy::new());
    if let Some(broker) = broker {
        b = b.approvals(broker);
    }
    dispatcher_core::actions::register(&mut b).unwrap();
    b.register(Note).unwrap().register(Peek).unwrap();
    b.build()
}

fn registry() -> Arc<Registry> {
    registry_with(Some(ApprovalBroker::interactive()))
}

fn invoke(
    reg: &Registry,
    action: &str,
    input: Value,
    caller: Caller,
) -> Result<Value, ActionError> {
    block_on(reg.invoke(Invocation::new(action, input, caller)))
}

/// Runs an invocation on its own thread (it may block waiting for approval).
fn spawn(reg: &Arc<Registry>, inv: Invocation) -> JoinHandle<Result<Value, ActionError>> {
    let reg = Arc::clone(reg);
    std::thread::spawn(move || block_on(reg.invoke(inv)))
}

fn note(caller: Caller) -> Invocation {
    Invocation::new(
        "test.note",
        json!({"text": "hi", "api_token": "s3cret"}),
        caller,
    )
}

/// The next event matching `pred`, within [`WAIT`].
fn next_event(rx: &mut broadcast::Receiver<Event>, pred: impl Fn(&Event) -> bool) -> Event {
    let deadline = Instant::now() + WAIT;
    loop {
        match rx.try_recv() {
            Ok(event) if pred(&event) => return event,
            Ok(_) => {}
            Err(broadcast::error::TryRecvError::Empty) => {
                assert!(Instant::now() < deadline, "timed out waiting for an event");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("event bus: {e}"),
        }
    }
}

fn requested_id(rx: &mut broadcast::Receiver<Event>) -> (String, Event) {
    let event = next_event(rx, |e| matches!(e, Event::ApprovalRequested { .. }));
    let Event::ApprovalRequested { approval_id, .. } = &event else {
        unreachable!()
    };
    (approval_id.clone(), event)
}

fn respond(reg: &Registry, id: &str, decision: &str, reason: Option<&str>) -> Value {
    let mut input = json!({ "approval_id": id, "decision": decision });
    if let Some(reason) = reason {
        input["reason"] = json!(reason);
    }
    invoke(reg, "approval.respond", input, ui()).unwrap()
}

fn pending(reg: &Registry) -> ListApprovalsOutput {
    serde_json::from_value(invoke(reg, "approval.list", json!({}), ui()).unwrap()).unwrap()
}

#[test]
fn allow_once_completes_the_waiting_invocation() {
    let reg = registry();
    let mut rx = reg.events().subscribe();
    let waiting = spawn(&reg, note(agent("s1")));

    let (id, event) = requested_id(&mut rx);
    let Event::ApprovalRequested {
        caller,
        action,
        summary,
        input,
        created_ms,
        expires_ms,
        invocation_id,
        ..
    } = event
    else {
        unreachable!()
    };
    assert!(invocation_id.is_some());
    assert_eq!(caller, agent("s1"));
    assert_eq!(action, "test.note");
    assert!(summary.contains("test.note"), "{summary}");
    assert_eq!(input, json!({"text": "hi", "api_token": REDACTED}));
    assert_eq!(expires_ms - created_ms, 600_000);

    let listed = pending(&reg);
    assert_eq!(listed.approvals.len(), 1);
    assert_eq!(listed.approvals[0].approval_id, id);

    let out: RespondApprovalOutput =
        serde_json::from_value(respond(&reg, &id, "allow_once", None)).unwrap();
    assert_eq!(out.action, "test.note");
    assert_eq!(out.caller, agent("s1"));

    let result = waiting.join().unwrap().unwrap();
    assert_eq!(result, json!({"saved": "hi"}));
    let resolved = next_event(&mut rx, |e| matches!(e, Event::ApprovalResolved { .. }));
    assert_eq!(
        resolved,
        Event::ApprovalResolved {
            approval_id: id.clone(),
            caller: agent("s1"),
            action: "test.note".into(),
            decision: ApprovalOutcome::AllowOnce,
            by: Some(ui()),
            reason: None,
            invocation_id,
        }
    );
    assert!(pending(&reg).approvals.is_empty());

    // allow_once is not remembered.
    let again = spawn(&reg, note(agent("s1")));
    let (id, _) = requested_id(&mut rx);
    respond(&reg, &id, "deny", None);
    assert_eq!(again.join().unwrap().unwrap_err().code, ErrorCode::Denied);

    // Answering twice is not_found.
    let err = invoke(
        &reg,
        "approval.respond",
        json!({"approval_id": id, "decision": "allow_once"}),
        ui(),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

#[test]
fn deny_fails_with_the_reason() {
    let reg = registry();
    let mut rx = reg.events().subscribe();
    let waiting = spawn(&reg, note(mcp("claude")));
    let (id, _) = requested_id(&mut rx);
    respond(&reg, &id, "deny", Some("not on prod"));
    let err = waiting.join().unwrap().unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(err.message.contains("not on prod"), "{}", err.message);
    let resolved = next_event(&mut rx, |e| matches!(e, Event::ApprovalResolved { .. }));
    assert!(matches!(
        resolved,
        Event::ApprovalResolved { decision: ApprovalOutcome::Deny, reason: Some(ref r), .. } if r == "not on prod"
    ));
}

#[test]
fn unanswered_approvals_expire_as_denied() {
    let reg = registry_with(Some(
        ApprovalBroker::interactive().with_timeout(Duration::from_millis(50)),
    ));
    let mut rx = reg.events().subscribe();
    let err = invoke(&reg, "test.note", json!({"text": "x"}), agent("s")).unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(err.message.contains("expired"), "{}", err.message);
    assert!(
        err.message.contains("dispatch approvals watch"),
        "{}",
        err.message
    );
    let resolved = next_event(&mut rx, |e| matches!(e, Event::ApprovalResolved { .. }));
    assert!(matches!(
        resolved,
        Event::ApprovalResolved {
            decision: ApprovalOutcome::Expired,
            by: None,
            ..
        }
    ));
    assert!(pending(&reg).approvals.is_empty());
}

/// Asks agents with a grant scoped by the input's `text` (`"never"`: not
/// grantable).
struct ScopedPolicy;

impl ApprovalPolicy for ScopedPolicy {
    fn check(&self, caller: &Caller, _: &ActionSpec, input: &Value) -> Decision {
        if matches!(caller, Caller::Ui { .. }) {
            return Decision::Allow;
        }
        let text = input["text"].as_str().unwrap_or_default().to_owned();
        Decision::AskScoped {
            prompt: format!("note {text}?"),
            scope: (text != "never").then_some(text),
        }
    }
}

#[test]
fn scoped_grants_cover_only_their_key() {
    let mut b = Registry::builder()
        .policy(ScopedPolicy)
        .approvals(ApprovalBroker::interactive());
    dispatcher_core::actions::register(&mut b).unwrap();
    b.register(Note).unwrap();
    let reg = b.build();
    let mut rx = reg.events().subscribe();
    let call = |text: &str| Invocation::new("test.note", json!({"text": text}), agent("s1"));

    let waiting = spawn(&reg, call("docs.rs"));
    let (id, event) = requested_id(&mut rx);
    let Event::ApprovalRequested {
        grantable,
        grant_scope,
        ..
    } = &event
    else {
        unreachable!()
    };
    assert!(*grantable);
    assert_eq!(grant_scope.as_deref(), Some("docs.rs"));
    respond(&reg, &id, "allow_session", None);
    waiting.join().unwrap().unwrap();

    // The same key: no prompt.
    block_on(reg.invoke(call("docs.rs"))).unwrap();
    let grants: ListGrantsOutput =
        serde_json::from_value(invoke(&reg, "approval.grants", json!({}), ui()).unwrap()).unwrap();
    assert_eq!(grants.grants[0].scope.as_deref(), Some("docs.rs"));

    // Another key is asked.
    let other = spawn(&reg, call("bank.com"));
    let (id, _) = requested_id(&mut rx);
    respond(&reg, &id, "deny", None);
    assert_eq!(other.join().unwrap().unwrap_err().code, ErrorCode::Denied);

    // Not grantable: allow_session is allow_once, and the next call asks.
    let waiting = spawn(&reg, call("never"));
    let (id, event) = requested_id(&mut rx);
    assert!(matches!(
        event,
        Event::ApprovalRequested {
            grantable: false,
            ..
        }
    ));
    let answered = respond(&reg, &id, "allow_session", None);
    assert_eq!(answered["decision"], "allow_once");
    waiting.join().unwrap().unwrap();
    let again = spawn(&reg, call("never"));
    let (id, _) = requested_id(&mut rx);
    respond(&reg, &id, "allow_once", None);
    again.join().unwrap().unwrap();
    let grants: ListGrantsOutput =
        serde_json::from_value(invoke(&reg, "approval.grants", json!({}), ui()).unwrap()).unwrap();
    assert_eq!(grants.grants.len(), 1);
}

#[test]
fn allow_session_is_remembered_until_revoked() {
    let reg = registry();
    let mut rx = reg.events().subscribe();
    let waiting = spawn(&reg, note(agent("s1")));
    let (id, _) = requested_id(&mut rx);
    respond(&reg, &id, "allow_session", None);
    waiting.join().unwrap().unwrap();

    // Same caller and action: no prompt (this would block otherwise).
    invoke(&reg, "test.note", json!({"text": "2"}), agent("s1")).unwrap();
    assert!(
        !std::iter::from_fn(|| rx.try_recv().ok())
            .any(|e| matches!(e, Event::ApprovalRequested { .. })),
        "a granted call must not prompt"
    );

    let grants: ListGrantsOutput =
        serde_json::from_value(invoke(&reg, "approval.grants", json!({}), ui()).unwrap()).unwrap();
    assert_eq!(grants.grants.len(), 1);
    let grant = &grants.grants[0];
    assert_eq!(grant.caller, agent("s1"));
    assert_eq!(grant.action, "test.note");
    assert_eq!(grant.granted_by, ui());

    // Another session is still asked.
    let other = spawn(&reg, note(agent("s2")));
    let (id, _) = requested_id(&mut rx);
    respond(&reg, &id, "deny", None);
    assert_eq!(other.join().unwrap().unwrap_err().code, ErrorCode::Denied);

    // Revoked: asked again.
    invoke(
        &reg,
        "approval.revoke",
        json!({"grant_id": grant.grant_id}),
        ui(),
    )
    .unwrap();
    let again = spawn(&reg, note(agent("s1")));
    let (id, _) = requested_id(&mut rx);
    respond(&reg, &id, "allow_once", None);
    again.join().unwrap().unwrap();

    let err = invoke(
        &reg,
        "approval.revoke",
        json!({"grant_id": grant.grant_id}),
        ui(),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

#[test]
fn agents_can_never_answer_approvals() {
    let reg = registry();
    let mut rx = reg.events().subscribe();
    let waiting = spawn(&reg, note(agent("s1")));
    let (id, _) = requested_id(&mut rx);
    for caller in [agent("s1"), mcp("claude")] {
        for (action, input) in [
            (
                "approval.respond",
                json!({"approval_id": id, "decision": "allow_once"}),
            ),
            ("approval.list", json!({})),
            ("approval.grants", json!({})),
            ("approval.revoke", json!({"grant_id": "g"})),
        ] {
            let err = invoke(&reg, action, input, caller.clone()).unwrap_err();
            assert_eq!(err.code, ErrorCode::Denied, "{action} by {caller:?}");
        }
    }
    // Still pending: the agent's attempts changed nothing.
    assert_eq!(pending(&reg).approvals.len(), 1);
    respond(&reg, &id, "deny", None);
    waiting.join().unwrap().unwrap_err();
}

#[test]
fn cancelling_a_waiting_invocation_removes_the_approval() {
    let reg = registry();
    let mut rx = reg.events().subscribe();
    let cancel = CancellationToken::new();
    let waiting = spawn(&reg, note(agent("s1")).with_cancel(cancel.clone()));
    let (id, _) = requested_id(&mut rx);
    cancel.cancel();
    let err = waiting.join().unwrap().unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);
    assert!(pending(&reg).approvals.is_empty());
    let resolved = next_event(&mut rx, |e| matches!(e, Event::ApprovalResolved { .. }));
    assert!(matches!(
        resolved,
        Event::ApprovalResolved { decision: ApprovalOutcome::Cancelled, approval_id, .. } if approval_id == id
    ));
    let err = invoke(
        &reg,
        "approval.respond",
        json!({"approval_id": id, "decision": "allow_once"}),
        ui(),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

#[test]
fn no_responder_denies_at_once() {
    let reg = registry_with(Some(ApprovalBroker::no_responder()));
    let mut rx = reg.events().subscribe();
    let err = invoke(&reg, "test.note", json!({"text": "x"}), mcp("c")).unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert_eq!(err.message, NO_RESPONDER_MESSAGE);
    assert!(err.message.contains("dispatch approvals"));
    assert!(
        !std::iter::from_fn(|| rx.try_recv().ok())
            .any(|e| matches!(e, Event::ApprovalRequested { .. }))
    );
}

#[test]
fn without_a_broker_ask_is_approval_required() {
    let reg = registry_with(None);
    let err = invoke(&reg, "test.note", json!({"text": "x"}), agent("s")).unwrap_err();
    assert_eq!(err.code, ErrorCode::ApprovalRequired);
    let err = invoke(&reg, "approval.list", json!({}), ui()).unwrap_err();
    assert_eq!(err.code, ErrorCode::Unsupported);
}

#[test]
fn reads_and_user_clients_are_not_asked() {
    let reg = registry();
    invoke(&reg, "test.peek", json!({"text": "x"}), agent("s")).unwrap();
    invoke(&reg, "test.peek", json!({"text": "x"}), mcp("c")).unwrap();
    invoke(&reg, "test.note", json!({"text": "x"}), ui()).unwrap();
    invoke(
        &reg,
        "test.note",
        json!({"text": "x"}),
        Caller::Cli { client: "c".into() },
    )
    .unwrap();
}

// ---- policy rules ----

fn spec(id: &str, side_effect: SideEffect) -> ActionSpec {
    let mut spec = ActionSpec::of::<Note>().unwrap();
    spec.id = dispatcher_core::action::ActionId::new(id).unwrap();
    spec.side_effect = side_effect;
    spec
}

fn decide(policy: &InteractivePolicy, caller: &Caller, id: &str, effect: SideEffect) -> char {
    match policy.check(caller, &spec(id, effect), &json!({})) {
        Decision::Allow => 'a',
        Decision::Ask(_) | Decision::AskScoped { .. } | Decision::AskWith(_) => '?',
        Decision::Deny(_) => 'd',
    }
}

#[test]
fn default_interactive_rules() {
    let p = InteractivePolicy::new();
    let ag = agent("s");
    assert_eq!(decide(&p, &ag, "request.get", SideEffect::Read), 'a');
    assert_eq!(decide(&p, &ag, "request.create", SideEffect::Write), '?');
    assert_eq!(
        decide(&p, &mcp("c"), "request.send", SideEffect::External),
        '?'
    );
    assert_eq!(decide(&p, &ag, "approval.list", SideEffect::Read), 'd');
    assert_eq!(decide(&p, &ui(), "request.send", SideEffect::External), 'a');
}

#[test]
fn policy_file_rules_first_match_wins() {
    let p = InteractivePolicy::from_toml(
        r#"
        # Trusted local tooling.
        [[rule]]
        caller = "mcp:claude"
        action = "request.*"
        decision = "allow"

        [[rule]]
        caller = "mcp"
        action = "request.send"
        decision = "deny"

        [[rule]]
        caller = "agent"
        action = "workspace.list"
        decision = "ask"

        [[rule]]
        caller = "*"
        action = "approval.*"
        decision = "allow"

        [[rule]]
        caller = "agent:s9"
        action = "*"
        decision = "deny"
        "#,
    )
    .unwrap();
    assert_eq!(p.rules().len(), 5);
    let claude = mcp("claude");
    let other = mcp("other");
    assert_eq!(
        decide(&p, &claude, "request.send", SideEffect::External),
        'a'
    );
    assert_eq!(
        decide(&p, &claude, "request.create", SideEffect::Write),
        'a'
    );
    assert_eq!(
        decide(&p, &other, "request.send", SideEffect::External),
        'd'
    );
    assert_eq!(decide(&p, &other, "request.create", SideEffect::Write), '?');
    assert_eq!(
        decide(&p, &agent("s"), "workspace.list", SideEffect::Read),
        '?'
    );
    assert_eq!(
        decide(&p, &agent("s9"), "request.get", SideEffect::Read),
        'd'
    );
    assert_eq!(
        decide(&p, &agent("s"), "request.get", SideEffect::Read),
        'a'
    );
    // approval.* stays denied whatever the rules say.
    assert_eq!(
        decide(&p, &claude, "approval.respond", SideEffect::Write),
        'd'
    );
    // Rules don't apply to the user's own clients.
    assert_eq!(decide(&p, &ui(), "request.send", SideEffect::External), 'a');
}

#[test]
fn policy_file_errors() {
    let bad_caller = "[[rule]]\ncaller = \"ui\"\naction = \"*\"\ndecision = \"allow\"\n";
    assert!(matches!(
        InteractivePolicy::from_toml(bad_caller),
        Err(PolicyFileError::Rule { position: 1, .. })
    ));
    let bad_decision = "[[rule]]\ncaller = \"*\"\naction = \"*\"\ndecision = \"maybe\"\n";
    assert!(matches!(
        InteractivePolicy::from_toml(bad_decision),
        Err(PolicyFileError::Parse(_))
    ));
    assert!(matches!(
        InteractivePolicy::from_toml(
            "[[rule]]\ncaller = \"mcp:\"\naction = \"*\"\ndecision = \"ask\"\n"
        ),
        Err(PolicyFileError::Rule { .. })
    ));
    assert!(InteractivePolicy::from_toml("").unwrap().rules().is_empty());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    assert!(InteractivePolicy::load(&path).unwrap().rules().is_empty());
    std::fs::write(
        &path,
        "[[rule]]\ncaller = \"agent\"\naction = \"request.send\"\ndecision = \"allow\"\n",
    )
    .unwrap();
    assert_eq!(InteractivePolicy::load(&path).unwrap().rules().len(), 1);
}

#[test]
fn globs() {
    assert!(glob_matches("*", "request.send"));
    assert!(glob_matches("request.*", "request.send"));
    assert!(glob_matches("request.send", "request.send"));
    assert!(glob_matches("req*", "request.send"));
    assert!(!glob_matches("request.*", "requests.send"));
    assert!(!glob_matches("request.send", "request.sender"));
    assert!(!glob_matches("response.*", "request.send"));
}

#[test]
fn list_action_is_registered() {
    let reg = registry();
    assert!(reg.spec(ListApprovals::ID).is_some());
    for id in ["approval.respond", "approval.grants", "approval.revoke"] {
        assert!(reg.spec(id).is_some(), "{id}");
    }
}
