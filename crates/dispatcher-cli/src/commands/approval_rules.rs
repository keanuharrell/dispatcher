//! `dispatch approvals rules [list|add|rm|test]`: the approval rules
//! (`policy.rules`, `policy.add`, `policy.remove`, `policy.test`;
//! ARCHITECTURE.md §8b, "Policy file").
//!
//! Rules live in files, so unlike the rest of `dispatch approvals` these
//! work without a daemon (embedded, like `run`).

use std::path::PathBuf;

use anstream::println;
use anstyle::AnsiColor;
use clap::{Args, Subcommand, ValueEnum};
use dispatcher_core::actions::{ListRulesOutput, RuleChangeOutput, TestPolicyOutput};
use dispatcher_core::policy::{RuleDecision, RuleSource};
use dispatcher_protocol::Backend;
use serde_json::{Value, json};

use crate::cli::GlobalArgs;
use crate::commands::console::{dim, style};
use crate::commands::{code_for, invoke, open, open_workspace, stdout_is_tty, to_json};
use crate::exit::Code;

#[derive(Debug, Args)]
pub struct RulesArgs {
    #[command(subcommand)]
    pub command: Option<RulesCommand>,
}

#[derive(Debug, Subcommand)]
pub enum RulesCommand {
    /// List the rules in the order they are checked (the default).
    List(ListArgs),
    /// Add a rule to your policy.toml (after your other rules, before the
    /// built-in defaults; --first to put it before your other rules).
    #[command(after_help = "Examples:\n  \
        dispatch approvals rules add allow --host api.staging.example.com --method read\n  \
        dispatch approvals rules add ask --env 'prod*' --ask-every-time --note 'production'\n  \
        dispatch approvals rules add deny --caller mcp:untrusted --action request.send\n  \
        dispatch approvals rules add allow --host 10.20.0.0/16 --env qa")]
    Add(AddArgs),
    /// Remove a rule from your policy.toml by id.
    #[command(visible_alias = "remove")]
    Rm {
        /// The rule's id (`rules list` shows it).
        id: String,
    },
    /// Explain what the policy decides for an action (and URL), rule by rule.
    #[command(after_help = "Examples:\n  \
        dispatch approvals rules test request.send http://localhost:3000/health\n  \
        dispatch approvals rules test request.send '{{base_url}}/users' --method POST --env prod\n  \
        dispatch approvals rules test request.delete --caller agent:s1")]
    Test(TestArgs),
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Also list this workspace's rules (default: the workspace containing
    /// the current directory, if any).
    #[arg(long, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum DecisionArg {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum EffectArg {
    Read,
    Write,
    External,
}

#[derive(Debug, Args)]
pub struct AddArgs {
    /// What the rule decides.
    pub decision: DecisionArg,
    /// A name for the rule (default: made from its conditions).
    #[arg(long)]
    pub id: Option<String>,
    /// any-agent (the default), agent, agent:<session>, mcp, mcp:<client>,
    /// agent-cli or agent-cli:<harness> (a coding agent running dispatch,
    /// e.g. agent-cli:claude-code). Prefer any-agent: an agent with a shell
    /// can connect as any kind and name (`mcp:<name>` is self-chosen). A label
    /// the client declares, not authentication: don't rely on it to trust
    /// one client over another.
    #[arg(long)]
    pub caller: Option<String>,
    /// An action id or prefix ending in `*` (default: any).
    #[arg(long)]
    pub action: Option<String>,
    /// The action's side effect.
    #[arg(long, value_enum)]
    pub effect: Option<EffectArg>,
    /// A host: api.example.com, *.example.com, 10.0.0.0/8, loopback,
    /// private or *. Repeat for several.
    #[arg(long = "host", value_name = "HOST")]
    pub hosts: Vec<String>,
    /// An environment name, `*` wildcards allowed. Repeat for several.
    #[arg(long = "env", value_name = "ENV")]
    pub envs: Vec<String>,
    /// An HTTP method, or read (GET/HEAD/OPTIONS) or write. Repeat for
    /// several.
    #[arg(long = "method", value_name = "METHOD")]
    pub methods: Vec<String>,
    /// Why the rule exists; shown in approval prompts.
    #[arg(long)]
    pub note: Option<String>,
    /// With `ask`: don't offer "Allow for session"; ask every time.
    #[arg(long)]
    pub ask_every_time: bool,
    /// Check it before your other rules.
    #[arg(long)]
    pub first: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct TestArgs {
    /// The action id, e.g. request.send.
    pub action: String,
    /// The request URL; may use the workspace's {{variables}}.
    pub url: Option<String>,
    /// The HTTP method.
    #[arg(long, short = 'X', default_value = "GET")]
    pub method: String,
    /// The environment (default: the workspace's default).
    #[arg(long)]
    pub env: Option<String>,
    /// Who asks: agent:<session>, mcp:<client> or agent-cli:<harness>.
    #[arg(long, default_value = "mcp:test")]
    pub caller: String,
    /// The workspace whose variables and policy apply (default: the one
    /// containing the current directory, if any).
    #[arg(long, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
    /// Treat the URL as an agent's inline request: environment allow rules then
    /// don't vouch for its host.
    #[arg(long)]
    pub inline: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

pub async fn run(global: &GlobalArgs, args: &RulesArgs) -> anyhow::Result<Code> {
    let opened = open(global).await?;
    let backend = &*opened.backend;
    match &args.command {
        None => {
            list(
                backend,
                &ListArgs {
                    workspace: None,
                    json: false,
                },
            )
            .await
        }
        Some(RulesCommand::List(a)) => list(backend, a).await,
        Some(RulesCommand::Add(a)) => add(backend, a).await,
        Some(RulesCommand::Rm { id }) => rm(backend, id).await,
        Some(RulesCommand::Test(a)) => test(backend, a).await,
    }
}

fn fail(e: &dispatcher_core::action::ActionError) -> Code {
    eprintln!("error: {}", e.message);
    code_for(e.code)
}

/// Opens the workspace at `explicit` or around the current directory, if
/// there is one, and returns its root for the `workspace` input.
async fn workspace(
    backend: &dyn Backend,
    explicit: Option<&PathBuf>,
) -> anyhow::Result<Option<String>> {
    let cwd = std::env::current_dir()?;
    let root = match explicit {
        Some(dir) => Some(crate::commands::workspace_root(Some(dir), &cwd)?),
        None => dispatcher_core::find_root(&cwd),
    };
    let Some(root) = root else {
        return Ok(None);
    };
    open_workspace(backend, &root).await?;
    Ok(Some(root.display().to_string()))
}

fn decision_style(decision: RuleDecision) -> anstyle::Style {
    match decision {
        RuleDecision::Allow => style(AnsiColor::Green),
        RuleDecision::Ask => style(AnsiColor::Yellow),
        RuleDecision::Deny => style(AnsiColor::Red),
    }
}

fn secs(s: u64) -> String {
    if s >= 60 && s.is_multiple_of(60) {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

async fn list(backend: &dyn Backend, args: &ListArgs) -> anyhow::Result<Code> {
    let mut input = json!({});
    if let Some(root) = workspace(backend, args.workspace.as_ref()).await? {
        input["workspace"] = json!(root);
    }
    let out = match invoke(backend, "policy.rules", input).await {
        Ok(out) => out,
        Err(e) => return Ok(fail(&e)),
    };
    if args.json {
        println!("{}", to_json(&out, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    let out: ListRulesOutput = serde_json::from_value(out)?;
    let d = dim();
    println!(
        "{d}your rules: {}{d:#}",
        out.path.as_deref().unwrap_or("(no policy file)")
    );
    if let Some(e) = &out.error {
        let r = style(AnsiColor::Red);
        println!("{r}the policy file is refused (its previous rules apply): {e}{r:#}");
    }
    if let Some(path) = &out.workspace_path {
        println!("{d}workspace rules: {path} (can only make decisions stricter){d:#}");
    }
    if let Some(e) = &out.workspace_error {
        let r = style(AnsiColor::Red);
        println!("{r}the workspace policy file is invalid, so it asks for everything: {e}{r:#}");
    }
    println!(
        "{d}a prompt waits {} for an answer, {} when no app or `dispatch approvals watch` is connected{d:#}",
        secs(out.timeout_secs),
        secs(out.no_responder_timeout_secs)
    );
    println!(
        "{d}the first matching rule decides (agents and MCP clients; you are never asked){d:#}"
    );
    println!();
    let width = out.rules.iter().map(|r| r.rule.len()).max().unwrap_or(4);
    let mut last: Option<RuleSource> = None;
    for r in &out.rules {
        if last != Some(r.source) && r.source == RuleSource::Workspace {
            println!("{d}-- workspace (stricter of this and the above wins){d:#}");
        }
        last = Some(r.source);
        let s = decision_style(r.decision);
        let mut when = r.when.clone();
        if !r.definition.allow_session {
            when.push_str(", ask every time");
        }
        if let Some(note) = &r.definition.note
            && r.source != RuleSource::Fixed
            && r.source != RuleSource::Builtin
        {
            when.push_str(&format!("  # {note}"));
        }
        if !r.effective {
            when.push_str("  (no effect: a workspace can't allow)");
        }
        println!(
            "{:<width$}  {s}{:<5}{s:#}  {when}",
            r.rule,
            r.decision.as_str()
        );
    }
    Ok(Code::OK)
}

async fn add(backend: &dyn Backend, args: &AddArgs) -> anyhow::Result<Code> {
    let list = |v: &[String]| match v {
        [] => Value::Null,
        [one] => json!(one),
        many => json!(many),
    };
    let mut rule = json!({
        "decision": match args.decision {
            DecisionArg::Allow => "allow",
            DecisionArg::Ask => "ask",
            DecisionArg::Deny => "deny",
        },
    });
    let mut set = |key: &str, value: Value| {
        if !value.is_null() {
            rule[key] = value;
        }
    };
    set("id", json!(args.id));
    set("note", json!(args.note));
    set("caller", json!(args.caller));
    set("action", json!(args.action));
    set(
        "effect",
        json!(args.effect.map(|e| match e {
            EffectArg::Read => "read",
            EffectArg::Write => "write",
            EffectArg::External => "external",
        })),
    );
    set("host", list(&args.hosts));
    set("env", list(&args.envs));
    set("method", list(&args.methods));
    if args.ask_every_time {
        rule["allow_session"] = json!(false);
    }
    let out = match invoke(
        backend,
        "policy.add",
        json!({ "rule": rule, "first": args.first }),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Ok(fail(&e)),
    };
    if args.json {
        println!("{}", to_json(&out, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    let out: RuleChangeOutput = serde_json::from_value(out)?;
    println!(
        "added {} ({} {}) to {}",
        out.rule.rule, out.rule.decision, out.rule.when, out.path
    );
    Ok(Code::OK)
}

async fn rm(backend: &dyn Backend, id: &str) -> anyhow::Result<Code> {
    match invoke(backend, "policy.remove", json!({ "id": id })).await {
        Ok(out) => {
            let out: RuleChangeOutput = serde_json::from_value(out)?;
            println!(
                "removed {} ({} {}) from {}",
                out.rule.rule, out.rule.decision, out.rule.when, out.path
            );
            Ok(Code::OK)
        }
        Err(e) => Ok(fail(&e)),
    }
}

async fn test(backend: &dyn Backend, args: &TestArgs) -> anyhow::Result<Code> {
    let mut input = json!({
        "action": args.action,
        "caller": args.caller,
        "method": args.method,
        "inline": args.inline,
    });
    // The action's side effect, if this backend has it.
    if let Ok(specs) = backend.specs().await
        && let Some(spec) = specs.iter().find(|s| s.id.as_str() == args.action)
    {
        input["effect"] = serde_json::to_value(spec.side_effect)?;
    }
    if let Some(url) = &args.url {
        input["url"] = json!(url);
    }
    if let Some(env) = &args.env {
        input["env"] = json!(env);
    }
    if let Some(root) = workspace(backend, args.workspace.as_ref()).await? {
        input["workspace"] = json!(root);
    }
    let out = match invoke(backend, "policy.test", input).await {
        Ok(out) => out,
        Err(e) => return Ok(fail(&e)),
    };
    if args.json {
        println!("{}", to_json(&out, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    let out: TestPolicyOutput = serde_json::from_value(out)?;
    let s = decision_style(out.decision);
    println!("{s}{}{s:#} by {}: {}", out.decision, out.rule, out.reason);
    if let Some(r) = &out.request {
        let mut place = Vec::new();
        if let Some(env) = &r.environment {
            place.push(format!("environment {env}"));
        }
        if let Some(ws) = &r.workspace {
            place.push(format!("workspace {ws:?}"));
        }
        let place = if place.is_empty() {
            String::new()
        } else {
            format!(" ({})", place.join(", "))
        };
        println!("  request: {} {}{place}", r.method, r.url);
        match &r.host {
            Some(host) if r.host_from_caller => {
                println!(
                    "  host: {host} (chosen by the caller: environment allow rules don't apply)"
                );
            }
            Some(host) => println!("  host: {host}"),
            None => println!("  host: unknown before sending (a secret or undefined variable)"),
        }
    }
    if out.decision == RuleDecision::Ask {
        match (&out.grant_scope, out.allow_session) {
            (_, false) => println!("  asks every time (no \"Allow for session\")"),
            (Some(scope), true) => println!("  \"Allow for session\" would cover {scope}"),
            (None, true) => println!(
                "  \"Allow for session\" would cover every {} by this caller",
                args.action
            ),
        }
    }
    if out.decision == RuleDecision::Ask {
        let d = dim();
        let rule = dispatcher_core::policy::suggest_rule(&args.action, out.request.as_ref());
        println!("  {d}to allow it without asking: {rule}{d:#}");
    }
    let d = dim();
    println!("{d}checked:{d:#}");
    let width = out.trace.iter().map(|t| t.rule.len()).max().unwrap_or(4);
    for t in &out.trace {
        if t.matched {
            let g = style(AnsiColor::Green);
            println!("  {g}✓{g:#} {:<width$}  {}", t.rule, t.decision);
        } else {
            println!("  {d}✗ {:<width$}  {}{d:#}", t.rule, t.why_not);
        }
    }
    Ok(Code::OK)
}
