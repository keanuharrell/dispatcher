//! The `dispatch` CLI (ARCHITECTURE.md §8), as a library so the binary stays
//! a one-liner and integration tests and other front ends can reuse the
//! helpers.
//!
//! - [`cli`]: the clap definitions (global flags, the command enum).
//! - [`commands`]: one module per subcommand.
//! - [`daemon_spawn`]: finding, starting and connecting to the daemon.
//! - [`backend`]: an `Arc<dyn Backend>` for commands, embedded or remote.
//! - [`agent_caller`]: telling a coding agent's calls from the user's.
//! - [`exit`]: exit codes.
//! - [`stable_exe`]: an upgrade-proof path to `dispatch` for config files.

pub mod agent_caller;
pub mod backend;
pub mod cli;
pub mod commands;
pub mod daemon_spawn;
pub mod exit;
pub mod stable_exe;

use std::process::ExitCode;

use crate::cli::{Cli, Command};

/// Runs a parsed command line and returns the process exit code. Errors are
/// printed to stderr.
pub fn run(cli: Cli) -> ExitCode {
    dispatch(cli).into()
}

/// [`run`], returning our [`exit::Code`] (`dispatch setup` runs steps
/// through it).
pub fn dispatch(cli: Cli) -> exit::Code {
    let global = &cli.global;
    if let (Some(agent), Some(command)) = (agent_caller::detected(), &cli.command)
        && let Some(user_command) = user_only(command)
    {
        let refusal = agent_caller::refuse_for_agent(agent, &user_command);
        eprintln!("error: {refusal}");
        return refusal.code;
    }
    let result = match &cli.command {
        None => commands::status::run(global, &commands::status::StatusArgs { json: cli.json }),
        Some(command) => match command {
            Command::Get(args) => commands::oneoff::run(global, "GET", args),
            Command::Post(args) => commands::oneoff::run(global, "POST", args),
            Command::Put(args) => commands::oneoff::run(global, "PUT", args),
            Command::Patch(args) => commands::oneoff::run(global, "PATCH", args),
            Command::Delete(args) => commands::oneoff::run(global, "DELETE", args),
            Command::Head(args) => commands::oneoff::run(global, "HEAD", args),
            Command::Send(args) => commands::oneoff::run_send(global, args),
            Command::Run(args) => commands::run::run(global, args),
            Command::Ls(args) => commands::ls::run(global, args),
            Command::Init(args) => commands::init::run(global, args),
            Command::Actions(args) => commands::actions::run(global, args),
            Command::Call(args) => commands::call::run(global, args),
            Command::Import(args) => commands::import::run(global, args),
            Command::Export(args) => commands::export::run(global, args),
            Command::Secret(args) => commands::secret::run(global, args),
            Command::Jobs(args) => commands::jobs::run(global, args),
            Command::Daemon(args) => commands::daemon::run(global, args),
            Command::Mcp(args) => commands::mcp::run(global, args),
            Command::Skill(args) => commands::skill::run(args),
            Command::Agent(args) => commands::agent::run(global, args),
            Command::Approvals(args) => commands::approvals::run(global, args),
            Command::Browser(args) => commands::browser::run(global, args),
            Command::Status(args) => commands::status::run(global, args),
            Command::Doctor(args) => commands::doctor::run(global, args),
            Command::Setup(args) => commands::setup::run(global, args),
            Command::Open(args) => commands::open::run(args),
            Command::Help(args) => commands::help::run(args),
            Command::Completions(args) => commands::completions::run(args),
            Command::Docs(args) => commands::docs::run(args),
            Command::BuildId => commands::daemon::print_build_id(),
        },
    };
    let code = match result {
        Ok(code) => code,
        Err(error) => {
            let code = exit::code_of(&error);
            eprintln!("error: {error:#}");
            code
        }
    };
    // An agent's call that needed an approval nobody could give: exit 3,
    // like other "the daemon isn't there" failures, so the agent asks the
    // user instead of retrying.
    if code != exit::Code::OK && agent_caller::approval_was_unanswerable() {
        return exit::Code::NOT_RUNNING;
    }
    code
}

/// What the user should run instead, for commands only the user may run:
/// they store secrets, answer approvals, change approval rules, or let
/// more code or more of the browser in. Refused for agent callers.
fn user_only(command: &Command) -> Option<String> {
    use commands::approval_rules::RulesCommand;
    use commands::approvals::ApprovalsCommand;
    use commands::browser::{BrowserCommand, ConsentCommand, CookiesCommand};
    use commands::mcp::McpCommand;
    use commands::secret::SecretCommand;
    use commands::skill::SkillCommand;
    Some(match command {
        Command::Secret(args) => match &args.command {
            SecretCommand::Set(_) => "dispatch secret set NAME".to_owned(),
            SecretCommand::Rm(_) => "dispatch secret rm NAME".to_owned(),
            SecretCommand::List(_) => return None,
        },
        Command::Approvals(args) => match &args.command {
            Some(ApprovalsCommand::Allow { .. }) => "dispatch approvals allow ID".to_owned(),
            Some(ApprovalsCommand::Deny { .. }) => "dispatch approvals deny ID".to_owned(),
            Some(ApprovalsCommand::Watch(_)) => "dispatch approvals watch".to_owned(),
            Some(ApprovalsCommand::Revoke { .. }) => "dispatch approvals revoke ID".to_owned(),
            Some(ApprovalsCommand::Rules(rules)) => match &rules.command {
                Some(RulesCommand::Add(_)) => "dispatch approvals rules add ...".to_owned(),
                Some(RulesCommand::Rm { .. }) => "dispatch approvals rules rm ID".to_owned(),
                _ => return None,
            },
            _ => return None,
        },
        Command::Skill(args) => match &args.command {
            SkillCommand::Install(_) => "dispatch skill install".to_owned(),
            SkillCommand::Uninstall(_) => "dispatch skill uninstall".to_owned(),
            SkillCommand::Show => return None,
        },
        Command::Mcp(args) => match &args.command {
            Some(McpCommand::Config(config)) if config.apply => {
                "dispatch mcp config --apply".to_owned()
            }
            Some(McpCommand::Add(_)) => "dispatch mcp add ...".to_owned(),
            _ => return None,
        },
        Command::Browser(args) => match &args.command {
            BrowserCommand::Cookies(CookiesCommand::Allow(_)) => {
                "dispatch browser cookies allow DOMAIN".to_owned()
            }
            BrowserCommand::InPage(ConsentCommand::Allow(_)) => {
                "dispatch browser in-page allow DOMAIN".to_owned()
            }
            BrowserCommand::Impersonate(ConsentCommand::Allow(_)) => {
                "dispatch browser impersonate allow DOMAIN".to_owned()
            }
            BrowserCommand::Agents(ConsentCommand::Allow(_)) => {
                "dispatch browser agents allow DOMAIN".to_owned()
            }
            BrowserCommand::PageAuth(ConsentCommand::Allow(_)) => {
                "dispatch browser page-auth allow DOMAIN".to_owned()
            }
            BrowserCommand::Install(_) => "dispatch browser install".to_owned(),
            BrowserCommand::Uninstall(_) => "dispatch browser uninstall".to_owned(),
            _ => return None,
        },
        Command::Agent(args) => match &args.command {
            Some(commands::agent::AgentCommand::Login(_)) => "dispatch agent login".to_owned(),
            Some(commands::agent::AgentCommand::Logout(_)) => "dispatch agent logout".to_owned(),
            _ => return None,
        },
        Command::Setup(args) if !args.print => "dispatch setup".to_owned(),
        // The app would open (and remember as known) a workspace the agent
        // picked; without a path it opens the app's last one.
        Command::Open(args) if args.workspace.is_some() => "dispatch open DIR".to_owned(),
        Command::Daemon(args) => match &args.command {
            commands::daemon::DaemonCommand::Stop => "dispatch daemon stop".to_owned(),
            commands::daemon::DaemonCommand::Restart(_) => "dispatch daemon restart".to_owned(),
            _ => return None,
        },
        _ => return None,
    })
}
