//! `quarry policy rules|test`: the approval rules agents are held to,
//! listed and explained (read-only). Add your own in the policy file
//! (`$QUARRY_POLICY_FILE`, else `<config dir>/quarry/policy.toml`).

use clap::{Args, Subcommand};
use quarry_core::policy::actions::{ListRulesOutput, TestPolicyOutput};
use serde_json::{Value, json};
use windlass_cli::{Code, Exit};

use super::{Ctx, invoke_and_print};

#[derive(Debug, Args)]
pub struct PolicyArgs {
    #[command(subcommand)]
    pub command: PolicyCommand,
}

const TEST_EXAMPLES: &str = "Examples:
  quarry policy test query.run '{\"connection\": \"app\", \"sql\": \"DELETE FROM t\"}'
  quarry policy test --caller mcp:cursor schema.describe '{\"connection\": \"prod\"}'";

#[derive(Debug, Subcommand)]
pub enum PolicyCommand {
    /// List the rules in the order they are checked: fixed, yours, built-in.
    /// The first that matches an agent's call decides.
    #[command(after_help = "Example:\n  quarry policy rules")]
    Rules,
    /// Explain what the rules would decide if an agent made a call: the
    /// decision, the rule, the prompt, and every rule checked. Runs nothing.
    #[command(after_help = TEST_EXAMPLES)]
    Test {
        /// Who calls: agent-cli:<harness>, mcp:<client> or agent:<session>.
        #[arg(long, default_value = "agent-cli:claude-code")]
        caller: String,
        /// The action, e.g. query.run.
        action: String,
        /// Its input as JSON.
        #[arg(value_name = "JSON")]
        input: Option<String>,
    },
}

pub async fn run(ctx: &Ctx, args: &PolicyArgs) -> anyhow::Result<Code> {
    match &args.command {
        PolicyCommand::Rules => {
            invoke_and_print(ctx, "policy.rules", json!({}), |out: &ListRulesOutput| {
                let mut lines = Vec::new();
                match (&out.policy_file, &out.error) {
                    (Some(path), Some(error)) => {
                        lines.push(format!("Your rules: {path} (refused: {error})"));
                    }
                    (Some(path), None) => lines.push(format!("Your rules: {path}")),
                    (None, _) => lines.push("Your rules: none (no policy file)".to_owned()),
                }
                for rule in &out.rules {
                    let session = if rule.allow_session {
                        ""
                    } else {
                        " (every time)"
                    };
                    let note = rule
                        .note
                        .as_deref()
                        .map(|n| format!("  # {n}"))
                        .unwrap_or_default();
                    lines.push(format!(
                        "{:<26} {:<5}{session}  {}{note}",
                        rule.rule, rule.decision, rule.conditions
                    ));
                }
                lines.join("\n")
            })
            .await
        }
        PolicyCommand::Test {
            caller,
            action,
            input,
        } => {
            let input: Value = match input {
                Some(text) => serde_json::from_str(text)
                    .map_err(|e| Exit::usage(format!("the input is not valid JSON: {e}")))?,
                None => json!({}),
            };
            let mut call = json!({ "caller": caller, "action": action, "input": input });
            if let Some(root) = ctx.root() {
                call["workspace"] = json!(root.display().to_string());
            }
            invoke_and_print(ctx, "policy.test", call, |out: &TestPolicyOutput| {
                let mut lines = vec![format!(
                    "{} by {}: {} ({}: {})",
                    out.action, out.caller, out.decision, out.rule, out.reason
                )];
                if let Some(prompt) = &out.prompt {
                    lines.push(format!("prompt: {prompt}"));
                }
                if let Some(grant) = &out.grant {
                    lines.push(format!("allow for session covers: {grant}"));
                }
                for step in &out.trace {
                    let mark = if step.matched { "match" } else { "     " };
                    let why = if step.why_not.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", step.why_not)
                    };
                    lines.push(format!("  {mark} {} ({}){why}", step.rule, step.decision));
                }
                lines.join("\n")
            })
            .await
        }
    }
}
