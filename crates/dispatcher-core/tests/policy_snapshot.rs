//! A byte-for-byte snapshot of what the approval policy shows people and
//! agents: `policy.test` explanations, `policy.rules` listings, rule and
//! file errors, the decisions (prompts, grant scopes, approval contexts)
//! of [`InteractivePolicy`] and the errors an agent gets from the registry.
//!
//! The expected text is `tests/snapshots/policy.txt`. Run with
//! `UPDATE_SNAPSHOTS=1` to rewrite it, then review the diff: any change is a
//! change to user-visible behavior.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dispatcher_core::action::{
    ApprovalBroker, ApprovalPolicy, BrokerMode, Caller, Decision, GrantScope, InteractivePolicy,
    Invocation, Registry, TargetCheck,
};
use dispatcher_core::policy::PolicyService;
use futures::executor::block_on;
use serde_json::{Value, json};

const WS_ID: &str = "0b8f1c2e-1111-4222-8333-944455556666";

/// A workspace with `dev`, `prod` and `staging` environments, saved
/// requests and a committed policy file.
fn workspace(dir: &Path) -> PathBuf {
    let root = dir.join("shop");
    fs::create_dir_all(root.join("environments")).unwrap();
    fs::create_dir_all(root.join("requests")).unwrap();
    fs::write(
        root.join("dispatcher.toml"),
        format!(
            "format = 1\nname = \"Shop API\"\nid = \"{WS_ID}\"\n\
             default_environment = \"dev\"\n[vars]\nversion = \"v2\"\n"
        ),
    )
    .unwrap();
    fs::write(
        root.join("environments/dev.toml"),
        "[vars]\nbase = \"https://api.dev.example.com\"\n[secrets]\napi_token = {}\n",
    )
    .unwrap();
    fs::write(
        root.join("environments/prod.toml"),
        "[vars]\nbase = \"https://api.example.com\"\n[secrets]\ntoken = { description = \"API token\" }\n",
    )
    .unwrap();
    fs::write(
        root.join("environments/staging.toml"),
        "[vars]\nbase = \"https://api.staging.example.com\"\n",
    )
    .unwrap();
    fs::write(
        root.join("requests/create-user.toml"),
        "name = \"Create user\"\nmethod = \"POST\"\nurl = \"{{base}}/{{version}}/users\"\n\
         [[query]]\nname = \"token\"\nvalue = \"{{token}}\"\n",
    )
    .unwrap();
    fs::write(
        root.join("requests/list-users.toml"),
        "name = \"List users\"\nmethod = \"GET\"\nurl = \"{{base}}/{{version}}/users\"\n",
    )
    .unwrap();
    fs::write(
        root.join("requests/literal.toml"),
        "name = \"Literal\"\nmethod = \"DELETE\"\nurl = \"https://api.dev.example.com/x\"\n",
    )
    .unwrap();
    fs::write(
        root.join("dispatcher.policy.toml"),
        r#"# The team's rules.
[[rule]]
id = "no-prod-deletes"
note = "deletes in production go through the release process"
env = "prod*"
method = "DELETE"
decision = "deny"

[[rule]]
id = "staging-asks"
env = "staging"
decision = "ask"
allow_session = false

[[rule]]
id = "loosen"
host = "*"
decision = "allow"
"#,
    )
    .unwrap();
    root
}

const USER_RULES: &str = r#"# My rules.
[approvals]
timeout = "2m"
no_responder_timeout = 3

[[rule]]
id = "codex-denied"
caller = "agent-cli:codex"
action = "request.*"
decision = "deny"

[[rule]]
note = "the public API is fine to read"
host = ["api.example.com", "*.example.org"]
method = "read"
decision = "allow"

[[rule]]
id = "prod-writes"
env = "prod"
method = ["POST", "PUT"]
decision = "ask"
allow_session = false

[[rule]]
id = "claude-reads"
caller = "mcp:claude-code"
effect = "read"
decision = "allow"

[[rule]]
id = "lan"
host = "10.0.0.0/8"
decision = "allow"
"#;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    tmp: String,
    tmp_canonical: String,
    policy: InteractivePolicy,
    reg: Arc<Registry>,
}

fn fixture(broker: Option<ApprovalBroker>) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = workspace(dir.path());
    let path = dir.path().join("policy.toml");
    fs::write(&path, USER_RULES).unwrap();
    let policy = InteractivePolicy::from_service(Arc::new(PolicyService::with_file(&path)));
    let mut b = Registry::builder().policy(policy.clone());
    if let Some(broker) = broker {
        b = b.approvals(broker);
    }
    dispatcher_core::actions::register(&mut b).unwrap();
    let reg = b.build();
    block_on(reg.invoke(Invocation::new(
        "workspace.open",
        json!({ "path": root }),
        Caller::Ui {
            client: "window".into(),
        },
    )))
    .unwrap();
    let tmp = dir.path().display().to_string();
    let tmp_canonical = fs::canonicalize(dir.path()).unwrap().display().to_string();
    Fixture {
        _dir: dir,
        root,
        tmp,
        tmp_canonical,
        policy,
        reg,
    }
}

impl Fixture {
    fn clean(&self, text: &str) -> String {
        text.replace(&self.tmp_canonical, "<tmp>")
            .replace(&self.tmp, "<tmp>")
    }

    /// Pretty JSON with object keys sorted, whatever `serde_json`'s
    /// features in this build.
    fn json(&self, value: &Value) -> String {
        self.clean(&serde_json::to_string_pretty(&sorted(value)).unwrap())
    }

    fn call(&self, action: &str, input: Value, caller: Caller) -> String {
        let result = block_on(self.reg.invoke(Invocation::new(action, input, caller)));
        match result {
            Ok(v) => self.json(&v),
            Err(e) => self.clean(&format!(
                "error {:?}: {}\ndetails: {}",
                e.code,
                e.message,
                serde_json::to_string(&e.details.as_ref().map(sorted)).unwrap()
            )),
        }
    }

    fn decide(&self, caller: &Caller, action: &str, input: &Value) -> String {
        let spec = self.reg.spec(action).unwrap();
        let (decision, check) = self.policy.check_with_target(caller, &spec, input);
        let mut out = describe(&decision);
        let check = match check {
            TargetCheck::NotApplicable => "not applicable".to_owned(),
            TargetCheck::Unresolved => "unresolved".to_owned(),
            TargetCheck::Resolved(t) => format!(
                "resolved {}: {}",
                t.key(),
                serde_json::to_string(&sorted(&t.to_json())).unwrap()
            ),
        };
        let _ = write!(out, "\ntarget: {check}");
        self.clean(&out)
    }
}

/// `value` as compact JSON, keys sorted.
fn j(value: &Value) -> String {
    sorted(value).to_string()
}

fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k.clone(), sorted(v)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

fn scope_text(scope: &GrantScope) -> String {
    match scope {
        GrantScope::Action => "action".to_owned(),
        GrantScope::Key(k) => format!("key {k:?}"),
        GrantScope::Never => "never".to_owned(),
    }
}

fn describe(decision: &Decision) -> String {
    match decision {
        Decision::Allow => "allow".to_owned(),
        Decision::Deny(reason) => format!("deny: {reason}"),
        Decision::Ask(prompt) => format!("ask: {prompt}\nscope: action"),
        Decision::AskScoped { prompt, scope } => format!(
            "ask: {prompt}\nscope: {}",
            scope_text(&GrantScope::from_scope(scope.clone()))
        ),
        Decision::AskWith(ask) => format!(
            "ask: {}\nscope: {}\ncontext: {}",
            ask.prompt,
            scope_text(&ask.scope),
            serde_json::to_string(&ask.context).unwrap()
        ),
    }
}

fn callers() -> Vec<Caller> {
    vec![
        Caller::Mcp {
            client: "claude-code".into(),
        },
        Caller::Agent {
            session: "s1".into(),
        },
        Caller::AgentCli {
            harness: "codex".into(),
        },
        Caller::AgentCli {
            harness: "claude-code".into(),
        },
        Caller::Ui {
            client: "window".into(),
        },
        Caller::Cli {
            client: "dispatch".into(),
        },
    ]
}

fn section(out: &mut String, title: &str) {
    let _ = write!(out, "\n=== {title}\n");
}

fn render() -> String {
    let mut out = String::new();
    let fx = fixture(None);
    let ui = Caller::Ui {
        client: "window".into(),
    };

    section(&mut out, "policy.rules");
    out.push_str(&fx.call("policy.rules", json!({}), ui.clone()));
    out.push('\n');

    // policy.test, across callers, actions, URLs and environments.
    let tests: Vec<Value> = vec![
        json!({}),
        json!({ "url": "http://localhost:3000/health" }),
        json!({ "url": "http://10.1.2.3/x", "method": "DELETE" }),
        json!({ "url": "http://192.168.1.10/", "method": "POST" }),
        json!({ "url": "https://printer.local/status" }),
        json!({ "url": "https://api.example.com/users" }),
        json!({ "url": "https://api.example.com/users", "method": "POST" }),
        json!({ "url": "https://api.example.com/users", "method": "POST", "inline": true }),
        json!({ "url": "https://docs.example.org/x?api_key=abc&q=1" }),
        json!({ "url": "{{base}}/users", "env": "prod" }),
        json!({ "url": "{{base}}/users", "env": "prod", "method": "POST" }),
        json!({ "url": "{{base}}/users", "env": "prod", "method": "DELETE" }),
        json!({ "url": "{{base}}/users", "env": "dev" }),
        json!({ "url": "{{base}}/users", "env": "dev", "inline": true }),
        json!({ "url": "{{base}}/users", "env": "staging" }),
        json!({ "url": "{{base}}/users", "env": "staging", "method": "PATCH" }),
        json!({ "url": "https://{{api_token}}.example.com/" }),
        json!({ "url": "http://evil.com\\@localhost/" }),
        json!({ "action": "request.get", "effect": "read" }),
        json!({ "action": "request.create" }),
        json!({ "action": "secret.set" }),
        json!({ "action": "secret.list", "effect": "read" }),
        json!({ "action": "secret.delete", "effect": "external" }),
        json!({ "action": "approval.respond" }),
        json!({ "action": "policy.add" }),
        json!({ "action": "policy.remove" }),
        json!({ "action": "policy.rules", "effect": "read" }),
        json!({ "action": "workspace.open", "effect": "read" }),
    ];
    for caller in [
        "mcp:claude-code",
        "agent:s1",
        "agent-cli:codex",
        "agent-cli:claude-code",
        "mcp",
        "ui",
        "cli:dispatch",
    ] {
        for test in &tests {
            let mut input = test.clone();
            input["caller"] = json!(caller);
            section(&mut out, &format!("policy.test {}", j(&input)));
            out.push_str(&fx.call("policy.test", input, ui.clone()));
            out.push('\n');
        }
    }
    for bad in [
        json!({ "caller": "robot:x" }),
        json!({ "action": "Bad Id" }),
        json!({ "workspace": "nope", "url": "https://x.example/" }),
    ] {
        section(&mut out, &format!("policy.test {}", j(&bad)));
        out.push_str(&fx.call("policy.test", bad, ui.clone()));
        out.push('\n');
    }

    // Rule and file errors.
    for rule in [
        json!({ "decision": "allow", "host": "x:1" }),
        json!({ "decision": "allow", "host": [] }),
        json!({ "decision": "allow", "env": " " }),
        json!({ "decision": "allow", "method": "PO ST" }),
        json!({ "decision": "allow", "caller": "robot" }),
        json!({ "decision": "allow", "caller": "mcp:" }),
        json!({ "decision": "allow", "action": "" }),
        json!({ "decision": "allow", "id": "Bad Id" }),
        json!({ "decision": "allow", "allow_session": false }),
        json!({ "decision": "allow", "id": "lan" }),
        json!({ "decision": "allow", "hots": "x" }),
        json!({ "decision": "maybe" }),
    ] {
        section(&mut out, &format!("policy.add {}", j(&rule)));
        out.push_str(&fx.call("policy.add", json!({ "rule": rule }), ui.clone()));
        out.push('\n');
    }
    for (rule, first) in [
        (
            json!({ "decision": "allow", "host": "api.example.net", "env": ["dev", "test"] }),
            false,
        ),
        (
            json!({ "decision": "deny", "action": "request.delete", "note": "never" }),
            true,
        ),
        (json!({ "decision": "ask", "caller": "agent" }), false),
        (json!({ "decision": "ask", "effect": "write" }), false),
    ] {
        section(&mut out, &format!("policy.add {} first={first}", j(&rule)));
        out.push_str(&fx.call(
            "policy.add",
            json!({ "rule": rule, "first": first }),
            ui.clone(),
        ));
        out.push('\n');
    }
    section(&mut out, "policy file after adds");
    out.push_str(&fs::read_to_string(fx.policy.service().path().unwrap()).unwrap());
    for id in ["deny-request-delete", "user:ask-agent", "nope"] {
        section(&mut out, &format!("policy.remove {id}"));
        out.push_str(&fx.call("policy.remove", json!({ "id": id }), ui.clone()));
        out.push('\n');
    }
    section(&mut out, "policy file after removes");
    out.push_str(&fs::read_to_string(fx.policy.service().path().unwrap()).unwrap());
    section(&mut out, "agents may not change rules");
    out.push_str(&fx.call(
        "policy.add",
        json!({ "rule": { "decision": "allow" } }),
        Caller::Mcp {
            client: "claude-code".into(),
        },
    ));
    out.push('\n');

    // An invalid user file keeps the last good rules; an invalid workspace
    // file asks for everything.
    let path = fx.policy.service().path().unwrap().to_owned();
    for text in [
        "[[rule]]\ndecision = \"allow\"\nhost = \"a b\"\n",
        "[[rule]]\nid = \"a\"\ndecision = \"allow\"\n[[rule]]\nid = \"a\"\ndecision = \"ask\"\n",
        "[approvals]\ntimeout = \"later\"\n",
        "[approvals]\nwhen = 1\n",
        "not toml",
    ] {
        fs::write(&path, text).unwrap();
        section(&mut out, &format!("invalid user file {text:?}"));
        out.push_str(&fx.call("policy.rules", json!({}), ui.clone()));
        out.push('\n');
    }
    fs::write(&path, USER_RULES).unwrap();
    let ws_file = fx.root.join("dispatcher.policy.toml");
    let ws_text = fs::read_to_string(&ws_file).unwrap();
    fs::write(&ws_file, "[[rule]]\ndecision = \"sometimes\"\n").unwrap();
    section(&mut out, "invalid workspace file");
    out.push_str(&fx.call("policy.rules", json!({}), ui.clone()));
    out.push('\n');
    section(&mut out, "policy.test with an invalid workspace file");
    out.push_str(&fx.call(
        "policy.test",
        json!({ "url": "http://localhost/", "caller": "mcp:claude-code" }),
        ui.clone(),
    ));
    out.push('\n');
    fs::write(&ws_file, ws_text).unwrap();

    // InteractivePolicy's decisions: prompts, grant scopes and contexts.
    let decisions: Vec<(&str, Value)> = vec![
        (
            "request.send",
            json!({ "id": "create-user", "env": "prod" }),
        ),
        (
            "request.send",
            json!({ "id": "create-user", "env": "staging" }),
        ),
        ("request.send", json!({ "id": "list-users", "env": "prod" })),
        ("request.send", json!({ "id": "list-users" })),
        ("request.send", json!({ "id": "literal" })),
        ("request.send", json!({ "id": "literal", "env": "prod" })),
        ("request.send", json!({ "id": "missing" })),
        (
            "request.send",
            json!({ "request": { "url": "https://api.example.com/x\u{1b}[2J", "method": "PUT" } }),
        ),
        (
            "request.send",
            json!({ "request": { "url": "http://localhost:3000/", "method": "POST" } }),
        ),
        (
            "request.send",
            json!({ "workspace": WS_ID, "env": "dev", "request": { "url": "{{base}}/health" } }),
        ),
        (
            "request.send",
            json!({ "id": "list-users", "env": "dev", "vars": { "base": "https://api.example.com" } }),
        ),
        (
            "request.send",
            json!({ "id": "list-users", "env": "prod", "overrides": { "url": "https://{{nope}}/x", "mode": "in_page" } }),
        ),
        (
            "request.create",
            json!({ "workspace": WS_ID, "id": "new", "url": "https://api.example.com/new", "method": "POST" }),
        ),
        (
            "request.create",
            json!({ "workspace": WS_ID, "id": "new2", "url": "{{base}}/x" }),
        ),
        (
            "request.update",
            json!({ "workspace": WS_ID, "id": "literal", "patch": { "url": "https://h.example/y" } }),
        ),
        (
            "request.update",
            json!({ "workspace": WS_ID, "id": "literal", "patch": { "name": "Renamed" } }),
        ),
        (
            "request.update",
            json!({ "workspace": WS_ID, "id": "literal", "patch": { "method": "PATCH" } }),
        ),
        (
            "request.delete",
            json!({ "workspace": WS_ID, "id": "literal" }),
        ),
        (
            "workspace.create",
            json!({ "path": "/tmp/new-ws", "name": "New", "vars": { "a": "1", "api_token": "t0k" },
                    "environments": { "dev": { "vars": { "base": "https://x.example" }, "secrets": { "k": {} } } } }),
        ),
        ("workspace.open", json!({ "path": "/nonexistent" })),
        (
            "secret.set",
            json!({ "workspace_id": WS_ID, "environment": "dev", "name": "api_token", "value": "x" }),
        ),
        ("secret.list", json!({ "workspace_id": WS_ID })),
        (
            "approval.respond",
            json!({ "approval_id": "a", "decision": "allow_once" }),
        ),
        ("policy.add", json!({ "rule": { "decision": "allow" } })),
        ("policy.rules", json!({})),
        ("response.get", json!({ "workspace": WS_ID, "id": "x" })),
    ];
    for caller in callers() {
        for (action, input) in &decisions {
            section(
                &mut out,
                &format!(
                    "decide {} {action} {}",
                    serde_json::to_string(&caller).unwrap(),
                    j(input)
                ),
            );
            out.push_str(&fx.decide(&caller, action, input));
            out.push('\n');
        }
    }

    // The registry: what an agent is told without a broker, and with one
    // that can't ask anybody.
    let agent_calls: Vec<(&str, Value)> = vec![
        (
            "request.send",
            json!({ "id": "create-user", "env": "prod" }),
        ),
        ("request.send", json!({ "id": "literal", "env": "prod" })),
        (
            "secret.set",
            json!({ "workspace_id": WS_ID, "environment": "dev", "name": "api_token", "value": "x" }),
        ),
        ("policy.remove", json!({ "id": "lan" })),
        (
            "request.delete",
            json!({ "workspace": WS_ID, "id": "literal" }),
        ),
    ];
    for broker in [None, Some(ApprovalBroker::new(BrokerMode::NoResponder))] {
        let label = if broker.is_some() {
            "no responder"
        } else {
            "no broker"
        };
        let fx = fixture(broker);
        for caller in [
            Caller::Mcp {
                client: "claude-code".into(),
            },
            Caller::AgentCli {
                harness: "claude-code".into(),
            },
        ] {
            for (action, input) in &agent_calls {
                section(
                    &mut out,
                    &format!(
                        "invoke ({label}) {} {action} {}",
                        serde_json::to_string(&caller).unwrap(),
                        j(input)
                    ),
                );
                out.push_str(&fx.call(action, input.clone(), caller.clone()));
                out.push('\n');
            }
        }
    }
    out
}

#[test]
fn policy_output_is_unchanged() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/policy.txt");
    let got = render();
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &got).unwrap();
        return;
    }
    let want = fs::read_to_string(&path).expect("run with UPDATE_SNAPSHOTS=1 to create it");
    if got != want {
        let first = got
            .lines()
            .zip(want.lines())
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| got.lines().count().min(want.lines().count()));
        let show = |text: &str| {
            text.lines()
                .skip(first.saturating_sub(5))
                .take(15)
                .collect::<Vec<_>>()
                .join("\n")
        };
        panic!(
            "the policy's output changed at line {}:\n--- want\n{}\n--- got\n{}",
            first + 1,
            show(&want),
            show(&got)
        );
    }
}
