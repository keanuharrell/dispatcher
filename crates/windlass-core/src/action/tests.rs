//! The pipeline with a product of its own: events, approvals, the target a
//! policy hands the handler, and the product's words.

use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::*;
use crate::Product;
use crate::events::Event;
use crate::test_product::TestApp;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
struct NoteInput {
    id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
struct NoteOutput {
    approved: Option<String>,
}

/// What the policy resolves for `note.delete`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct NoteTarget {
    note: String,
}

struct DeleteNote;

impl Action for DeleteNote {
    const ID: &'static str = "note.delete";
    const TITLE: &'static str = "Delete Note";
    const DESCRIPTION: &'static str = "Deletes a note.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = NoteInput;
    type Output = NoteOutput;

    fn run(
        &self,
        cx: ActionContext,
        _: NoteInput,
    ) -> BoxFuture<'static, Result<NoteOutput, ActionError>> {
        let approved = cx.approved_target::<NoteTarget>().map(|t| t.note.clone());
        async move { Ok(NoteOutput { approved }) }.boxed()
    }
}

/// Asks agents, and resolves the note as the target.
struct AskAgents;

impl ApprovalPolicy for AskAgents {
    fn check(&self, caller: &Caller, spec: &ActionSpec, input: &Value) -> Decision {
        self.check_with_target(caller, spec, input).0
    }

    fn check_with_target(
        &self,
        caller: &Caller,
        _: &ActionSpec,
        input: &Value,
    ) -> (Decision, TargetCheck) {
        let target = ApprovalTarget::new(
            "note",
            NoteTarget {
                note: input["id"].as_str().unwrap_or_default().to_owned(),
            },
        );
        let decision = if caller.acts_for_user() {
            Decision::Allow
        } else {
            Decision::AskWith(Box::new(Ask {
                prompt: "delete a note".into(),
                scope: GrantScope::Never,
                context: Some(ApprovalContext {
                    rule: "test:ask".into(),
                    reason: "agents ask".into(),
                    target: Some(target.clone()),
                }),
            }))
        };
        (decision, TargetCheck::Resolved(target))
    }
}

fn registry(broker: Option<ApprovalBroker<TestApp>>) -> Arc<Registry<TestApp>> {
    let mut builder = Registry::<TestApp>::builder().policy(AskAgents);
    if let Some(broker) = broker {
        builder = builder.approvals(broker);
    }
    builder.register(DeleteNote).unwrap();
    builder.build()
}

fn agent() -> Caller {
    Caller::Mcp { client: "c".into() }
}

#[test]
fn the_handler_gets_the_target_the_policy_resolved() {
    let reg = registry(None);
    let out = futures::executor::block_on(reg.invoke(Invocation::new(
        "note.delete",
        json!({"id": "n1"}),
        Caller::Cli { client: "c".into() },
    )))
    .unwrap();
    assert_eq!(out, json!({"approved": "n1"}));
}

#[test]
fn approvals_show_the_target_and_use_the_products_words() {
    let reg = registry(Some(ApprovalBroker::no_responder()));
    let mut rx = reg.events().subscribe();
    let err = futures::executor::block_on(reg.invoke(Invocation::new(
        "note.delete",
        json!({"id": "n1"}),
        agent(),
    )))
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert_eq!(err.message, "nobody can answer approvals here");
    assert!(matches!(rx.try_recv().unwrap(), Event::ActionFailed { .. }));
}

#[test]
fn pending_approvals_carry_the_target_under_its_key() {
    let broker = ApprovalBroker::<TestApp>::interactive();
    let reg = registry(Some(broker.clone()));
    let mut rx = reg.events().subscribe();
    let call = reg.invoke(Invocation::new("note.delete", json!({"id": "n1"}), agent()));
    let answer = async {
        let Event::ApprovalRequested {
            approval_id,
            context,
            ..
        } = rx.recv().await.unwrap()
        else {
            panic!("expected an approval");
        };
        let context = context.unwrap();
        assert_eq!(
            serde_json::to_string(&context).unwrap(),
            r#"{"rule":"test:ask","reason":"agents ask","note":{"note":"n1"}}"#
        );
        let back: ApprovalContext =
            serde_json::from_str(&serde_json::to_string(&context).unwrap()).unwrap();
        assert_eq!(back, *context);
        assert_eq!(
            back.target.unwrap().parse::<NoteTarget>().unwrap().note,
            "n1"
        );
        broker
            .respond(
                reg.events(),
                &approval_id,
                ApprovalDecision::AllowOnce,
                None,
                &Caller::Ui { client: "w".into() },
            )
            .unwrap();
    };
    let (out, ()) = futures::executor::block_on(futures::future::join(call, answer));
    assert_eq!(out.unwrap(), json!({"approved": "n1"}));
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct Empty {}

struct ShowEnv;

impl Action for ShowEnv {
    const ID: &'static str = "env.show";
    const TITLE: &'static str = "Show Env";
    const DESCRIPTION: &'static str = "Lists the forwarded secret variables.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = Empty;
    type Output = Vec<String>;

    fn run(
        &self,
        cx: ActionContext,
        _: Empty,
    ) -> BoxFuture<'static, Result<Vec<String>, ActionError>> {
        let names = cx
            .caller_secret_env()
            .map(|env| env.names().map(str::to_owned).collect())
            .unwrap_or_default();
        async move { Ok(names) }.boxed()
    }
}

#[test]
fn handlers_see_only_the_products_secret_variables() {
    let mut builder = Registry::<TestApp>::builder();
    builder.register(ShowEnv).unwrap();
    let reg = builder.build();
    let env: crate::secrets::CallerSecretEnv = serde_json::from_value(json!({
        "HOME": "/home/x",
        "AWS_SECRET_ACCESS_KEY": "aws",
        "TEST_SECRET_X": "x",
    }))
    .unwrap();
    let out = futures::executor::block_on(
        reg.invoke(
            Invocation::new("env.show", json!({}), Caller::Cli { client: "c".into() })
                .with_secret_env(Some(env)),
        ),
    )
    .unwrap();
    assert_eq!(out, json!(["TEST_SECRET_X"]));
}

/// Resolves `note.delete`'s note, asynchronously, from a service.
struct NoteResolver;

/// The notes that exist, as a service.
struct Notes(Vec<String>);

impl TargetResolver for NoteResolver {
    fn resolve<'a>(
        &'a self,
        cx: &'a ResolveContext<'a>,
        input: &'a Value,
    ) -> BoxFuture<'a, Result<TargetCheck, ActionError>> {
        async move {
            // Secrets are out of reach while resolving.
            assert!(
                cx.service::<Arc<dyn crate::secrets::SecretStore>>()
                    .is_none()
            );
            let notes = cx
                .service::<Notes>()
                .ok_or_else(|| ActionError::internal("no notes"))?;
            let id = input["id"].as_str().unwrap_or_default();
            if id == "boom" {
                return Err(ActionError::failed("cannot reach the notes server"));
            }
            Ok(if notes.0.iter().any(|n| n == id) {
                TargetCheck::Resolved(ApprovalTarget::new(
                    "note",
                    NoteTarget {
                        note: id.to_owned(),
                    },
                ))
            } else {
                TargetCheck::Unresolved
            })
        }
        .boxed()
    }
}

/// Decides from the resolved target only.
struct OnTarget;

impl ApprovalPolicy for OnTarget {
    fn check(&self, _: &Caller, _: &ActionSpec, _: &Value) -> Decision {
        Decision::Deny("no target".into())
    }

    fn decide(
        &self,
        _: &Caller,
        _: &ActionSpec,
        _: &Value,
        target: TargetCheck,
    ) -> (Decision, TargetCheck) {
        let decision = match &target {
            TargetCheck::Resolved(_) => Decision::Allow,
            TargetCheck::Unresolved => Decision::Deny("no such note".into()),
            TargetCheck::NotApplicable => Decision::Deny("no resolver".into()),
        };
        (decision, target)
    }

    fn resolvers(&self) -> Resolvers {
        vec![("note.delete".into(), Arc::new(NoteResolver))]
    }
}

fn resolving(policy: impl ApprovalPolicy + 'static) -> Arc<Registry<TestApp>> {
    let mut builder = Registry::<TestApp>::builder()
        .policy(policy)
        .service(Notes(vec!["n1".into()]))
        .service::<Arc<dyn crate::secrets::SecretStore>>(Arc::new(
            crate::secrets::MemorySecretStore::new(),
        ));
    builder.register(DeleteNote).unwrap();
    builder.build()
}

#[test]
fn a_resolver_runs_before_the_policy_and_its_target_reaches_the_handler() {
    let reg = resolving(OnTarget);
    let call = |id: &str| {
        futures::executor::block_on(reg.invoke(Invocation::new(
            "note.delete",
            json!({ "id": id }),
            agent(),
        )))
    };
    assert_eq!(call("n1").unwrap(), json!({"approved": "n1"}));
    let err = call("n2").unwrap_err();
    assert_eq!(
        (err.code, err.message.as_str()),
        (ErrorCode::Denied, "no such note")
    );
    let err = call("boom").unwrap_err();
    assert_eq!(err.code, ErrorCode::Failed);
}

#[test]
fn a_policy_without_decide_gets_the_resolved_target_passed_through() {
    struct Allow;
    impl ApprovalPolicy for Allow {
        fn check(&self, _: &Caller, _: &ActionSpec, _: &Value) -> Decision {
            Decision::Allow
        }
    }
    let mut builder = Registry::<TestApp>::builder()
        .policy(Allow)
        .service(Notes(vec!["n1".into()]));
    builder.register(DeleteNote).unwrap();
    builder.resolver("note.delete", NoteResolver);
    let reg = builder.build();
    let out = futures::executor::block_on(reg.invoke(Invocation::new(
        "note.delete",
        json!({ "id": "n1" }),
        agent(),
    )))
    .unwrap();
    assert_eq!(out, json!({"approved": "n1"}));
}

#[test]
fn a_sync_resolver_from_a_function() {
    let mut builder = Registry::<TestApp>::builder().policy(OnTarget);
    builder.register(DeleteNote).unwrap();
    // Replaces the policy's resolver for the action.
    builder.resolver(
        "note.delete",
        ResolveFn(|cx: &ResolveContext<'_>, _: &Value| {
            assert_eq!(cx.spec().id.as_str(), "note.delete");
            Ok(TargetCheck::Resolved(ApprovalTarget::new(
                "note",
                NoteTarget { note: "any".into() },
            )))
        }),
    );
    let reg = builder.build();
    let out = futures::executor::block_on(reg.invoke(Invocation::new(
        "note.delete",
        json!({ "id": "zz" }),
        agent(),
    )))
    .unwrap();
    assert_eq!(out, json!({"approved": "any"}));
}

/// Reads a note, or writes one, depending on its input.
struct RunNote;

impl Action for RunNote {
    const ID: &'static str = "note.run";
    const TITLE: &'static str = "Run Note";
    const DESCRIPTION: &'static str = "Runs a note's script.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = NoteInput;
    type Output = NoteOutput;

    fn run(
        &self,
        _: ActionContext,
        _: NoteInput,
    ) -> BoxFuture<'static, Result<NoteOutput, ActionError>> {
        async move { Ok(NoteOutput { approved: None }) }.boxed()
    }
}

/// Denies writes, and says which effect it saw.
struct NoWrites;

impl ApprovalPolicy for NoWrites {
    fn check(&self, _: &Caller, spec: &ActionSpec, _: &Value) -> Decision {
        match spec.side_effect {
            SideEffect::Read => Decision::Allow,
            other => Decision::Deny(format!("{other:?} denied")),
        }
    }
}

#[derive(Default)]
struct Records(std::sync::Mutex<Vec<AuditRecord>>);

impl AuditSink for Arc<Records> {
    fn record(&self, record: &AuditRecord) {
        self.0.lock().unwrap().push(record.clone());
    }
}

#[test]
fn a_targets_effect_strengthens_the_declared_one_for_the_policy_and_the_audit() {
    let records = Arc::new(Records::default());
    let mut builder = Registry::<TestApp>::builder()
        .policy(NoWrites)
        .audit(Arc::clone(&records));
    builder.register(RunNote).unwrap();
    builder.resolver(
        "note.run",
        ResolveFn(|_: &ResolveContext<'_>, input: &Value| {
            let target = ApprovalTarget::new("note", NoteTarget { note: "n".into() });
            Ok(TargetCheck::Resolved(if input["id"] == "w" {
                target.with_effect(SideEffect::Write)
            } else {
                target
            }))
        }),
    );
    let reg = builder.build();
    let call = |id: &str| {
        futures::executor::block_on(reg.invoke(Invocation::new(
            "note.run",
            json!({ "id": id }),
            agent(),
        )))
    };
    call("r").unwrap();
    let err = call("w").unwrap_err();
    assert_eq!(err.message, "Write denied");
    // The spec still declares a read.
    assert_eq!(reg.spec("note.run").unwrap().side_effect, SideEffect::Read);
    let effects: Vec<Option<SideEffect>> =
        records.0.lock().unwrap().iter().map(|r| r.effect).collect();
    assert_eq!(effects, [Some(SideEffect::Read), Some(SideEffect::Write)]);
    let line = serde_json::to_value(&records.0.lock().unwrap()[1]).unwrap();
    assert_eq!(line["effect"], "write");
}

/// Returns its invocation id.
struct WhoAmI;

impl Action for WhoAmI {
    const ID: &'static str = "note.whoami";
    const TITLE: &'static str = "Who Am I";
    const DESCRIPTION: &'static str = "Returns the invocation id.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = Empty;
    type Output = String;

    fn run(&self, cx: ActionContext, _: Empty) -> BoxFuture<'static, Result<String, ActionError>> {
        let id = cx.invocation_id().to_string();
        async move { Ok(id) }.boxed()
    }
}

#[test]
fn one_invocation_id_links_context_approval_events_and_audit() {
    let records = Arc::new(Records::default());
    let broker = ApprovalBroker::<TestApp>::interactive();
    let mut builder = Registry::<TestApp>::builder()
        .policy(AskAgents)
        .approvals(broker.clone())
        .audit(Arc::clone(&records));
    builder.register(WhoAmI).unwrap();
    let reg = builder.build();
    let mut rx = reg.events().subscribe();
    let id = InvocationId::generate();
    let call = reg.invoke(Invocation::new("note.whoami", json!({}), agent()).with_id(id));
    let answer = async {
        let Event::ApprovalRequested {
            approval_id,
            invocation_id,
            ..
        } = rx.recv().await.unwrap()
        else {
            panic!("expected an approval");
        };
        assert_eq!(invocation_id, Some(id));
        assert_eq!(broker.pending()[0].invocation_id, Some(id));
        broker
            .respond(
                reg.events(),
                &approval_id,
                ApprovalDecision::AllowOnce,
                None,
                &Caller::Ui { client: "w".into() },
            )
            .unwrap();
    };
    let (out, ()) = futures::executor::block_on(futures::future::join(call, answer));
    assert_eq!(out.unwrap(), json!(id.to_string()));
    let mut seen = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            Event::ApprovalResolved { invocation_id, .. }
            | Event::ActionCompleted { invocation_id, .. } => seen.push(invocation_id),
            _ => {}
        }
    }
    assert_eq!(seen, [Some(id), Some(id)]);
    let record = records.0.lock().unwrap()[0].clone();
    assert_eq!(record.invocation_id, Some(id));
    assert_eq!(
        serde_json::to_value(&record).unwrap()["invocation_id"],
        id.to_string()
    );
}

#[test]
fn every_invocation_gets_its_own_id() {
    let a = Invocation::new("note.whoami", json!({}), agent());
    let b = Invocation::new("note.whoami", json!({}), agent());
    assert_ne!(a.id, b.id);
}

#[test]
fn every_way_to_ask_becomes_one_ask() {
    let scoped = |scope: Option<&str>| Ask::scoped("p", scope.map(str::to_owned));
    assert_eq!(Decision::Ask("p".into()).into_ask(), Some(Ask::new("p")));
    assert_eq!(Decision::ask("p").into_ask(), Some(Ask::new("p")));
    assert_eq!(
        Decision::AskScoped {
            prompt: "p".into(),
            scope: Some("k".into())
        }
        .into_ask(),
        Some(scoped(Some("k")))
    );
    assert_eq!(scoped(Some("k")).scope, GrantScope::Key("k".into()));
    assert_eq!(scoped(None).scope, GrantScope::Never);
    assert_eq!(
        Decision::ask_scoped("p", None),
        Decision::AskWith(Box::new(scoped(None)))
    );
    let context = ApprovalContext {
        rule: "r".into(),
        reason: "why".into(),
        target: None,
    };
    let full = Ask::new("p")
        .with_scope(GrantScope::Never)
        .with_context(context.clone());
    assert_eq!(full.context, Some(context));
    assert_eq!(Decision::from(full.clone()).into_ask(), Some(full));
    assert_eq!(Decision::Allow.into_ask(), None);
    assert_eq!(Decision::Deny("no".into()).into_ask(), None);
}

fn approvals_registry() -> Arc<Registry<TestApp>> {
    let mut builder = Registry::<TestApp>::builder()
        .policy(AllowAll)
        .approvals(ApprovalBroker::interactive());
    register_approval_actions(&mut builder).unwrap();
    builder.build()
}

#[test]
fn the_approval_actions_answer_the_broker() {
    let reg = approvals_registry();
    let user = Caller::Cli { client: "c".into() };
    let out = futures::executor::block_on(reg.invoke(Invocation::new(
        "approval.list",
        json!({}),
        user.clone(),
    )))
    .unwrap();
    assert_eq!(out, json!({"approvals": []}));
    let err = futures::executor::block_on(reg.invoke(Invocation::new(
        "approval.revoke",
        json!({"grant_id": "g1"}),
        user,
    )))
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    assert_eq!(err.message, "no session grant \"g1\"");
}

#[test]
fn agents_never_run_approval_actions_whatever_the_policy() {
    let reg = approvals_registry();
    for id in approval_actions::APPROVAL_ACTION_IDS {
        let err = futures::executor::block_on(reg.invoke(Invocation::new(
            id,
            json!({"approval_id": "a", "decision": "allow_once", "grant_id": "g"}),
            agent(),
        )))
        .unwrap_err();
        // Validation may reject the extra fields first; never success.
        assert!(
            matches!(err.code, ErrorCode::Denied | ErrorCode::InvalidInput),
            "{id}: {err:?}"
        );
    }
    let err = futures::executor::block_on(reg.invoke(Invocation::new(
        "approval.list",
        json!({}),
        agent(),
    )))
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(
        err.message
            .ends_with("cannot run approval.list: approvals are answered by the user only"),
        "{}",
        err.message
    );
}

#[test]
fn without_a_broker_the_approval_actions_say_so() {
    let mut builder = Registry::<TestApp>::builder().policy(AllowAll);
    register_approval_actions(&mut builder).unwrap();
    let reg = builder.build();
    let err = futures::executor::block_on(reg.invoke(Invocation::new(
        "approval.grants",
        json!({}),
        Caller::Cli { client: "c".into() },
    )))
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Unsupported);
    assert_eq!(err.message, TestApp::NO_BROKER_MESSAGE);
}

#[test]
fn a_shared_broker_takes_a_new_no_responder_timeout() {
    let broker = ApprovalBroker::<TestApp>::interactive();
    let shared = broker.clone();
    assert_eq!(shared.no_responder_timeout(), DEFAULT_NO_RESPONDER_TIMEOUT);
    broker.set_no_responder_timeout(std::time::Duration::from_millis(50));
    assert_eq!(
        shared.no_responder_timeout(),
        std::time::Duration::from_millis(50)
    );
}
