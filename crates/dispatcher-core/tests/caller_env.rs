//! A client's forwarded secret variables: whatever arrives off the wire,
//! only `DISPATCHER_SECRET_*` is kept, and only that reaches a handler.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use dispatcher_core::CallerSecretEnv;
use dispatcher_core::action::{
    Action, ActionContext, ActionError, Caller, Invocation, Registry, SideEffect,
};
use dispatcher_core::secrets::CallerSecretEnvExt;
use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::json;

fn from_the_wire() -> CallerSecretEnv {
    serde_json::from_str(
        r#"{"HOME":"/home/x","AWS_SECRET_ACCESS_KEY":"aws","DISPATCHER_SECRET_X":"x"}"#,
    )
    .unwrap()
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct Empty {}

struct ShowEnv;

impl Action for ShowEnv {
    const ID: &'static str = "test.env";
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
fn dispatcher_only_keeps_dispatcher_secret_variables() {
    let env = from_the_wire().dispatcher_only();
    assert_eq!(env.names().collect::<Vec<_>>(), ["DISPATCHER_SECRET_X"]);
}

#[test]
fn a_handler_sees_only_dispatcher_secret_variables() {
    let mut builder = Registry::builder();
    builder.register(ShowEnv).unwrap();
    let registry = builder.build();
    // Even if a deserialized env reached the registry unfiltered.
    let invocation = Invocation::new("test.env", json!({}), Caller::Cli { client: "c".into() })
        .with_secret_env(Some(from_the_wire()));
    let out = futures::executor::block_on(registry.invoke(invocation)).unwrap();
    assert_eq!(out, json!(["DISPATCHER_SECRET_X"]));
}
