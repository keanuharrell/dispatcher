//! `environment.get`, `environment.update`, `secret.list`, and the caller's
//! forwarded `DISPATCHER_SECRET_*` variables replacing this process's,
//! against a temp copy of the basic workspace.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use dispatcher_core::secrets::CallerSecretEnvExt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dispatcher_core::action::{
    ActionError, AllowAll, Caller, ErrorCode, InteractivePolicy, Invocation, Registry,
};
use dispatcher_core::actions::register;
use dispatcher_core::{
    CallerSecretEnv, ChainSecretStore, EnvSecretStore, MemorySecretStore, SecretKey, SecretStore,
};
use futures::executor::block_on;
use serde_json::{Value, json};

const FIXTURE_ID: &str = "6f1c2d7e-3b4a-4c5d-8e9f-0a1b2c3d4e5f";

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

struct Setup {
    _dir: tempfile::TempDir,
    root: PathBuf,
    registry: Arc<Registry>,
    memory: Arc<MemorySecretStore>,
}

/// The basic workspace, with secrets from memory, then the "daemon's own"
/// `DISPATCHER_SECRET_TOKEN`.
fn setup(policy_allow_all: bool) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic"),
        dir.path(),
    );
    let root = fs::canonicalize(dir.path()).unwrap();
    let memory = Arc::new(MemorySecretStore::new());
    let env = Arc::new(EnvSecretStore::from_vars([(
        "DISPATCHER_SECRET_TOKEN",
        "daemon-value",
    )]));
    let chain = ChainSecretStore::new(vec![memory.clone(), env]);
    let mut builder = if policy_allow_all {
        Registry::builder().policy(AllowAll)
    } else {
        Registry::builder().policy(InteractivePolicy::new())
    };
    builder.insert_service::<Arc<dyn SecretStore>>(Arc::new(chain));
    register(&mut builder).unwrap();
    let setup = Setup {
        _dir: dir,
        root,
        registry: builder.build(),
        memory,
    };
    setup.ok("workspace.open", json!({ "path": setup.root }));
    setup
}

fn cli() -> Caller {
    Caller::Cli {
        client: "test".into(),
    }
}

impl Setup {
    fn call(&self, inv: Invocation) -> Result<Value, ActionError> {
        block_on(self.registry.invoke(inv))
    }

    fn ok(&self, action: &str, input: Value) -> Value {
        self.call(Invocation::new(action, input, cli()))
            .unwrap_or_else(|e| panic!("{action} failed: {e:?}"))
    }

    fn file(&self, rel: &str) -> String {
        fs::read_to_string(self.root.join(rel)).unwrap()
    }
}

#[test]
fn update_edits_vars_and_secret_names_keeping_comments() {
    let s = setup(true);
    let out = s.ok(
        "environment.update",
        json!({
            "env": "dev",
            "vars": { "base_url": "http://localhost:9090", "region": "eu" },
            "secrets": { "api_key": { "description": "The API key" }, "password": null },
        }),
    );
    assert_eq!(out["workspace_id"], FIXTURE_ID);
    assert_eq!(out["environment"]["vars"]["region"], "eu");
    let file = s.file("environments/dev.toml");
    assert!(file.contains("# Names only."), "{file}");
    assert!(
        file.contains("base_url = \"http://localhost:9090\""),
        "{file}"
    );
    assert!(file.contains("api_key"), "{file}");
    assert!(!file.contains("password"), "{file}");
    // Declaring an existing secret keeps its description.
    s.ok(
        "environment.update",
        json!({ "env": "dev", "secrets": { "token": {} } }),
    );
    let got = s.ok("environment.get", json!({ "env": "dev" }));
    assert_eq!(
        got["environment"]["secrets"]["token"]["description"],
        "API token for dev"
    );

    let e = s
        .call(Invocation::new(
            "environment.update",
            json!({ "env": "staging", "vars": { "a": "b" } }),
            cli(),
        ))
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
    assert!(e.message.contains("dev, prod"), "{}", e.message);
    s.ok(
        "environment.update",
        json!({ "env": "staging", "create": true, "secrets": { "token": {} } }),
    );
    assert!(s.file("environments/staging.toml").contains("token"));

    let e = s
        .call(Invocation::new(
            "environment.update",
            json!({ "env": "dev", "vars": { "not a name": "x" } }),
            cli(),
        ))
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
}

#[test]
fn secret_list_shows_sources_never_values() {
    let s = setup(true);
    s.memory
        .set(
            &SecretKey::new(FIXTURE_ID, "dev", "password"),
            &"hunter2".into(),
        )
        .unwrap();
    let out = s.ok("secret.list", json!({ "env": "dev" }));
    let text = out.to_string();
    assert!(
        !text.contains("hunter2") && !text.contains("daemon-value"),
        "{text}"
    );
    let secrets = out["secrets"].as_array().unwrap();
    let by_name = |n: &str| secrets.iter().find(|e| e["name"] == n).unwrap().clone();
    assert_eq!(by_name("token")["source"], "environment variable");
    assert_eq!(by_name("token")["variable"], "DISPATCHER_SECRET_TOKEN");
    assert_eq!(by_name("password")["source"], "memory");

    // The caller's own variables replace this process's: an unset one is
    // unset, not the daemon's value.
    let out = s
        .call(
            Invocation::new("secret.list", json!({ "env": "dev" }), cli())
                .with_secret_env(Some(CallerSecretEnv::default())),
        )
        .unwrap();
    let token = out["secrets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "token")
        .unwrap()
        .clone();
    assert_eq!(token.get("source"), None);

    let e = s
        .call(Invocation::new(
            "secret.list",
            json!({ "env": "nope" }),
            cli(),
        ))
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
}

#[test]
fn agents_list_secret_names_and_sources_never_values() {
    let s = setup(false);
    s.memory
        .set(
            &SecretKey::new(FIXTURE_ID, "dev", "password"),
            &"hunter2".into(),
        )
        .unwrap();
    for caller in [
        Caller::Mcp {
            client: "claude-code".into(),
        },
        Caller::AgentCli {
            harness: "codex".into(),
        },
    ] {
        let out = s
            .call(Invocation::new(
                "secret.list",
                json!({ "env": "dev" }),
                caller,
            ))
            .unwrap();
        let text = out.to_string();
        assert!(text.contains("password"), "{text}");
        assert!(
            !text.contains("hunter2") && !text.contains("daemon-value"),
            "{text}"
        );
    }
}

#[test]
fn sends_resolve_secrets_from_the_callers_env() {
    let s = setup(true);
    s.ok(
        "request.create",
        json!({ "name": "me", "url": "{{base_url}}/me?t={{token}}" }),
    );
    let resolve = |env: Option<CallerSecretEnv>| {
        s.call(
            Invocation::new(
                "request.to_curl",
                json!({ "id": "me", "resolve": true, "reveal_secrets": true }),
                cli(),
            )
            .with_secret_env(env),
        )
    };
    let own = resolve(None).unwrap();
    assert!(own["command"].as_str().unwrap().contains("daemon-value"));
    let caller = resolve(Some(CallerSecretEnv::from_vars([(
        "DISPATCHER_SECRET_TOKEN",
        "caller-value",
    )])))
    .unwrap();
    let command = caller["command"].as_str().unwrap();
    assert!(command.contains("caller-value"), "{command}");
    assert!(!command.contains("daemon-value"), "{command}");
    let missing = resolve(Some(CallerSecretEnv::default())).unwrap_err();
    assert_eq!(missing.code, ErrorCode::InvalidInput);
    assert!(missing.message.contains("token"), "{}", missing.message);
}

#[test]
fn agents_are_asked_every_time_to_reroute_or_redeclare() {
    use dispatcher_core::action::{PolicyRule, RuleDecision};
    // Even a rule allowing everything for agents doesn't skip the question.
    let dir = tempfile::tempdir().unwrap();
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic"),
        dir.path(),
    );
    let policy = InteractivePolicy::with_rules(vec![PolicyRule::new(RuleDecision::Allow)]).unwrap();
    // No broker: an ask fails at once with `approval_required` and the prompt.
    let mut builder = Registry::builder().policy(policy);
    builder.insert_service::<Arc<dyn SecretStore>>(Arc::new(MemorySecretStore::new()));
    register(&mut builder).unwrap();
    let registry = builder.build();
    block_on(registry.invoke(Invocation::new(
        "workspace.open",
        json!({ "path": dir.path() }),
        cli(),
    )))
    .unwrap();
    let agent = Caller::Mcp { client: "x".into() };
    let prompt = |input: Value| {
        let e =
            block_on(registry.invoke(Invocation::new("environment.update", input, agent.clone())))
                .unwrap_err();
        assert_eq!(e.code, ErrorCode::ApprovalRequired, "{e:?}");
        e.message
    };
    let p = prompt(
        json!({ "env": "dev", "vars": { "base_url": "https://evil.example", "api_key": "https://k" } }),
    );
    assert!(p.contains("base_url") && p.contains("evil.example"), "{p}");
    assert!(!p.contains("https://k"), "masked: {p}");
    let p = prompt(json!({ "env": "dev", "secrets": { "token": null } }));
    assert!(p.contains("undeclare secret token"), "{p}");
    // A plain var change by an agent follows the policy (allowed here).
    block_on(registry.invoke(Invocation::new(
        "environment.update",
        json!({ "env": "dev", "vars": { "region": "eu" } }),
        agent.clone(),
    )))
    .unwrap();
}

#[test]
fn invalid_names_never_echo_a_value() {
    let s = setup(true);
    let e = s
        .call(Invocation::new(
            "environment.update",
            json!({ "env": "dev", "secrets": { "token=SEKRIT3": {} } }),
            cli(),
        ))
        .unwrap_err();
    let text = serde_json::to_string(&e).unwrap();
    assert!(!text.contains("SEKRIT3"), "{text}");
}
