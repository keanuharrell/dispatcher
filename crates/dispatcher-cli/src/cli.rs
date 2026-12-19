//! Command-line definitions (clap derive). Add a subcommand by adding a
//! variant to [`Command`], a module under `commands/`, and its name to a
//! group in [`GROUPS`] (a test checks every visible command is listed).
//!
//! Parse with [`parse`] / [`command`], not `Cli::parse()`: they add the
//! grouped top-level help.

use std::path::PathBuf;

use clap::{Args, CommandFactory, Parser, Subcommand};
use dispatcher_protocol::{DISPATCHER, SOCKET_PATH_ENV};
use tracing::level_filters::LevelFilter;

use crate::backend::BackendMode;
use crate::commands::actions::ActionsArgs;
use crate::commands::agent::AgentArgs;
use crate::commands::approvals::ApprovalsArgs;
use crate::commands::browser::BrowserArgs;
use crate::commands::call::CallArgs;
use crate::commands::completions::CompletionsArgs;
use crate::commands::daemon::DaemonArgs;
use crate::commands::docs::DocsArgs;
use crate::commands::doctor::{DOCTOR_ABOUT, DoctorArgs};
use crate::commands::export::ExportArgs;
use crate::commands::help::HelpArgs;
use crate::commands::import::ImportArgs;
use crate::commands::init::InitArgs;
use crate::commands::jobs::JobsArgs;
use crate::commands::ls::LsArgs;
use crate::commands::mcp::McpArgs;
use crate::commands::oneoff::{RequestArgs, SendArgs, after_help};
use crate::commands::open::OpenArgs;
use crate::commands::run::RunArgs;
use crate::commands::secret::{SECRET_ABOUT, SecretArgs};
use crate::commands::setup::SetupArgs;
use crate::commands::skill::SkillArgs;
use crate::commands::status::StatusArgs;

/// Send HTTP requests from the terminal, CI or a coding agent: one-off like
/// curl, or saved in a workspace of plain TOML files.
#[derive(Debug, Parser)]
#[command(
    name = "dispatch",
    version,
    propagate_version = true,
    disable_help_subcommand = true,
    after_help = TOP_EXAMPLES
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// With no command: print the status as JSON.
    #[arg(long)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Flags every subcommand accepts. They are hidden from each subcommand's
/// help and listed once, under "Global options", in `dispatch --help`.
#[derive(Debug, Clone, Args)]
pub struct GlobalArgs {
    /// The daemon socket. Defaults to the per-user socket.
    #[arg(long, global = true, hide = true, env = SOCKET_PATH_ENV, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// More logging on stderr (-v debug, -vv trace). RUST_LOG overrides it.
    #[arg(short, long, global = true, hide = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
    /// Run actions in the daemon, starting it if needed (see `dispatch
    /// daemon --help`).
    #[arg(long, global = true, hide = true, conflicts_with = "no_daemon")]
    pub daemon: bool,
    /// Run actions in this process, even if a daemon is running.
    #[arg(long, global = true, hide = true)]
    pub no_daemon: bool,
}

impl GlobalArgs {
    /// `--daemon`, `--no-daemon`, or auto.
    pub fn backend_mode(&self) -> BackendMode {
        BackendMode::from_flags(self.daemon, self.no_daemon)
    }

    /// `--socket`, `$DISPATCHER_SOCKET`, or the per-user default.
    pub fn socket_path(&self) -> anyhow::Result<PathBuf> {
        match &self.socket {
            Some(path) => Ok(path.clone()),
            None => Ok(DISPATCHER.default_socket_path()?),
        }
    }

    /// The log level: `base` raised one step per `-v`.
    pub fn log_level(&self, base: LevelFilter) -> LevelFilter {
        let levels = [
            LevelFilter::ERROR,
            LevelFilter::WARN,
            LevelFilter::INFO,
            LevelFilter::DEBUG,
            LevelFilter::TRACE,
        ];
        let start = levels.iter().position(|l| *l == base).unwrap_or(1);
        levels[(start + usize::from(self.verbose)).min(levels.len() - 1)]
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// One-off GET request (no workspace needed).
    #[command(aliases = ["GET", "fetch"], after_help = after_help("GET"))]
    Get(RequestArgs),
    /// One-off POST request.
    #[command(alias = "POST", after_help = after_help("POST"))]
    Post(RequestArgs),
    /// One-off PUT request.
    #[command(alias = "PUT", after_help = after_help("PUT"))]
    Put(RequestArgs),
    /// One-off PATCH request.
    #[command(alias = "PATCH", after_help = after_help("PATCH"))]
    Patch(RequestArgs),
    /// One-off DELETE request.
    #[command(alias = "DELETE", after_help = after_help("DELETE"))]
    Delete(RequestArgs),
    /// One-off HEAD request.
    #[command(alias = "HEAD", after_help = after_help("HEAD"))]
    Head(RequestArgs),
    /// One-off request with any method: `send METHOD URL`.
    Send(SendArgs),
    /// Send saved requests: by id, file or folder.
    Run(RunArgs),
    /// List the saved requests in the workspace.
    #[command(visible_alias = "list")]
    Ls(LsArgs),
    /// Create a workspace (a folder of TOML request files).
    #[command(after_help = "Examples:\n  \
        dispatch init\n  \
        dispatch init my-api --name \"My API\"\n  \
        dispatch init --example            # a workspace for the public demo API, in ./dispatcher-demo")]
    Init(InitArgs),
    /// Import requests from a cURL command, a HAR file or an .http file.
    #[command(after_help = "Examples:\n  \
        dispatch import curl 'curl https://api.example.com/users -H \"Accept: application/json\"'\n  \
        pbpaste | dispatch import curl --folder users\n  \
        dispatch import har session.har --host api.example.com --dry-run\n  \
        dispatch import http api.http --folder api")]
    Import(ImportArgs),
    /// Export saved requests as a cURL command or an .http file.
    #[command(after_help = "Examples:\n  \
        dispatch export curl users/create-user\n  \
        dispatch export curl users/create-user --resolve --env dev\n  \
        dispatch export http --folder users -o users.http")]
    Export(ExportArgs),
    /// Store API tokens in the keychain once, use them in requests by name.
    #[command(
        long_about = SECRET_ABOUT,
        after_help = "Examples:\n  \
        dispatch secret set token\n  \
        dispatch secret list\n  \
        dispatch secret rm token --env prod"
    )]
    Secret(SecretArgs),
    /// The Chrome extension bridge: cookies, capture, in-page sends.
    #[command(after_help = "Examples:\n  \
        dispatch browser install\n  \
        dispatch browser status\n  \
        dispatch browser cookies allow app.example.com")]
    Browser(BrowserArgs),
    /// Serve Dispatcher's actions to MCP clients, or print client config.
    #[command(after_help = "Examples:\n  \
        dispatch mcp config --client claude-code\n  \
        dispatch mcp config --client codex --apply\n  \
        dispatch mcp add github -- npx -y @modelcontextprotocol/server-github")]
    Mcp(McpArgs),
    /// Teach your coding agent about dispatch: install a skill or AGENTS.md section.
    #[command(after_help = "Examples:\n  \
        dispatch skill install\n  \
        dispatch skill install --harness codex --project\n  \
        dispatch skill show")]
    Skill(SkillArgs),
    /// Ask the built-in agent; manage its credentials and sessions.
    /// Parked (ARCHITECTURE.md §14): it works, but is hidden from the
    /// top-level help.
    #[command(hide = true)]
    Agent(AgentArgs),
    /// Answer approvals agents and MCP clients are waiting for.
    #[command(after_help = "Examples:\n  \
        dispatch approvals\n  \
        dispatch approvals watch\n  \
        dispatch approvals allow 3f2a --session")]
    Approvals(ApprovalsArgs),
    /// Workspace, daemon and browser status (same as bare `dispatch`).
    Status(StatusArgs),
    /// Check why a URL can't be reached: proxy, DNS, TLS, certificates.
    #[command(
        long_about = DOCTOR_ABOUT,
        after_help = "Examples:\n  \
        dispatch doctor https://api.internal.example.com/health\n  \
        dispatch doctor '{{base_url}}/health' --env staging\n  \
        dispatch doctor --env work\n  \
        dispatch doctor https://api.example.com --json"
    )]
    Doctor(DoctorArgs),
    /// Guided first-run setup: workspace, browser host, MCP config and skill.
    Setup(SetupArgs),
    /// Open the desktop app.
    Open(OpenArgs),
    /// Help for a command, or a topic: `dispatch help agents`.
    Help(HelpArgs),
    /// Invoke any action with JSON input.
    Call(CallArgs),
    /// List the actions the registry offers.
    #[command(after_help = "Examples:\n  dispatch actions list\n  dispatch actions list --json")]
    Actions(ActionsArgs),
    /// List, inspect or cancel background jobs (daemon).
    #[command(after_help = "Examples:\n  dispatch jobs list\n  dispatch jobs cancel <ID>")]
    Jobs(JobsArgs),
    /// Manage the background daemon.
    #[command(
        long_about = DAEMON_ABOUT,
        after_help = "Examples:\n  dispatch daemon start\n  dispatch daemon status\n  dispatch daemon run -v"
    )]
    Daemon(DaemonArgs),
    /// Print shell completions: `completions zsh > ~/.zfunc/_dispatch`.
    Completions(CompletionsArgs),
    /// Export reference data for the website (hidden).
    #[command(hide = true)]
    Docs(DocsArgs),
    /// Print this build's identity as JSON: `version`, `build_id`, `exe`
    /// (hidden; the app asks its bundled `dispatch` before replacing a
    /// daemon).
    #[command(hide = true)]
    BuildId,
}

const DAEMON_ABOUT: &str = "Manage the background daemon.

The daemon keeps workspaces, responses and jobs in one place, so the
desktop app sees CLI and agent sends live, approvals have someone to ask,
and the browser extension has something to talk to. Nothing else needs it:

  (default)    a running daemon is used if one answers on the socket;
               otherwise actions run in this process. With $CI set they
               always run in this process. Never starts one.
  --daemon     use the daemon, starting it if needed.
  --no-daemon  always run in this process.
  --socket P   the socket (default: per user; env DISPATCHER_SOCKET).

`dispatch approvals` is the exception: it only connects. (So is the
parked `dispatch agent`, which starts the daemon: approvals need a
responder.)";

/// A row of [`GROUPS`]: command names and an optional description.
pub type GroupEntry = (&'static str, Option<&'static str>);

/// The top-level help's command groups, in order: heading, then commands
/// (`a|b|c` lists several on one line, with the first one's description
/// unless one is given).
pub const GROUPS: &[(&str, &[GroupEntry])] = &[
    (
        "Requests",
        &[
            (
                "get|post|put|patch|delete|head",
                Some("One-off request, no workspace needed: dispatch get localhost:3000/users"),
            ),
            ("send", None),
            ("run", None),
            ("ls", None),
            ("init", None),
            ("secret", None),
            ("import", None),
            ("export", None),
        ],
    ),
    ("Browser", &[("browser", None)]),
    (
        "Agents & MCP",
        &[("mcp", None), ("skill", None), ("approvals", None)],
    ),
    (
        "Start here",
        &[
            ("status", None),
            ("setup", None),
            ("doctor", None),
            ("open", None),
            ("help", None),
        ],
    ),
    (
        "Advanced",
        &[
            ("call", None),
            ("actions", None),
            ("jobs", None),
            ("daemon", None),
            ("completions", None),
        ],
    ),
];

const GLOBAL_OPTIONS: &str = "\
Global options (any command):
  -v, --verbose      More logging on stderr (-vv: trace)
      --no-daemon    Run in this process, even if a daemon is running
      --daemon       Run in the daemon, starting it if needed
      --socket PATH  The daemon socket [env: DISPATCHER_SOCKET]";

pub const TOP_EXAMPLES: &str = "\
Examples:
  dispatch get localhost:3000/health                # body on stdout, `200 OK · 3 ms` on stderr
  dispatch post :3000/users name=ada age:=36        # JSON body from fields (or -d '{...}')
  dispatch get :3000/users -H 'Authorization: Bearer x' --json   # one JSON object
  dispatch get :3000/users --save users/list        # save it in the workspace
  dispatch ls && dispatch run users/list --env dev  # re-send saved requests
  dispatch run . --output json                      # every request, CI-style report

Exit codes: 0 ok · 1 status >= 400 or connection error · 2 usage error · 3 daemon not running
Coding agents: `dispatch help agents` prints a compact usage guide.";

/// The `dispatch` command with the grouped top-level help. Use this
/// instead of `Cli::command()` to parse and to render help.
pub fn command() -> clap::Command {
    let cmd = Cli::command();
    let template = help_template(&cmd);
    let mut cmd = cmd.help_template(template);
    // `-V` works everywhere (`propagate_version`) but is only listed at the
    // top, like the global options.
    cmd.build();
    for sub in cmd.get_subcommands_mut() {
        hide_version(sub);
    }
    cmd
}

fn hide_version(cmd: &mut clap::Command) {
    if cmd.get_arguments().any(|a| a.get_id() == "version") {
        *cmd = std::mem::take(cmd).mut_arg("version", |a| a.hide(true));
    }
    for sub in cmd.get_subcommands_mut() {
        hide_version(sub);
    }
}

/// Parses `std::env::args`, exiting on errors and `--help` like
/// `Cli::parse()`.
pub fn parse() -> Cli {
    parse_from(std::env::args_os())
}

/// [`parse`] for given arguments.
pub fn parse_from<I, T>(args: I) -> Cli
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    try_parse_from(args).unwrap_or_else(|e| e.exit())
}

/// [`parse_from`] that returns clap's error (help and version included).
pub fn try_parse_from<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    use clap::FromArgMatches;
    let mut cmd = command();
    let matches = cmd.try_get_matches_from_mut(args)?;
    Cli::from_arg_matches(&matches).map_err(|e| e.format(&mut cmd))
}

fn help_template(cmd: &clap::Command) -> String {
    let about = |name: &str| {
        cmd.find_subcommand(name)
            .and_then(|c| c.get_about())
            .map(|a| a.to_string())
            .unwrap_or_default()
    };
    let groups: Vec<(&str, Vec<(String, String)>)> = GROUPS
        .iter()
        .map(|(heading, entries)| {
            let rows = entries
                .iter()
                .map(|(names, desc)| {
                    let first = names.split('|').next().unwrap_or(names);
                    let label = names.replace('|', ", ");
                    let desc = desc.map_or_else(|| about(first), str::to_owned);
                    (label, desc)
                })
                .collect();
            (*heading, rows)
        })
        .collect();
    // Long labels (the verbs line) go on a line of their own.
    let width = groups
        .iter()
        .flat_map(|(_, rows)| rows.iter())
        .map(|(label, _)| label.len())
        .filter(|w| *w <= 12)
        .max()
        .unwrap_or(10);
    let mut out = String::from("{about-with-newline}\n{usage-heading} {usage}\n");
    for (heading, rows) in groups {
        out.push_str(&format!("\n{heading}:\n"));
        for (label, desc) in rows {
            if label.len() > width {
                out.push_str(&format!("  {label}\n  {:width$}  {desc}\n", ""));
            } else {
                out.push_str(&format!("  {label:<width$}  {desc}\n"));
            }
        }
    }
    out.push_str("\nOptions:\n{options}\n\n");
    out.push_str(GLOBAL_OPTIONS);
    out.push_str("{after-help}");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_visible_command_is_in_a_group() {
        let cmd = Cli::command();
        let grouped: Vec<&str> = GROUPS
            .iter()
            .flat_map(|(_, entries)| entries.iter())
            .flat_map(|(names, _)| names.split('|'))
            .collect();
        for sub in cmd.get_subcommands().filter(|c| !c.is_hide_set()) {
            assert!(
                grouped.contains(&sub.get_name()),
                "{} is not in cli::GROUPS",
                sub.get_name()
            );
        }
        for name in grouped {
            assert!(
                cmd.find_subcommand(name).is_some(),
                "{name} is not a command"
            );
        }
    }

    /// The built-in agent is parked (ARCHITECTURE.md §14): it parses, but
    /// the top-level help doesn't list it.
    #[test]
    fn the_built_in_agent_is_hidden_but_works() {
        let help = command().render_help().to_string();
        assert!(!help.contains("built-in agent"), "{help}");
        assert!(
            !help.lines().any(|l| l.trim_start().starts_with("agent ")),
            "{help}"
        );
        assert!(try_parse_from(["dispatch", "agent", "status"]).is_ok());
    }

    #[test]
    fn the_command_is_valid() {
        command().debug_assert();
    }
}
