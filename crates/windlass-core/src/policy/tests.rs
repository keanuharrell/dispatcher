//! The engine with a small product rule: a `tag` condition over a target
//! that carries tags (the shape a database client's `tags = ["prod"]`
//! would take).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use super::*;
use crate::action::SideEffect;

crate::policy_rule! {
    /// A rule with one product condition, `tag`.
    struct TagRule {
        /// The target carries this tag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
    }
}

/// What the tag condition matches; `why` is what a match on `tag =
/// "held"` explains.
#[derive(Debug, Clone, Default, serde::Serialize)]
struct Tagged {
    tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    why: Option<String>,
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

    fn describe(&self) -> String {
        format!("tagged {}", self.0)
    }

    fn explain(&self, s: &Subject<'_, Tagged>, _rule: &RuleHead<'_>) -> Option<String> {
        (self.0 == "held").then(|| s.target?.why.clone()).flatten()
    }
}

impl Rule for TagRule {
    type Target = Tagged;
    const USER_CLIENTS_REASON: &'static str = "the test app acts for you";
    const LIST_HINT: &'static str = " (`test rules` shows the ids)";

    fn conditions(&self) -> Result<Vec<Arc<dyn Condition<Tagged>>>, RuleError> {
        match &self.tag {
            None => Ok(Vec::new()),
            Some(t) if t.is_empty() => Err(RuleError::Condition("a tag can't be empty".into())),
            Some(t) => Ok(vec![Arc::new(HasTag(t.clone()))]),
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
        ..Tagged::default()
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
        ..Tagged::default()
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

fn tagged(tags: &[&str]) -> Tagged {
    Tagged {
        tags: tags.iter().map(|t| (*t).to_owned()).collect(),
        why: None,
    }
}

#[test]
fn a_condition_that_explains_wins_over_the_note() {
    let engine = engine()
        .with_toml("[[rule]]\nid = \"held\"\ntag = \"held\"\ndecision = \"deny\"\nnote = \"held items are held\"\n")
        .unwrap();
    let a = agent();
    let mut held = tagged(&["held"]);
    let e = engine.evaluate(
        &subject(&a, "item.get", SideEffect::Read, Some(&held)),
        None,
    );
    assert_eq!(e.reason, "held items are held");
    held.why = Some("item 7 is held until Friday".into());
    let e = engine.evaluate(
        &subject(&a, "item.get", SideEffect::Read, Some(&held)),
        None,
    );
    assert_eq!(e.reason, "item 7 is held until Friday");
    let rules = engine.user_rules();
    assert_eq!(rules[0].describe(), "tagged held");
}

#[test]
fn visible_keeps_what_the_read_action_allows() {
    let engine = engine()
        .with_toml("[[rule]]\ntag = \"private\"\ndecision = \"deny\"\n")
        .unwrap();
    let items = vec![("a", tagged(&["home"])), ("b", tagged(&["private"]))];
    let shown = |caller: &Caller| -> Vec<&str> {
        engine
            .visible(
                caller,
                "item.get",
                SideEffect::Read,
                items.clone(),
                |(_, t)| t.clone(),
            )
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    };
    assert_eq!(shown(&agent()), ["a"]);
    assert_eq!(shown(&Caller::Cli { client: "c".into() }), ["a", "b"]);
    assert!(!engine.allows(&agent(), "item.get", SideEffect::Read, Some(&items[1].1)));
}

mod adapter {
    //! [`EnginePolicy`] through a registry, and `policy.rules` /
    //! `policy.test`.

    use futures::executor::block_on;
    use futures::future::{BoxFuture, FutureExt};
    use serde_json::{Value, json};

    use super::*;
    use crate::action::{
        Action, ActionContext, ActionError, ApprovalTarget, GrantScope, Invocation, Registry,
        ResolveContext, ResolveFn, TargetCheck,
    };
    use crate::test_product::TestApp;

    /// `item.get`: the item with `tags`.
    struct Item;

    #[derive(serde::Deserialize, schemars::JsonSchema)]
    struct ItemInput {
        #[serde(default)]
        #[allow(dead_code)]
        tags: Vec<String>,
    }

    impl Action for Item {
        const ID: &'static str = "item.get";
        const TITLE: &'static str = "Get Item";
        const DESCRIPTION: &'static str = "Gets an item.";
        const SIDE_EFFECT: SideEffect = SideEffect::Read;
        type Input = ItemInput;
        type Output = Value;

        fn run(
            &self,
            cx: ActionContext,
            _input: ItemInput,
        ) -> BoxFuture<'static, Result<Value, ActionError>> {
            let approved = cx.approved_target::<Tagged>().map(|t| t.tags.clone());
            async move { Ok(json!({ "approved": approved })) }.boxed()
        }
    }

    fn resolve(cx: &ResolveContext<'_>, input: &Value) -> Result<TargetCheck, ActionError> {
        assert!(
            !cx.caller().acts_for_user(),
            "the user's calls aren't resolved"
        );
        let tags: Vec<String> = serde_json::from_value(input["tags"].clone()).unwrap_or_default();
        Ok(TargetCheck::Resolved(ApprovalTarget::new(
            "item",
            Tagged { tags, why: None },
        )))
    }

    fn registry() -> std::sync::Arc<Registry<TestApp>> {
        let engine = super::engine()
            .with_toml(
                "[[rule]]\nid = \"private\"\ntag = \"private\"\ndecision = \"deny\"\nnote = \"private items\"\n\
                 [[rule]]\nid = \"prod\"\ntag = \"prod\"\naction = \"item.*\"\ndecision = \"ask\"\nallow_session = false\n\
                 [[rule]]\ncaller = \"mcp\"\ndecision = \"ask\"\n",
            )
            .unwrap();
        let policy = EnginePolicy::new(engine).resolve(&["item.get"], ResolveFn(resolve));
        let mut builder = Registry::<TestApp>::builder().policy(policy);
        builder.register(Item).unwrap();
        register_policy_actions::<TestApp, TagRule>(&mut builder).unwrap();
        builder.build()
    }

    fn call(
        reg: &Registry<TestApp>,
        caller: Caller,
        action: &str,
        input: Value,
    ) -> Result<Value, ActionError> {
        block_on(reg.invoke(Invocation::new(action, input, caller)))
    }

    #[test]
    fn decisions_in_the_default_words() {
        let reg = registry();
        let spec = reg.spec("item.get").unwrap();
        let policy = reg.services().get::<EnginePolicy<TagRule>>().unwrap();
        let resolved =
            |tags: &[&str]| TargetCheck::Resolved(ApprovalTarget::new("item", tagged(tags)));
        let v = policy.verdict(&agent(), &spec, resolved(&["private"]));
        assert_eq!(
            v.decision,
            crate::action::Decision::Deny(
                "Agent session \"s\" cannot run item.get: private items".into()
            )
        );
        let v = policy.verdict(&agent(), &spec, resolved(&["prod"]));
        let ask = v.decision.into_ask().unwrap();
        assert_eq!(ask.prompt, "Agent session \"s\" wants to run item.get");
        assert_eq!(ask.scope, GrantScope::Never);
        let context = ask.context.unwrap();
        assert_eq!(context.rule, "user:prod");
        assert_eq!(context.target.unwrap().key(), "item");
        let mcp = Caller::Mcp { client: "m".into() };
        let v = policy.verdict(&mcp, &spec, resolved(&[]));
        assert_eq!(v.decision.into_ask().unwrap().scope, GrantScope::Action);
        // Allowed calls run, with the target handed to the handler; the
        // user's own aren't resolved.
        let out = call(&reg, agent(), "item.get", json!({ "tags": ["home"] })).unwrap();
        assert_eq!(out["approved"], json!(["home"]));
        let out = call(
            &reg,
            Caller::Cli { client: "c".into() },
            "item.get",
            json!({ "tags": ["private"] }),
        )
        .unwrap();
        assert_eq!(out["approved"], Value::Null);
        let err = call(&reg, agent(), "item.get", json!({ "tags": ["private"] })).unwrap_err();
        assert!(err.message.contains("private items"), "{err}");
    }

    #[test]
    fn policy_rules_and_policy_test() {
        let reg = registry();
        let user = Caller::Cli { client: "c".into() };
        let rules = call(&reg, user.clone(), "policy.rules", json!({})).unwrap();
        let listed: Vec<(&str, &str)> = rules["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["rule"].as_str().unwrap(),
                    r["conditions"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("fixed:secrets", "secret.set"),
                ("user:private", "tagged private"),
                ("user:prod", "item.*, tagged prod"),
                ("user:rule-3", "caller mcp"),
                ("builtin:reads", "read actions"),
                ("builtin:ask", "any call"),
            ]
        );
        let test = call(
            &reg,
            user.clone(),
            "policy.test",
            json!({ "caller": "mcp:x", "action": "item.get", "input": { "tags": ["prod"] } }),
        )
        .unwrap();
        assert_eq!(test["decision"], "ask");
        assert_eq!(test["rule"], "user:prod");
        assert_eq!(test["prompt"], "MCP client \"x\" wants to run item.get");
        assert_eq!(test["grant"], "never");
        assert_eq!(test["target"], json!({ "tags": ["prod"] }));
        assert_eq!(test["trace"].as_array().unwrap().len(), 3);
        let err = call(
            &reg,
            user.clone(),
            "policy.test",
            json!({ "action": "item.nope" }),
        )
        .unwrap_err();
        assert!(err.message.contains("no action \"item.nope\""), "{err}");
        let err = call(
            &reg,
            user,
            "policy.test",
            json!({ "caller": "cli", "action": "item.get" }),
        )
        .unwrap_err();
        assert!(err.message.contains("invalid caller"), "{err}");
    }
}
