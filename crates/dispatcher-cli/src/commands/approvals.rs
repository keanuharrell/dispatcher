//! `dispatch approvals [list|watch|allow|deny|grants|revoke|rules]`: answer
//! the approvals agents and MCP clients are waiting for, and manage the rules
//! that decide when they ask (ARCHITECTURE.md §8b).
//!
//! Approvals live in the daemon, so apart from `rules` (files, see
//! [`approval_rules`](super::approval_rules)) this never runs embedded and
//! never starts a daemon: without one it exits 3. `watch` is a terminal approval
//! console, e.g. next to Claude Code using Dispatcher over MCP. Everything
//! but `rules` is the kernel's ([`windlass_cli::approvals`]).

use clap::{Args, Subcommand};
use dispatcher_core::events::Event;
#[cfg(test)]
use std::path::PathBuf;
use windlass_cli::approvals::ApprovalsCommand as Kernel;
pub use windlass_cli::approvals::{RexEnv, rex_split_args};

use crate::cli::GlobalArgs;
use crate::commands::approval_rules::{self, RulesArgs};
use crate::commands::block_on;
use crate::daemon_spawn::app;
use crate::exit::Code;

#[derive(Debug, Args)]
pub struct ApprovalsArgs {
    #[command(subcommand)]
    pub command: Option<ApprovalsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ApprovalsCommand {
    /// List pending approvals (the default).
    List(JsonArg),
    /// Prompt for each pending and new approval until Ctrl-C.
    #[command(after_help = "Examples:\n  \
        dispatch approvals watch\n  \
        dispatch approvals watch --rex   # inside Rex: in a split beside this pane")]
    Watch(WatchArgs),
    /// Allow a pending approval.
    Allow {
        /// The approval id (from `list`).
        id: String,
        /// Also allow this caller to run this action without asking, until
        /// the daemon restarts; for a request, only to the same host and
        /// environment with the same kind of method (read or write).
        #[arg(long)]
        session: bool,
    },
    /// Deny a pending approval.
    Deny {
        /// The approval id (from `list`).
        id: String,
        /// Told to the caller (the agent sees it).
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
    /// List session grants (from `allow --session`).
    Grants(JsonArg),
    /// Remove a session grant, so the caller is asked again.
    Revoke {
        /// The grant id (from `grants`).
        grant_id: String,
    },
    /// The rules that decide when agents and MCP clients are asked
    /// (`list`, `add`, `rm`, `test`).
    Rules(RulesArgs),
}

#[derive(Debug, Args)]
pub struct WatchArgs {
    /// Inside Rex ($REX_SESSION set), open the watcher in a split to the
    /// right of the current pane and return. Outside Rex, or without the
    /// `rex` CLI, it says so and watches here.
    #[arg(long)]
    pub rex: bool,
}

#[derive(Debug, Args)]
pub struct JsonArg {
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn run(global: &GlobalArgs, args: &ApprovalsArgs) -> anyhow::Result<Code> {
    if let Some(ApprovalsCommand::Rules(rules)) = &args.command {
        return block_on(global, approval_rules::run(global, rules));
    }
    let socket = global.socket_path()?;
    if let Some(ApprovalsCommand::Watch(WatchArgs { rex: true })) = &args.command {
        let rex = RexEnv::from_process();
        let mut global_args = Vec::new();
        if let Some(socket) = &global.socket {
            global_args.extend(["--socket".to_owned(), socket.display().to_string()]);
        }
        return block_on(
            global,
            windlass_cli::approvals::watch_in_rex::<Event>(
                app(),
                &socket,
                &rex,
                crate::commands::mcp_config::stdio_command,
                &global_args,
            ),
        );
    }
    let command = match &args.command {
        None => Kernel::List { json: false },
        Some(ApprovalsCommand::List(a)) => Kernel::List { json: a.json },
        Some(ApprovalsCommand::Watch(_)) => Kernel::Watch,
        Some(ApprovalsCommand::Allow { id, session }) => Kernel::Allow {
            id: id.clone(),
            session: *session,
        },
        Some(ApprovalsCommand::Deny { id, reason }) => Kernel::Deny {
            id: id.clone(),
            reason: reason.clone(),
        },
        Some(ApprovalsCommand::Grants(a)) => Kernel::Grants { json: a.json },
        Some(ApprovalsCommand::Revoke { grant_id }) => Kernel::Revoke {
            grant_id: grant_id.clone(),
        },
        // Handled above.
        Some(ApprovalsCommand::Rules(_)) => return Ok(Code::OK),
    };
    block_on(
        global,
        windlass_cli::approvals::run::<Event>(app(), &socket, &command),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rex_split_beside_the_current_block() {
        let rex = RexEnv {
            session: Some("session:1".into()),
            block: Some("block:2".into()),
            program: Some(PathBuf::from("/bin/rex")),
        };
        let (program, args) =
            rex_split_args(&rex, "/x/dispatch", &["--socket".into(), "/s".into()]).unwrap();
        assert_eq!(program, PathBuf::from("/bin/rex"));
        assert_eq!(
            args.join(" "),
            "split -s session:1 -b block:2 --split=right --label approvals --focus=false \
             --shell=none -- /x/dispatch --socket /s approvals watch"
        );
        let outside = RexEnv {
            session: None,
            ..rex.clone()
        };
        assert!(
            rex_split_args(&outside, "d", &[])
                .unwrap_err()
                .contains("REX_SESSION")
        );
        let no_cli = RexEnv {
            program: None,
            ..rex
        };
        assert!(
            rex_split_args(&no_cli, "d", &[])
                .unwrap_err()
                .contains("rex CLI")
        );
    }
}
