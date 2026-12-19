//! `quarry approvals [list|watch|allow|deny|grants|revoke]`: answer the
//! approvals agents and MCP clients wait for in the daemon.
//!
//! Approvals live in the daemon, so this never runs in-process and never
//! starts a daemon: without one it exits 3. `watch` is a terminal approval
//! console, e.g. next to Claude Code using Quarry. The kernel's
//! (`windlass_cli::approvals`), with Quarry's arguments.

use clap::{Args, Subcommand};
use quarry_core::QuarryEvent;
use windlass_cli::Code;
use windlass_cli::approvals::{ApprovalsCommand as Command, RexEnv};

use crate::backend::app;
use crate::cli::GlobalArgs;

#[derive(Debug, Args)]
pub struct ApprovalsArgs {
    #[command(subcommand)]
    pub command: Option<ApprovalsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ApprovalsCommand {
    /// List pending approvals (the default).
    List,
    /// Prompt for each pending and new approval until Ctrl-C.
    #[command(after_help = "Examples:\n  quarry approvals watch\n  \
        quarry approvals watch --rex   # in a Rex split beside this pane\n  \
        yes y | quarry approvals watch   # allow everything (careful)")]
    Watch {
        /// Open the watcher in a Rex split to the right of this pane
        /// (inside Rex), else watch here.
        #[arg(long)]
        rex: bool,
    },
    /// Allow a pending approval.
    Allow {
        /// The approval id (from `list`).
        id: String,
        /// Also allow what the approval's grant covers (for a write, the
        /// same connection and kind of statement) until the daemon restarts.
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
    Grants,
    /// Remove a session grant, so the caller is asked again.
    Revoke {
        /// The grant id (from `grants`).
        grant_id: String,
    },
}

pub async fn run(global: &GlobalArgs, args: &ApprovalsArgs) -> anyhow::Result<Code> {
    let app = app();
    let socket = global.socket_path()?;
    let json = global.json;
    let command = match &args.command {
        None | Some(ApprovalsCommand::List) => Command::List { json },
        Some(ApprovalsCommand::Watch { rex: true }) => {
            let global_args = vec!["--socket".to_owned(), socket.display().to_string()];
            let exe =
                || -> anyhow::Result<String> { Ok(std::env::current_exe()?.display().to_string()) };
            return windlass_cli::approvals::watch_in_rex::<QuarryEvent>(
                app,
                &socket,
                &RexEnv::from_process(),
                exe,
                &global_args,
            )
            .await;
        }
        Some(ApprovalsCommand::Watch { rex: false }) => Command::Watch,
        Some(ApprovalsCommand::Allow { id, session }) => Command::Allow {
            id: id.clone(),
            session: *session,
        },
        Some(ApprovalsCommand::Deny { id, reason }) => Command::Deny {
            id: id.clone(),
            reason: reason.clone(),
        },
        Some(ApprovalsCommand::Grants) => Command::Grants { json },
        Some(ApprovalsCommand::Revoke { grant_id }) => Command::Revoke {
            grant_id: grant_id.clone(),
        },
    };
    windlass_cli::approvals::run::<QuarryEvent>(app, &socket, &command).await
}
