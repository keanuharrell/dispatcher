//! The pipeline with a product of its own: events, approvals, the target a
//! policy hands the handler, and the product's words.

use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::*;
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
