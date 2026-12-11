//! Runtime actions: `Registry::register_runtime`, `unregister_runtime` and
//! `replace_runtime`, and the `ActionsChanged` event.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use dispatcher_core::action::{
    Action, ActionContext, ActionError, ActionId, ActionSpec, Caller, ErasedHandler, ErrorCode,
    Invocation, Registry, RegistryError, SideEffect,
};
use dispatcher_core::events::Event;
use futures::executor::block_on;
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

#[derive(Serialize, Deserialize, JsonSchema)]
struct Empty {}

struct Built;

impl Action for Built {
    const ID: &'static str = "test.built";
    const TITLE: &'static str = "Built";
    const DESCRIPTION: &'static str = "Registered on the builder.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = Empty;
    type Output = Empty;
    fn run(
        &self,
        _cx: ActionContext,
        _input: Empty,
    ) -> BoxFuture<'static, Result<Empty, ActionError>> {
        async { Ok(Empty {}) }.boxed()
    }
}

fn registry() -> Arc<Registry> {
    let mut b = Registry::builder();
    b.register(Built).unwrap();
    b.build()
}

fn cli() -> Caller {
    Caller::Cli { client: "t".into() }
}

fn invoke(
    reg: &Registry,
    action: &str,
    input: Value,
    caller: Caller,
) -> Result<Value, ActionError> {
    block_on(reg.invoke(Invocation::new(action, input, caller)))
}

fn spec(id: &str, description: &str) -> ActionSpec {
    ActionSpec {
        id: ActionId::new(id).unwrap(),
        title: id.into(),
        description: description.into(),
        side_effect: SideEffect::External,
        long_running: false,
        input_schema: json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
        output_schema: json!({}),
    }
}

/// A handler that returns `tag`, so tests can tell handlers apart.
fn tagged(tag: &'static str) -> Arc<dyn ErasedHandler> {
    Arc::new(move |_cx: ActionContext, _input: Value| async move { Ok(json!(tag)) }.boxed())
}

type Change = (Vec<String>, Vec<String>);

fn changes(rx: &mut broadcast::Receiver<Event>) -> Vec<Change> {
    let mut seen = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let Event::ActionsChanged { added, removed } = event {
            seen.push((added, removed));
        }
    }
    seen
}

fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn register_invoke_and_unregister() {
    let reg = registry();
    let mut rx = reg.events().subscribe();
    reg.register_runtime(spec("mcp.srv.tool", "x"), tagged("one"))
        .unwrap();

    assert_eq!(reg.runtime_ids(), ["mcp.srv.tool"]);
    let all: Vec<String> = reg.specs().iter().map(|s| s.id.to_string()).collect();
    assert_eq!(
        all,
        ["mcp.srv.tool", "test.built"],
        "sorted across both tables"
    );
    assert_eq!(reg.spec("mcp.srv.tool").unwrap().description, "x");
    assert_eq!(
        invoke(&reg, "mcp.srv.tool", json!({"n": 1}), cli()).unwrap(),
        json!("one")
    );
    // Validation and the policy apply as for any action.
    let err = invoke(&reg, "mcp.srv.tool", json!({"n": "x"}), cli()).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    let agent = Caller::Agent {
        session: "s".into(),
    };
    let err = invoke(&reg, "mcp.srv.tool", json!({}), agent).unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied, "DefaultPolicy denies agents");

    assert!(reg.unregister_runtime("mcp.srv.tool"));
    assert!(!reg.unregister_runtime("mcp.srv.tool"));
    assert!(!reg.unregister_runtime("test.built"), "built actions stay");
    assert!(reg.spec("test.built").is_some());
    let err = invoke(&reg, "mcp.srv.tool", json!({}), cli()).unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);

    assert_eq!(
        changes(&mut rx),
        [
            (ids(&["mcp.srv.tool"]), vec![]),
            (vec![], ids(&["mcp.srv.tool"]))
        ]
    );
}

#[test]
fn taken_ids_and_bad_schemas_are_refused() {
    let reg = registry();
    let mut rx = reg.events().subscribe();
    assert!(matches!(
        reg.register_runtime(spec("test.built", ""), tagged("x")),
        Err(RegistryError::Duplicate(id)) if id == "test.built"
    ));
    reg.register_runtime(spec("mcp.a.b", ""), tagged("x"))
        .unwrap();
    assert!(matches!(
        reg.register_runtime(spec("mcp.a.b", ""), tagged("y")),
        Err(RegistryError::Duplicate(_))
    ));
    let mut bad = spec("mcp.a.c", "");
    bad.input_schema = json!({"type": "array"});
    assert!(matches!(
        reg.register_runtime(bad, tagged("x")),
        Err(RegistryError::InvalidSchema { which: "input", .. })
    ));
    assert_eq!(
        changes(&mut rx).len(),
        1,
        "only the successful registration"
    );
}

#[test]
fn replace_swaps_a_group_atomically() {
    let reg = registry();
    reg.register_runtime(spec("other.x.y", ""), tagged("other"))
        .unwrap();
    reg.replace_runtime(
        "mcp.s.",
        vec![
            (spec("mcp.s.keep", "same"), tagged("v1")),
            (spec("mcp.s.change", "old"), tagged("v1")),
            (spec("mcp.s.drop", ""), tagged("v1")),
        ],
    )
    .unwrap();
    let mut rx = reg.events().subscribe();

    reg.replace_runtime(
        "mcp.s.",
        vec![
            (spec("mcp.s.keep", "same"), tagged("v2")),
            (spec("mcp.s.change", "new"), tagged("v2")),
            (spec("mcp.s.new", ""), tagged("v2")),
        ],
    )
    .unwrap();
    assert_eq!(
        changes(&mut rx),
        [(
            ids(&["mcp.s.change", "mcp.s.new"]),
            ids(&["mcp.s.change", "mcp.s.drop"]),
        )]
    );
    assert_eq!(
        reg.runtime_ids(),
        ["mcp.s.change", "mcp.s.keep", "mcp.s.new", "other.x.y"]
    );
    // An unchanged spec still gets the new handler (a reconnect's session).
    assert_eq!(
        invoke(&reg, "mcp.s.keep", json!({}), cli()).unwrap(),
        json!("v2")
    );

    // The same specs again: handlers swap, no event.
    reg.replace_runtime(
        "mcp.s.",
        vec![
            (spec("mcp.s.keep", "same"), tagged("v3")),
            (spec("mcp.s.change", "new"), tagged("v3")),
            (spec("mcp.s.new", ""), tagged("v3")),
        ],
    )
    .unwrap();
    assert!(changes(&mut rx).is_empty());
    assert_eq!(
        invoke(&reg, "mcp.s.new", json!({}), cli()).unwrap(),
        json!("v3")
    );

    // A bad entry, or an id taken outside the group, changes nothing.
    let mut bad = spec("mcp.s.bad", "");
    bad.input_schema = json!(true);
    assert!(
        reg.replace_runtime("mcp.s.", vec![(bad, tagged("v4"))])
            .is_err()
    );
    assert!(matches!(
        reg.replace_runtime("mcp.s.", vec![(spec("other.x.y", ""), tagged("v4"))]),
        Err(RegistryError::Duplicate(id)) if id == "other.x.y"
    ));
    assert!(matches!(
        reg.replace_runtime("mcp.s.", vec![(spec("test.built", ""), tagged("v4"))]),
        Err(RegistryError::Duplicate(_))
    ));
    assert_eq!(reg.runtime_ids().len(), 4);
    assert!(changes(&mut rx).is_empty());

    // Empty removes the group, and only the group.
    reg.replace_runtime("mcp.s.", Vec::new()).unwrap();
    assert_eq!(reg.runtime_ids(), ["other.x.y"]);
    assert_eq!(
        changes(&mut rx),
        [(vec![], ids(&["mcp.s.change", "mcp.s.keep", "mcp.s.new"]))]
    );
}

#[test]
fn readers_and_writers_run_concurrently() {
    let reg = registry();
    let writer = {
        let reg = Arc::clone(&reg);
        std::thread::spawn(move || {
            for i in 0..200 {
                let tag = if i % 2 == 0 { "even" } else { "odd" };
                reg.replace_runtime("mcp.c.", vec![(spec("mcp.c.t", ""), tagged(tag))])
                    .unwrap();
            }
        })
    };
    for _ in 0..200 {
        // Either not yet registered or one of the two handlers.
        match invoke(&reg, "mcp.c.t", json!({}), cli()) {
            Ok(v) => assert!(v == json!("even") || v == json!("odd")),
            Err(e) => assert_eq!(e.code, ErrorCode::NotFound),
        }
        let _ = reg.specs();
    }
    writer.join().unwrap();
}

#[test]
fn actions_changed_serializes_for_the_wire() {
    let event = Event::ActionsChanged {
        added: ids(&["mcp.a.b"]),
        removed: vec![],
    };
    let wire = serde_json::to_value(&event).unwrap();
    assert_eq!(
        wire,
        json!({"type": "actions_changed", "added": ["mcp.a.b"], "removed": []})
    );
    assert_eq!(serde_json::from_value::<Event>(wire).unwrap(), event);
}
