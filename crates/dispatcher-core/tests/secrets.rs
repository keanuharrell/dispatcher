//! `secret.set` and `secret.delete`: the user's clients can write the
//! secret store, agents and MCP clients never can, and the value never
//! shows up in outputs, errors, events or approval prompts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use dispatcher_core::action::{
    ApprovalBroker, AuditRecord, AuditSink, Caller, ErrorCode, InteractivePolicy, Invocation,
    PolicyRule, REDACTED, Registry, RuleDecision, redact_action_input,
};
use dispatcher_core::secrets::{MemorySecretStore, SecretKey, SecretStore};
use futures::executor::block_on;
use serde_json::{Value, json};

const VALUE: &str = "sk-ant-test-0123456789";

#[derive(Default)]
struct Captured(std::sync::Mutex<Vec<AuditRecord>>);

struct Sink(Arc<Captured>);

impl AuditSink for Sink {
    fn record(&self, record: &AuditRecord) {
        self.0.0.lock().unwrap().push(record.clone());
    }
}

fn registry(policy: InteractivePolicy) -> (Arc<Registry>, Arc<MemorySecretStore>, Arc<Captured>) {
    let store = Arc::new(MemorySecretStore::new());
    let audit = Arc::new(Captured::default());
    let mut b = Registry::builder()
        .policy(policy)
        .approvals(ApprovalBroker::interactive())
        .audit(Sink(Arc::clone(&audit)));
    b.insert_service::<Arc<dyn SecretStore>>(Arc::clone(&store) as Arc<dyn SecretStore>);
    dispatcher_core::actions::register(&mut b).unwrap();
    (b.build(), store, audit)
}

fn set_input() -> Value {
    json!({
        "workspace_id": "providers",
        "environment": "api-key",
        "name": "anthropic",
        "value": VALUE,
    })
}

fn key() -> SecretKey {
    SecretKey::new("providers", "api-key", "anthropic")
}

#[test]
fn cli_and_ui_can_set_and_delete_without_echo() {
    let (reg, store, _) = registry(InteractivePolicy::new());
    let cli = Caller::Cli {
        client: "test".into(),
    };
    let out =
        block_on(reg.invoke(Invocation::new("secret.set", set_input(), cli.clone()))).unwrap();
    assert_eq!(out, json!({ "stored": true }));
    assert_eq!(store.get(&key()).unwrap().unwrap().expose(), VALUE);

    let out = block_on(reg.invoke(Invocation::new(
        "secret.delete",
        json!({ "workspace_id": "providers", "environment": "api-key", "name": "anthropic" }),
        Caller::Ui { client: "w".into() },
    )))
    .unwrap();
    assert_eq!(out, json!({ "deleted": true }));
    assert_eq!(store.get(&key()).unwrap(), None);
}

#[test]
fn empty_fields_are_invalid_input() {
    let (reg, _, _) = registry(InteractivePolicy::new());
    let mut input = set_input();
    input["value"] = json!("  ");
    let err = block_on(reg.invoke(Invocation::new(
        "secret.set",
        input,
        Caller::Cli { client: "t".into() },
    )))
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
}

#[test]
fn agents_and_mcp_are_denied_even_with_an_allow_rule() {
    // A rule allowing everything must not open secret.* up.
    let policy = InteractivePolicy::with_rules(vec![PolicyRule {
        caller: "*".into(),
        action: "*".into(),
        decision: RuleDecision::Allow,
    }])
    .unwrap();
    let (reg, store, audit) = registry(policy);
    let mut events = reg.events().subscribe();
    for caller in [
        Caller::Agent {
            session: "s1".into(),
        },
        Caller::Mcp {
            client: "claude-code".into(),
        },
    ] {
        for (action, input) in [
            ("secret.set", set_input()),
            (
                "secret.delete",
                json!({ "workspace_id": "providers", "environment": "api-key", "name": "anthropic" }),
            ),
        ] {
            let err =
                block_on(reg.invoke(Invocation::new(action, input, caller.clone()))).unwrap_err();
            assert_eq!(err.code, ErrorCode::Denied, "{action} {caller:?}");
            assert!(!serde_json::to_string(&err).unwrap().contains(VALUE));
        }
    }
    assert_eq!(store.get(&key()).unwrap(), None);

    // Nothing was asked, and no event or audit record carries the value
    // (after the audit path's masking).
    let mut seen = Vec::new();
    while let Ok(event) = events.try_recv() {
        seen.push(serde_json::to_string(&event).unwrap());
    }
    assert!(!seen.iter().any(|e| e.contains("approval_requested")));
    assert!(!seen.iter().any(|e| e.contains(VALUE)), "{seen:?}");
    let records = audit.0.lock().unwrap();
    assert_eq!(records.len(), 4);
    for record in records.iter() {
        let mut masked = record.clone();
        masked.input = redact_action_input(&record.action, &record.input);
        assert_eq!(masked.input, json!(REDACTED));
        assert!(!serde_json::to_string(&masked).unwrap().contains(VALUE));
    }
}
