//! The registry builder takes the policy and the audit sink by `Arc` too,
//! so a product can share them with code outside the registry (F16).

#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use windlass_core::Product;
use windlass_core::action::{
    Action, ActionContext, ActionError, ActionSpec, ApprovalPolicy, AuditRecord, AuditSink, Caller,
    Decision, Invocation, Registry, SideEffect,
};

enum Notes {}

impl Product for Notes {
    type Event = windlass_core::events::Event;
    const NO_RESPONDER_MESSAGE: &'static str = "nobody can answer approvals here";
    const APPROVAL_HINT: &'static str = "answer approvals in Notes";
    const NO_RESPONDER_REASON: &'static str = "no Notes window is open";
    const NO_RESPONDER_ADVICE: &'static str = "Ask the user to open Notes, then retry.";
    const SECRET_ENV_PREFIX: &'static str = "NOTES_SECRET_";
}

#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Empty {}

struct Ping;

impl Action for Ping {
    const ID: &'static str = "note.ping";
    const TITLE: &'static str = "Ping";
    const DESCRIPTION: &'static str = "Answers.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = Empty;
    type Output = Value;

    fn run(&self, _: ActionContext, _: Empty) -> BoxFuture<'static, Result<Value, ActionError>> {
        async move { Ok(json!("pong")) }.boxed()
    }
}

#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

impl AuditSink for Recorder {
    fn record(&self, record: &AuditRecord) {
        self.0.lock().unwrap().push(record.action.clone());
    }
}

#[derive(Default)]
struct DenyAgents(Mutex<usize>);

impl ApprovalPolicy for DenyAgents {
    fn check(&self, caller: &Caller, _: &ActionSpec, _: &Value) -> Decision {
        *self.0.lock().unwrap() += 1;
        if caller.is_agent() {
            Decision::Deny("no agents".into())
        } else {
            Decision::Allow
        }
    }
}

#[test]
fn policy_and_audit_can_be_shared() {
    let audit = Arc::new(Recorder::default());
    let policy = Arc::new(DenyAgents::default());
    let mut builder = Registry::<Notes>::builder()
        .shared_policy(Arc::clone(&policy) as Arc<dyn ApprovalPolicy>)
        .shared_audit(Arc::clone(&audit) as Arc<dyn AuditSink>);
    builder.register(Ping).unwrap();
    let registry = builder.build();
    let cli = Caller::Cli { client: "t".into() };
    let mcp = Caller::Mcp { client: "m".into() };
    let out =
        futures::executor::block_on(registry.invoke(Invocation::new("note.ping", json!({}), cli)))
            .unwrap();
    assert_eq!(out, json!("pong"));
    futures::executor::block_on(registry.invoke(Invocation::new("note.ping", json!({}), mcp)))
        .unwrap_err();
    assert_eq!(*policy.0.lock().unwrap(), 2);
    assert_eq!(*audit.0.lock().unwrap(), ["note.ping", "note.ping"]);
}
