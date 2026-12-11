#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use dispatcher_core::action::{
    Action, ActionContext, ActionError, ActionId, ActionSpec, AllowAll, ApprovalPolicy,
    AuditOutcome, AuditRecord, AuditSink, Caller, Decision, ErasedHandler, ErrorCode, Invocation,
    Registry, RegistryBuilder, RegistryError, SideEffect,
};
use dispatcher_core::events::{Event, EventBus};
use futures::executor::block_on;
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

// ---- dummy actions ----

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct EchoInput {
    text: String,
    #[serde(default)]
    repeat: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
struct EchoOutput {
    text: String,
}

struct Echo;

impl Action for Echo {
    const ID: &'static str = "test.echo";
    const TITLE: &'static str = "Echo";
    const DESCRIPTION: &'static str = "Returns its input text.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = EchoInput;
    type Output = EchoOutput;

    fn run(
        &self,
        _cx: ActionContext,
        input: EchoInput,
    ) -> BoxFuture<'static, Result<EchoOutput, ActionError>> {
        async move {
            let n = input.repeat.unwrap_or(1) as usize;
            Ok(EchoOutput {
                text: input.text.repeat(n),
            })
        }
        .boxed()
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct Operands {
    a: i64,
    b: i64,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct AddInput {
    operands: Operands,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
struct AddOutput {
    sum: i64,
    offset: i64,
}

/// A service handlers read from the context.
struct Offset(i64);

struct Add;

impl Action for Add {
    const ID: &'static str = "test.add";
    const TITLE: &'static str = "Add";
    const DESCRIPTION: &'static str = "Adds two numbers plus the Offset service.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = AddInput;
    type Output = AddOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: AddInput,
    ) -> BoxFuture<'static, Result<AddOutput, ActionError>> {
        async move {
            let offset = cx.service::<Offset>()?;
            Ok(AddOutput {
                sum: input.operands.a + input.operands.b + offset.0,
                offset: offset.0,
            })
        }
        .boxed()
    }
}

#[derive(Default, Clone)]
struct CollectAudit(Arc<Mutex<Vec<AuditRecord>>>);

impl AuditSink for CollectAudit {
    fn record(&self, record: &AuditRecord) {
        self.0.lock().unwrap().push(record.clone());
    }
}

struct AskEverything;

impl ApprovalPolicy for AskEverything {
    fn check(&self, _caller: &Caller, spec: &ActionSpec, _input: &Value) -> Decision {
        Decision::Ask(format!("Run {}?", spec.title))
    }
}

fn builder() -> RegistryBuilder {
    let mut b = Registry::builder().service(Offset(100));
    b.register(Echo).unwrap().register(Add).unwrap();
    b
}

fn invoke(
    reg: &Registry,
    action: &str,
    input: Value,
    caller: Caller,
) -> Result<Value, ActionError> {
    block_on(reg.invoke(Invocation::new(action, input, caller)))
}

// ---- tests ----

#[test]
fn specs_have_object_input_schemas() {
    let reg = builder().build();
    let ids: Vec<_> = reg.specs().iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["test.add", "test.echo"], "sorted by id");

    let add = reg.spec("test.add").unwrap();
    assert_eq!(add.side_effect, SideEffect::Write);
    let schema = &add.input_schema;
    assert_eq!(
        schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["required"], json!(["operands"]));
    // Nested struct is inlined, not a $ref.
    assert_eq!(schema["properties"]["operands"]["type"], "object");
    assert!(schema["properties"]["operands"]["properties"]["a"].is_object());
    assert!(schema.get("$defs").is_none());
    assert!(!schema.to_string().contains("$ref"));
    assert_eq!(add.output_schema["type"], "object");

    let echo = reg.spec("test.echo").unwrap();
    assert!(echo.input_schema["properties"]["text"].is_object());
    assert!(reg.spec("test.nope").is_none());

    // Spec serializes for the wire.
    let wire = serde_json::to_value(echo).unwrap();
    assert_eq!(wire["id"], "test.echo");
    assert_eq!(wire["side_effect"], "read");
}

#[test]
fn valid_invoke() {
    let reg = builder().build();
    let out = invoke(
        &reg,
        "test.echo",
        json!({"text": "ab", "repeat": 2}),
        Caller::Ui,
    )
    .unwrap();
    assert_eq!(out, json!({"text": "abab"}));
}

#[test]
fn invalid_input_reports_paths() {
    let reg = builder().build();
    let err = invoke(
        &reg,
        "test.add",
        json!({"operands": {"a": "one"}}),
        Caller::Cli,
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    let details = err.details.unwrap();
    let paths: Vec<&str> = details
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"/operands/a"), "{details}");
    assert!(
        paths.contains(&"/operands"),
        "missing b reported at parent: {details}"
    );
    assert!(details[0]["message"].is_string());
}

#[test]
fn unknown_action_is_not_found() {
    let reg = builder().build();
    assert_eq!(
        invoke(&reg, "test.missing", json!({}), Caller::Ui)
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        invoke(&reg, "Not An Id", json!({}), Caller::Ui)
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
}

#[test]
fn duplicate_registration_fails() {
    let mut b = builder();
    let err = b.register(Echo).map(|_| ()).unwrap_err();
    assert!(
        matches!(err, RegistryError::Duplicate(ref id) if id == "test.echo"),
        "{err}"
    );
}

#[test]
fn default_policy_denies_agents_and_mcp() {
    let reg = builder().build();
    let input = json!({"text": "x"});
    let err = invoke(
        &reg,
        "test.echo",
        input.clone(),
        Caller::Agent {
            session: "s".into(),
        },
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(err.message.contains("test.echo"), "{}", err.message);
    let err = invoke(
        &reg,
        "test.echo",
        input.clone(),
        Caller::Mcp {
            client: "claude".into(),
        },
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(invoke(&reg, "test.echo", input, Caller::Cli).is_ok());
}

#[test]
fn ask_becomes_approval_required() {
    let reg = builder().policy(AskEverything).build();
    let err = invoke(&reg, "test.echo", json!({"text": "x"}), Caller::Ui).unwrap_err();
    assert_eq!(err.code, ErrorCode::ApprovalRequired);
    assert_eq!(err.message, "Run Echo?");
    assert_eq!(err.details.unwrap()["prompt"], "Run Echo?");
}

#[test]
fn events_are_emitted() {
    let bus = EventBus::new();
    let mut rx = bus.subscribe();
    let reg = builder().events(bus).build();

    invoke(&reg, "test.echo", json!({"text": "x"}), Caller::Ui).unwrap();
    invoke(&reg, "test.echo", json!({}), Caller::Cli).unwrap_err();

    match rx.try_recv().unwrap() {
        Event::ActionCompleted { id, caller, .. } => {
            assert_eq!(id, "test.echo");
            assert_eq!(caller, Caller::Ui);
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(
        rx.try_recv().unwrap(),
        Event::ActionFailed {
            id: "test.echo".into(),
            caller: Caller::Cli,
            code: ErrorCode::InvalidInput
        }
    );
    // The registry exposes its bus too.
    let mut rx2 = reg.events().subscribe();
    invoke(&reg, "test.echo", json!({"text": "y"}), Caller::Ui).unwrap();
    assert!(matches!(
        rx2.try_recv().unwrap(),
        Event::ActionCompleted { .. }
    ));
}

#[test]
fn audit_records_every_invocation() {
    let audit = CollectAudit::default();
    let reg = builder().audit(audit.clone()).build();
    invoke(&reg, "test.echo", json!({"text": "x"}), Caller::Ui).unwrap();
    invoke(
        &reg,
        "test.echo",
        json!({"text": "x"}),
        Caller::Agent {
            session: "s".into(),
        },
    )
    .unwrap_err();
    invoke(&reg, "test.nope", json!({}), Caller::Cli).unwrap_err();

    let records = audit.0.lock().unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].action, "test.echo");
    assert_eq!(records[0].input, json!({"text": "x"}));
    assert_eq!(records[0].outcome, AuditOutcome::Completed);
    assert!(records[0].ts > 0);
    assert!(matches!(
        records[1].outcome,
        AuditOutcome::Failed {
            code: ErrorCode::Denied,
            ..
        }
    ));
    assert_eq!(
        records[1].caller,
        Caller::Agent {
            session: "s".into()
        }
    );
    assert!(matches!(
        records[2].outcome,
        AuditOutcome::Failed {
            code: ErrorCode::NotFound,
            ..
        }
    ));
}

#[test]
fn services_and_missing_service() {
    let reg = builder().build();
    let out = invoke(
        &reg,
        "test.add",
        json!({"operands": {"a": 1, "b": 2}}),
        Caller::Ui,
    )
    .unwrap();
    assert_eq!(out, json!({"sum": 103, "offset": 100}));

    let mut b = Registry::builder();
    b.register(Add).unwrap();
    let reg = b.build();
    let err = invoke(
        &reg,
        "test.add",
        json!({"operands": {"a": 1, "b": 2}}),
        Caller::Ui,
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Internal);
    assert!(err.message.contains("Offset"), "{}", err.message);
}

#[test]
fn invoke_typed_round_trip_uses_pipeline() {
    let audit = CollectAudit::default();
    let reg = builder().audit(audit.clone()).build();
    let out = block_on(reg.invoke_typed::<Add>(
        AddInput {
            operands: Operands { a: 2, b: 3 },
        },
        Caller::Cli,
    ))
    .unwrap();
    assert_eq!(
        out,
        AddOutput {
            sum: 105,
            offset: 100
        }
    );

    // Policy still applies.
    let err = block_on(reg.invoke_typed::<Echo>(
        EchoInput {
            text: "x".into(),
            repeat: None,
        },
        Caller::Agent {
            session: "s".into(),
        },
    ))
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert_eq!(audit.0.lock().unwrap().len(), 2);
}

#[test]
fn dynamic_registration_with_handwritten_schema() {
    let spec = ActionSpec {
        id: ActionId::new("plugin.shout").unwrap(),
        title: "Shout".into(),
        description: "Uppercases text.".into(),
        side_effect: SideEffect::Read,
        input_schema: json!({
            "type": "object",
            "properties": {"text": {"type": "string", "minLength": 1}},
            "required": ["text"],
            "additionalProperties": false
        }),
        output_schema: json!({"type": "string"}),
    };
    let handler: Arc<dyn ErasedHandler> = Arc::new(|_cx: ActionContext, input: Value| {
        async move {
            let text = input["text"].as_str().unwrap_or_default().to_uppercase();
            Ok(Value::String(text))
        }
        .boxed()
    });
    let mut b = Registry::builder().policy(AllowAll);
    b.register_dynamic(spec.clone(), Arc::clone(&handler))
        .unwrap();
    let reg = b.build();

    let caller = Caller::Mcp { client: "c".into() };
    assert_eq!(
        invoke(&reg, "plugin.shout", json!({"text": "hi"}), caller.clone()).unwrap(),
        json!("HI")
    );
    let err = invoke(&reg, "plugin.shout", json!({"text": "", "x": 1}), caller).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert_eq!(err.details.unwrap().as_array().unwrap().len(), 2);

    // Non-object input schemas are rejected at registration.
    let mut bad = spec;
    bad.id = ActionId::new("plugin.bad").unwrap();
    bad.input_schema = json!({"type": "string"});
    let mut b = Registry::builder();
    assert!(matches!(
        b.register_dynamic(bad, handler).map(|_| ()),
        Err(RegistryError::InvalidSchema { which: "input", .. })
    ));
}

#[test]
fn concurrent_invokes() {
    let reg = builder().build();
    let handles: Vec<_> = (0..16)
        .map(|i| {
            let reg = Arc::clone(&reg);
            std::thread::spawn(move || {
                (0..50)
                    .map(|j| {
                        let out = invoke(
                            &reg,
                            "test.add",
                            json!({"operands": {"a": i, "b": j}}),
                            Caller::Ui,
                        )
                        .unwrap();
                        assert_eq!(out["sum"], json!(i + j + 100));
                    })
                    .count()
            })
        })
        .collect();
    let total: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(total, 800);
}

#[test]
fn cancelled_before_handler() {
    let reg = builder().build();
    let inv = Invocation::new("test.echo", json!({"text": "x"}), Caller::Ui);
    inv.cancel.cancel();
    let err = block_on(reg.invoke(inv)).unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);
}
