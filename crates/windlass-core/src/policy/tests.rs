//! The engine with a small product rule: a `tag` condition over a target
//! that carries tags (the shape a database client's `tags = ["prod"]`
//! would take).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::*;
use crate::action::SideEffect;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TagRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(default = "star")]
    caller: String,
    #[serde(default = "star")]
    action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effect: Option<EffectMatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tag: Option<String>,
    decision: RuleDecision,
    #[serde(default = "yes")]
    allow_session: bool,
}

fn star() -> String {
    "*".into()
}

fn yes() -> bool {
    true
}

/// What the tag condition matches.
#[derive(Debug)]
struct Tagged {
    tags: Vec<String>,
}

#[derive(Debug)]
struct HasTag(String);

impl Condition<Tagged> for HasTag {
    fn check(&self, s: &Subject<'_, Tagged>, _rule: &RuleHead<'_>) -> Result<(), String> {
        match s.target {
            None => Err(format!("{} has no tags", s.action)),
            Some(t) if t.tags.contains(&self.0) => Ok(()),
            Some(_) => Err(format!("not tagged {}", self.0)),
        }
    }
}

impl Rule for TagRule {
    type Target = Tagged;
    const USER_CLIENTS_REASON: &'static str = "the test app acts for you";
    const LIST_HINT: &'static str = " (`test rules` shows the ids)";

    fn new(decision: RuleDecision) -> Self {
        Self {
            id: None,
            note: None,
            caller: star(),
            action: star(),
            effect: None,
            tag: None,
            decision,
            allow_session: true,
        }
    }

    fn head(&self) -> RuleHead<'_> {
        RuleHead {
            id: self.id.as_deref(),
            note: self.note.as_deref(),
            caller: &self.caller,
            action: &self.action,
            effect: self.effect,
            decision: self.decision,
            allow_session: self.allow_session,
        }
    }

    fn set_id(&mut self, id: Option<String>) {
        self.id = id;
    }

    fn set_note(&mut self, note: Option<String>) {
        self.note = note;
    }

    fn conditions(&self) -> Result<Vec<Arc<dyn Condition<Tagged>>>, RuleError> {
        match &self.tag {
            None => Ok(Vec::new()),
            Some(t) if t.is_empty() => Err(RuleError::Condition("a tag can't be empty".into())),
            Some(t) => Ok(vec![Arc::new(HasTag(t.clone()))]),
        }
    }

    fn describe_conditions(&self, parts: &mut Vec<String>) {
        if let Some(tag) = &self.tag {
            parts.push(format!("tagged {tag}"));
        }
    }

    fn write_conditions(&self, table: &mut toml_edit::Table) {
        if let Some(tag) = &self.tag {
            table["tag"] = toml_edit::value(tag.as_str());
        }
    }

    fn id_subject(&self) -> Option<String> {
        self.tag.clone()
    }
}

fn rule(id: &str, f: impl FnOnce(&mut TagRule)) -> CompiledRule<TagRule> {
    let mut r = TagRule::new(RuleDecision::Deny);
    r.id = Some(id.into());
    f(&mut r);
    CompiledRule::compile(r, RuleSource::Fixed, 0).unwrap()
}

fn engine() -> PolicyEngine<TagRule> {
    let fixed = vec![rule("secrets", |r| {
        r.action = "secret.set".into();
        r.note = Some("only you can change secrets".into());
    })];
    let builtin = vec![
        CompiledRule::compile(
            {
                let mut r = TagRule::new(RuleDecision::Allow);
                r.id = Some("reads".into());
                r.effect = Some(EffectMatch::Read);
                r
            },
            RuleSource::Builtin,
            0,
        )
        .unwrap(),
        CompiledRule::compile(
            {
                let mut r = TagRule::new(RuleDecision::Ask);
                r.id = Some("ask".into());
                r.note = Some("no rule allows it".into());
                r
            },
            RuleSource::Builtin,
            0,
        )
        .unwrap(),
    ];
    PolicyEngine::new(fixed, builtin)
}

fn agent() -> Caller {
    Caller::Agent {
        session: "s".into(),
    }
}

fn subject<'a>(
    caller: &'a Caller,
    action: &'a str,
    effect: SideEffect,
    target: Option<&'a Tagged>,
) -> Subject<'a, Tagged> {
    Subject {
        caller,
        action,
        effect,
        target,
    }
}

#[test]
fn first_match_wins_fixed_first_and_the_users_clients_skip_the_rules() {
    let engine = engine()
        .with_toml(
            "[[rule]]\nid = \"prod\"\ntag = \"prod\"\ndecision = \"ask\"\nallow_session = false\n\
             [[rule]]\naction = \"*\"\ndecision = \"allow\"\n",
        )
        .unwrap();
    let a = agent();
    let prod = Tagged {
        tags: vec!["prod".into()],
    };
    let e = engine.evaluate(
        &subject(&a, "query.run", SideEffect::Read, Some(&prod)),
        None,
    );
    assert_eq!(
        (e.decision, e.rule.as_str(), e.allow_session),
        (RuleDecision::Ask, "user:prod", false)
    );
    let e = engine.evaluate(&subject(&a, "query.run", SideEffect::Write, None), None);
    assert_eq!(e.rule, "user:rule-2");
    assert_eq!(e.reason, "any call → allow");
    let e = engine.evaluate(&subject(&a, "secret.set", SideEffect::Write, None), None);
    assert_eq!(e.decision, RuleDecision::Deny);
    assert_eq!(e.reason, "only you can change secrets");

    let ui = Caller::Ui { client: "w".into() };
    let e = engine.evaluate(&subject(&ui, "secret.set", SideEffect::Write, None), None);
    assert_eq!(e.rule, "fixed:your-clients");
    assert_eq!(e.reason, "the test app acts for you");
}

#[test]
fn explain_traces_every_rule_with_why_not() {
    let engine = engine()
        .with_toml("[[rule]]\nid = \"prod\"\ntag = \"prod\"\ndecision = \"deny\"\n")
        .unwrap();
    let a = agent();
    let x = engine.explain(&subject(&a, "query.run", SideEffect::Write, None), None);
    let steps: Vec<(&str, &str)> = x
        .trace
        .iter()
        .map(|t| (t.rule.as_str(), t.why_not.as_str()))
        .collect();
    assert_eq!(
        steps,
        [
            ("fixed:secrets", "action is query.run, not secret.set"),
            ("user:prod", "query.run has no tags"),
            ("builtin:reads", "query.run is not a read action"),
            ("builtin:ask", ""),
        ]
    );
    assert_eq!(x.evaluation.rule, "builtin:ask");
}

#[test]
fn a_workspace_file_only_tightens() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("team.policy.toml");
    std::fs::write(
        &file,
        "[[rule]]\ntag = \"staging\"\ndecision = \"ask\"\nallow_session = false\n\
         [[rule]]\ndecision = \"allow\"\n",
    )
    .unwrap();
    let engine = engine();
    let a = agent();
    let staging = Tagged {
        tags: vec!["staging".into()],
    };
    // A read is allowed by the defaults; the workspace asks.
    let e = engine.evaluate(
        &subject(&a, "query.run", SideEffect::Read, Some(&staging)),
        Some(&file),
    );
    assert_eq!(
        (e.decision, e.rule.as_str()),
        (RuleDecision::Ask, "workspace:rule-1")
    );
    // The workspace's allow can't loosen the defaults' ask.
    let e = engine.evaluate(
        &subject(&a, "query.run", SideEffect::Write, None),
        Some(&file),
    );
    assert_eq!(e.rule, "builtin:ask");
    // An invalid file asks for everything.
    std::fs::write(&file, "[[rule]]\ndecision = \"sometimes\"\n").unwrap();
    let e = engine.evaluate(
        &subject(&a, "query.run", SideEffect::Read, None),
        Some(&file),
    );
    assert_eq!(e.rule, "workspace:invalid-file");
    assert!(engine.workspace_error(&file).is_some());
}

#[test]
fn add_and_remove_keep_comments_and_make_up_ids() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sub").join("policy.toml");
    let engine = engine().with_file(&path);
    let mut r = TagRule::new(RuleDecision::Ask);
    r.tag = Some("prod".into());
    assert_eq!(
        engine.add_rule(r.clone(), false).unwrap().id.as_deref(),
        Some("ask-prod")
    );
    assert_eq!(
        engine.add_rule(r, false).unwrap().id.as_deref(),
        Some("ask-prod-2")
    );
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("# Mine.\n{text}")).unwrap();
    let mut first = TagRule::new(RuleDecision::Deny);
    first.action = "query.run".into();
    assert_eq!(
        engine.add_rule(first, true).unwrap().id.as_deref(),
        Some("deny-query-run")
    );
    let ids: Vec<String> = engine
        .user_rules()
        .iter()
        .map(|r| r.id().to_owned())
        .collect();
    assert_eq!(ids, ["deny-query-run", "ask-prod", "ask-prod-2"]);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("# Mine.\n"), "{text}");
    assert!(
        text.contains("tag = \"prod\"\ndecision = \"ask\""),
        "{text}"
    );

    engine.remove_rule("ask-prod").unwrap();
    let err = engine.remove_rule("nope").unwrap_err();
    assert_eq!(
        err.to_string(),
        "no rule with id \"nope\" in the policy file (`test rules` shows the ids)"
    );
    let mut bad = TagRule::new(RuleDecision::Allow);
    bad.tag = Some(String::new());
    let err = engine.add_rule(bad, false).unwrap_err();
    assert_eq!(err.to_string(), "rule 3 (allow-all): a tag can't be empty");
    assert_eq!(engine.user_rules().len(), 2);
}

#[test]
fn the_users_file_reloads_and_a_broken_one_keeps_the_last_good_rules() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    let engine = engine().with_file(&path);
    assert!(engine.user_rules().is_empty());
    std::fs::write(
        &path,
        "[approvals]\ntimeout = \"2m\"\n[[rule]]\ndecision = \"allow\"\n",
    )
    .unwrap();
    assert_eq!(engine.user_rules().len(), 1);
    assert_eq!(
        engine.settings().timeout,
        Some(std::time::Duration::from_secs(120))
    );
    std::fs::write(
        &path,
        "[[rule]]\ncaller = \"robot\"\ndecision = \"allow\"\n",
    )
    .unwrap();
    assert_eq!(engine.user_rules().len(), 1);
    assert!(
        engine
            .load_error()
            .unwrap()
            .starts_with("rule 1: invalid caller \"robot\"")
    );
}
