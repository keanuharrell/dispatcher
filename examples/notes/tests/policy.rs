//! The policy as a table: who may run what, and whether "allow for
//! session" is offered. Checked on the rule engine (decision, rule,
//! session) and through the registry (what a caller actually gets).

#![allow(clippy::unwrap_used)]

mod common;

use common::{App, agent_cli, id, mcp, user};
use notes::policy::{NoteTarget, engine};
use serde_json::{Value, json};
use windlass_core::action::{Caller, SideEffect};
use windlass_core::policy::{RuleDecision, Subject};

fn effect(action: &str) -> SideEffect {
    match action {
        "note.list" | "note.get" | "note.search" => SideEffect::Read,
        "note.publish" => SideEffect::External,
        _ => SideEffect::Write,
    }
}

#[test]
fn rule_table() {
    let engine = engine();
    let target = |tags: &[&str], approved: bool| NoteTarget {
        workspace: "/w".into(),
        note: Some("n".into()),
        tags: tags.iter().map(|t| (*t).to_owned()).collect(),
        unapproved: (!approved).then(|| "not approved".to_owned()),
    };
    let plain = target(&["home"], true);
    let private = target(&["PRIVATE"], true);
    let elsewhere = target(&[], false);
    // (caller, action, target, decision, deciding rule, allow_session)
    let rows: Vec<(Caller, &str, &NoteTarget, RuleDecision, &str, bool)> = vec![
        (
            mcp(),
            "note.list",
            &plain,
            RuleDecision::Allow,
            "builtin:reads",
            true,
        ),
        (
            mcp(),
            "note.get",
            &plain,
            RuleDecision::Allow,
            "builtin:reads",
            true,
        ),
        (
            mcp(),
            "note.search",
            &plain,
            RuleDecision::Allow,
            "builtin:reads",
            true,
        ),
        (
            mcp(),
            "note.create",
            &plain,
            RuleDecision::Ask,
            "builtin:writes",
            true,
        ),
        (
            agent_cli(),
            "note.update",
            &plain,
            RuleDecision::Ask,
            "builtin:writes",
            true,
        ),
        (
            mcp(),
            "note.delete",
            &plain,
            RuleDecision::Ask,
            "builtin:delete",
            false,
        ),
        (
            mcp(),
            "note.publish",
            &plain,
            RuleDecision::Ask,
            "builtin:external",
            false,
        ),
        (
            mcp(),
            "note.get",
            &private,
            RuleDecision::Deny,
            "fixed:private",
            true,
        ),
        (
            agent_cli(),
            "note.search",
            &private,
            RuleDecision::Deny,
            "fixed:private",
            true,
        ),
        (
            mcp(),
            "note.delete",
            &private,
            RuleDecision::Deny,
            "fixed:private",
            true,
        ),
        (
            mcp(),
            "note.list",
            &elsewhere,
            RuleDecision::Deny,
            "fixed:known-roots",
            true,
        ),
        (
            mcp(),
            "workspace.init",
            &plain,
            RuleDecision::Deny,
            "fixed:workspace-init",
            true,
        ),
        // The user's own CLI does anything, anywhere.
        (
            user(),
            "note.delete",
            &private,
            RuleDecision::Allow,
            "fixed:your-clients",
            true,
        ),
        (
            user(),
            "note.list",
            &elsewhere,
            RuleDecision::Allow,
            "fixed:your-clients",
            true,
        ),
    ];
    for (caller, action, target, decision, rule, session) in rows {
        let subject = Subject {
            caller: &caller,
            action,
            effect: effect(action),
            target: Some(target),
        };
        let got = engine.evaluate(&subject, None);
        let row = format!("{caller:?} {action} {:?}", target.tags);
        assert_eq!(got.decision, decision, "{row}");
        assert_eq!(got.rule, rule, "{row}");
        assert_eq!(got.allow_session, session, "{row}");
    }
}

/// The same through the registry: resolvers read the real files.
#[tokio::test]
async fn what_callers_get() {
    let app = App::new();
    let create = json!({ "title": "x" });
    let rows: Vec<(Caller, &str, Value, &str)> = vec![
        (mcp(), "note.list", json!({}), "allow"),
        (mcp(), "note.get", id("groceries"), "allow"),
        (mcp(), "note.create", create.clone(), "ask"),
        (agent_cli(), "note.update", id("groceries"), "ask"),
        (mcp(), "note.delete", id("groceries"), "ask"),
        (mcp(), "note.publish", id("groceries"), "ask"),
        (mcp(), "note.get", id("diary"), "deny"),
        (mcp(), "approval.list", json!({}), "deny"),
        (user(), "note.create", create, "allow"),
        (user(), "note.get", id("diary"), "allow"),
    ];
    for (caller, action, input, expected) in rows {
        assert_eq!(
            app.outcome(caller.clone(), action, input).await,
            expected,
            "{caller:?} {action}"
        );
    }
}

#[test]
fn user_rules_come_before_the_builtin_ones() {
    let engine = engine()
        .with_toml(
            r#"
            [[rule]]
            caller = "mcp:trusted"
            action = "note.create"
            decision = "allow"

            # Can't loosen a fixed rule: this never matches first.
            [[rule]]
            tags = ["private"]
            decision = "allow"
            "#,
        )
        .unwrap();
    let target = NoteTarget {
        workspace: "/w".into(),
        note: None,
        tags: vec!["private".into()],
        unapproved: None,
    };
    let trusted = Caller::Mcp {
        client: "trusted".into(),
    };
    let decide = |caller: &Caller, action, tags: &[String]| {
        let t = NoteTarget {
            tags: tags.to_vec(),
            ..target.clone()
        };
        let subject = Subject {
            caller,
            action,
            effect: effect(action),
            target: Some(&t),
        };
        engine.evaluate(&subject, None).decision
    };
    assert_eq!(decide(&trusted, "note.create", &[]), RuleDecision::Allow);
    assert_eq!(decide(&mcp(), "note.create", &[]), RuleDecision::Ask);
    assert_eq!(
        decide(&trusted, "note.get", &target.tags),
        RuleDecision::Deny
    );
}
