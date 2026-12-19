//! CLI conventions every Windlass app shares, as plain functions and types
//! (no argument parser): the product parses its own arguments and calls
//! these with the result.
//!
//! - [`CliApp`]: the product's CLI (identity, binary name, message texts);
//! - [`agent`]: is a coding agent running this CLI through its shell tool?
//!   Then the CLI runs as [`Caller::AgentCli`](windlass_core::action::Caller::AgentCli),
//!   so the same approval rules apply as over MCP;
//!   [`agent_backend::AgentCliBackend`] prints the "waiting for approval"
//!   notice and turns unanswerable approvals into exit 3;
//! - [`exit`]: the exit codes (0 ok, 1 failed, 2 usage, 3 nobody to ask,
//!   130 Ctrl-C) and the mapping from action errors;
//! - [`spawn`] and [`backend`]: starting and connecting to the daemon,
//!   build checks, and choosing between the daemon and an in-process host
//!   (`--daemon`, `--no-daemon`, `$CI`);
//! - [`daemon`]: `daemon start|stop|restart|status`;
//! - [`approvals`] and [`console`]: `approvals list|watch|allow|deny|grants|revoke`
//!   and the terminal approval prompt;
//! - [`harness`] and [`mcp_config`]: the coding harnesses on this machine
//!   and their MCP client configs (print a snippet, or merge it with a diff);
//! - [`refuse_for_agent`] and [`user_only`]: commands only the user may run
//!   (storing secrets, answering approvals) are refused for agents.

pub mod agent;
pub mod agent_backend;
mod app;
pub mod approvals;
pub mod backend;
#[cfg(feature = "clap")]
pub mod commands;
pub mod console;
pub mod daemon;
pub mod edit;
pub mod exit;
pub mod harness;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod mcp_config;
pub mod output;
mod run;
pub mod spawn;

pub use agent::{AgentDetector, Detection};
pub use app::CliApp;
pub use exit::{Code, Exit, code_for, code_for_error, code_of};
pub use run::{audit, exit_code, run_main};

/// The refusal of a command only the user may run (`notes secret set`,
/// `notes approvals allow`, ...) when an agent runs it, telling the agent
/// to ask the user. `program` is the CLI's name, `command` what the user
/// should run.
pub fn refuse_for_agent(detection: &Detection, program: &str, command: &str) -> Exit {
    Exit::new(
        Code::FAILED,
        format!(
            "`{command}` is for the user only, and this looks like {} running {program} (${} is \
             set). Ask the user to run `{command}` in their own terminal; never ask them to \
             paste a secret value into this conversation.",
            detection.name(),
            detection.variable
        ),
    )
}

/// `Err` with [`refuse_for_agent`] when an agent runs `command`, which only
/// the user may run; `Ok` when the user runs it (`detection` is `None`).
pub fn user_only(detection: Option<&Detection>, program: &str, command: &str) -> Result<(), Exit> {
    match detection {
        Some(detection) => Err(refuse_for_agent(detection, program, command)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_only_commands_are_refused_for_agents() {
        let detection = AgentDetector::new("NOTES_CALLER")
            .detect(|name| (name == "CLAUDECODE").then(|| "1".to_owned()))
            .unwrap();
        assert!(user_only(None, "notes", "notes secret set NAME").is_ok());
        let refusal = user_only(Some(&detection), "notes", "notes secret set NAME").unwrap_err();
        assert_eq!(refusal.code, Code::FAILED);
        assert_eq!(
            refusal.message,
            "`notes secret set NAME` is for the user only, and this looks like Claude Code \
             running notes ($CLAUDECODE is set). Ask the user to run `notes secret set NAME` in \
             their own terminal; never ask them to paste a secret value into this conversation."
        );
    }
}
