//! The standard subcommands as clap types and handlers (feature `clap`):
//! `daemon`, `approvals`, `mcp` (and `mcp config`), `actions list`, `call`,
//! `completions` and `setup`. An app flattens [`GlobalArgs`] and
//! [`StandardCommand`] into its own parser, adds its domain subcommands,
//! and implements [`AppRuntime`]:
//!
//! ```ignore
//! #[derive(Parser)]
//! struct Cli {
//!     #[command(flatten)]
//!     global: GlobalArgs,
//!     #[command(subcommand)]
//!     command: Command,
//! }
//!
//! #[derive(Subcommand)]
//! enum Command {
//!     /// A domain command.
//!     List,
//!     #[command(flatten)]
//!     Standard(StandardCommand),
//! }
//!
//! fn main() -> ExitCode {
//!     let cli: Cli = commands::parse(&NOTES_APP);
//!     windlass_cli::run_main(NOTES_APP.cli(), || match &cli.command {
//!         Command::Standard(command) => {
//!             commands::run::<_, Cli>(&NOTES_APP, &cli.global, root(), command)
//!         }
//!         Command::List => { /* commands::open(...), then invoke */ }
//!     })
//! }
//! ```
//!
//! [`parse`] (or [`command`]) fills in what derive attributes can't know:
//! the program name in help texts, the product's tool groups (`--tools` is
//! checked against them) and the MCP HTTP address.
//!
//! `policy rules|test` call the kernel's `policy.*` actions
//! (`windlass_core::policy::register_policy_actions`); an app that doesn't
//! register them gets `not_found` from them.

use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use clap::{Args, CommandFactory, FromArgMatches, Subcommand, ValueEnum};
use serde_json::{Value, json};
use tracing::level_filters::LevelFilter;
use windlass_core::Product;
use windlass_core::action::{ActionError, Invocation, Registry};
use windlass_core::policy::actions::{ListRulesOutput, TestPolicyOutput};
use windlass_daemon::{LogTarget, init_logging};
use windlass_mcp::{GroupSet, McpProduct};
use windlass_protocol::{RegistryBackend, WireEvent};

use crate::approvals::{ApprovalsCommand as Approvals, RexEnv};
use crate::backend::{BackendMode, BusyDaemon, DynBackend, OpenedBackend, open_backend_at};
use crate::daemon::{IdleTimeout, RunOptions, log_level};
use crate::edit::{Confirm, execute};
use crate::harness::{Harness, HarnessEnv, detect, found_line};
use crate::mcp::StdioBackend;
use crate::mcp_config::{self, McpClient, Transport};
use crate::output;
use crate::spawn::SpawnOptions;
use crate::{CliApp, Code, Exit, code_for_error};

/// What the standard commands need from the app.
pub trait AppRuntime: Send + Sync + 'static {
    /// The product the registry serves.
    type Product: Product<Event: WireEvent>;

    /// The CLI's identity, name and texts.
    fn cli(&self) -> &CliApp;

    /// The registry in this process (`--no-daemon`, or when no daemon
    /// runs), for a command run in the workspace `root` (if any). Nobody
    /// can answer an approval here: give it a `no_responder` broker (or
    /// none, and `ask` fails with `approval_required`).
    fn embedded_registry(
        &self,
        root: Option<&Path>,
    ) -> anyhow::Result<Arc<Registry<Self::Product>>>;

    /// The daemon's registry: every workspace (each call's client root
    /// names one), an interactive approval broker.
    fn daemon_registry(&self) -> anyhow::Result<Arc<Registry<Self::Product>>>;

    /// What `<program> mcp` serves.
    fn mcp_product(&self) -> Arc<McpProduct>;

    /// What the daemon serves over MCP HTTP (`daemon run --mcp-http`).
    /// Default: [`mcp_product`](Self::mcp_product).
    fn mcp_http_product(&self) -> Arc<McpProduct> {
        self.mcp_product()
    }

    /// Where `daemon run --mcp-http` listens without an address (a loopback
    /// port of the app's own).
    fn mcp_http_addr(&self) -> SocketAddr;

    /// What `setup` prints last: the commands to run next.
    fn setup_next_steps(&self) -> Option<String> {
        None
    }
}

/// The options every command takes. Flatten it into the app's parser
/// (it adds no argument group, so the app's own `GlobalArgs` can sit next
/// to it).
#[derive(Debug, Clone, Args)]
#[group(skip)]
pub struct GlobalArgs {
    /// Print the action's JSON output instead of text.
    #[arg(long, global = true)]
    pub json: bool,
    /// Run actions in the daemon, starting it if needed. Default: the
    /// daemon if one is running, else in this process.
    #[arg(long, global = true, conflicts_with = "no_daemon")]
    pub daemon: bool,
    /// Run actions in this process, even if a daemon is running.
    #[arg(long, global = true)]
    pub no_daemon: bool,
    /// The daemon's socket. Default: ${prefix}_SOCKET, else the per-user
    /// socket.
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// More logging on stderr (repeat for more).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
}

impl GlobalArgs {
    /// `--socket`, else the app's per-user socket.
    pub fn socket_path(&self, app: &CliApp) -> anyhow::Result<PathBuf> {
        match &self.socket {
            Some(path) => Ok(path.clone()),
            None => Ok(app.identity.default_socket_path()?),
        }
    }

    /// `--daemon`, `--no-daemon` or neither.
    pub fn mode(&self) -> BackendMode {
        BackendMode::from_flags(self.daemon, self.no_daemon)
    }

    fn spawn(&self, idle_timeout: Option<IdleTimeout>) -> SpawnOptions {
        SpawnOptions {
            idle_timeout: idle_timeout.map(|t| t.to_string()),
            verbose: self.verbose,
            ..SpawnOptions::default()
        }
    }
}

/// The standard subcommands. Flatten it into the app's subcommand enum.
#[derive(Debug, Clone, Subcommand)]
pub enum StandardCommand {
    /// List every action (`{program} call` invokes one).
    Actions(ActionsArgs),
    /// Invoke any action with JSON input and print its JSON output.
    Call(CallArgs),
    /// Start, stop and inspect the background daemon, where agents' calls
    /// wait for your approval.
    Daemon(DaemonArgs),
    /// Answer the approvals agents and MCP clients wait for (needs the
    /// daemon).
    Approvals(ApprovalsArgs),
    /// Serve {display} to an MCP client over stdio; `mcp config` prints or
    /// writes a client's config.
    Mcp(McpArgs),
    /// List and explain the approval rules agents are held to; add your own
    /// in policy.toml.
    Policy(PolicyArgs),
    /// Connect the coding agents on this machine to {display} (MCP configs).
    Setup(SetupArgs),
    /// Print a shell completion script.
    #[command(after_help = "Example:\n  {program} completions zsh > ~/.zfunc/_{program}")]
    Completions(CompletionsArgs),
}

/// `actions`.
#[derive(Debug, Clone, Args)]
pub struct ActionsArgs {
    #[command(subcommand)]
    pub command: ActionsCommand,
}

/// `actions list`.
#[derive(Debug, Clone, Subcommand)]
pub enum ActionsCommand {
    /// Every action with its side effect; `--json` adds the schemas.
    List,
}

/// `call ACTION_ID [--input JSON|-]`.
#[derive(Debug, Clone, Args)]
#[command(after_help = "Examples:
  {program} actions list
  {program} call ACTION_ID --input '{\"name\": \"value\"}'
  echo '{\"name\": \"value\"}' | {program} call ACTION_ID --input -

On error, the ActionError { code, message, details } is printed as JSON on
stderr. Exit codes: 0 ok; 2 invalid_input or not_found; 3 approval_required
or an approval nobody answered; 1 anything else.")]
pub struct CallArgs {
    /// The action id (see `{program} actions list`).
    #[arg(value_name = "ACTION_ID")]
    pub action: String,
    /// The input as JSON, or `-` for stdin. Default: `{}`.
    #[arg(long, short, value_name = "JSON|-")]
    pub input: Option<String>,
}

/// `daemon`.
#[derive(Debug, Clone, Args)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub command: DaemonCommand,
}

/// `daemon run|start|stop|restart|status`.
#[derive(Debug, Clone, Subcommand)]
pub enum DaemonCommand {
    /// Run the daemon in the foreground (`-v` for more logging).
    Run(RunArgs),
    /// Start the daemon in the background (does nothing if it runs).
    #[command(
        after_help = "Examples:\n  {program} daemon start\n  {program} daemon start --idle-timeout never"
    )]
    Start(StartArgs),
    /// Ask the daemon to exit and wait until it has.
    Stop,
    /// Stop the daemon (if it runs), then start it.
    Restart(StartArgs),
    /// Whether the daemon runs, and what it is doing. Exits 3 if it isn't
    /// running.
    Status(StatusArgs),
}

/// `daemon run`.
#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    /// Exit after this many seconds without clients or running work, or
    /// `never`. Default: 1800.
    #[arg(long, value_name = "SECS|never")]
    pub idle_timeout: Option<IdleTimeout>,
    /// Log to the log file next to the socket instead of stderr (used by
    /// `daemon start`).
    #[arg(long, hide = true)]
    pub detached: bool,
    /// Also serve MCP over streamable HTTP on this loopback address
    /// (default {http_addr}), with the bearer token in `mcp-token` next to
    /// the socket and an origin guard (`{program} mcp config --http` writes
    /// a client's config). Turns the idle timeout off unless --idle-timeout
    /// is given.
    #[arg(long, value_name = "ADDR", num_args = 0..=1)]
    pub mcp_http: Option<Option<SocketAddr>>,
}

/// `daemon start|restart`.
#[derive(Debug, Clone, Args)]
pub struct StartArgs {
    /// Exit after this many seconds without clients or running work, or
    /// `never`. Default: 1800.
    #[arg(long, value_name = "SECS|never")]
    pub idle_timeout: Option<IdleTimeout>,
}

/// `daemon status`.
#[derive(Debug, Clone, Args)]
pub struct StatusArgs {
    /// Print the `daemon.status` result as JSON, plus `running`, `socket`,
    /// `log` and this CLI's build (`cli`). Not running: `{ running: false,
    /// socket, log, cli }`, exit 3.
    #[arg(long)]
    pub json: bool,
}

/// `approvals`.
#[derive(Debug, Clone, Args)]
pub struct ApprovalsArgs {
    #[command(subcommand)]
    pub command: Option<ApprovalsCommand>,
}

/// `approvals [list|watch|allow|deny|grants|revoke]`.
#[derive(Debug, Clone, Subcommand)]
pub enum ApprovalsCommand {
    /// List pending approvals (the default).
    List,
    /// Prompt for each pending and new approval until Ctrl-C.
    #[command(after_help = "Examples:\n  {program} approvals watch\n  \
        {program} approvals watch --rex   # in a Rex split beside this pane\n  \
        yes y | {program} approvals watch   # allow everything (careful)")]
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
        /// Also allow what the approval's grant covers until the daemon
        /// restarts.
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

/// `mcp [--tools GROUPS] [config ...]`.
#[derive(Debug, Clone, Args)]
#[command(after_help = "Examples:
  {program} mcp
  {program} mcp --tools all
  {program} mcp --no-daemon
  {program} mcp config --client claude-code --apply")]
pub struct McpArgs {
    /// Tool groups to offer: a comma-separated list of {groups}, or all.
    /// Default: {default_groups}.
    #[arg(long, value_name = "GROUPS")]
    pub tools: Option<String>,
    #[command(subcommand)]
    pub command: Option<McpCommand>,
}

/// `mcp config`.
#[derive(Debug, Clone, Subcommand)]
pub enum McpCommand {
    /// Print an MCP client's config for {display}, or merge it into the
    /// client's config file (`--apply`).
    Config(ConfigArgs),
}

/// `mcp config --client C [--tools G] [--http [--addr A]] [--apply
/// [--project] [--yes]]`.
#[derive(Debug, Clone, Args)]
#[command(after_help = "Examples:
  {program} mcp config --client claude-code
  {program} mcp config --client codex --apply
  {program} mcp config --client cursor --apply --project --yes
  {program} mcp config --client claude-code --tools all --apply
  {program} mcp config --client vscode --http")]
pub struct ConfigArgs {
    /// The MCP client.
    #[arg(long, value_enum, default_value_t = McpClient::Generic)]
    pub client: McpClient,
    /// Tool groups the client gets (written as `mcp --tools ...`, or
    /// `?tools=...` on the URL with --http).
    #[arg(long, value_name = "GROUPS")]
    pub tools: Option<String>,
    /// Use the daemon's streamable HTTP endpoint (start it with `{program}
    /// daemon run --mcp-http`) instead of stdio.
    #[arg(long)]
    pub http: bool,
    /// The daemon's MCP HTTP address, with --http. Default: {http_addr}.
    #[arg(long, value_name = "ADDR", requires = "http")]
    pub addr: Option<SocketAddr>,
    /// Write the config into the client's config file (shows a diff and
    /// asks first). For Claude Code, runs `claude mcp add` when the
    /// `claude` CLI is installed.
    #[arg(long)]
    pub apply: bool,
    /// With --apply: configure the project (the git root around the
    /// current directory) instead of every project for this user.
    #[arg(long, requires = "apply")]
    pub project: bool,
    /// With --apply: don't ask. Without a terminal, --apply only prints
    /// unless --yes is given.
    #[arg(short, long, requires = "apply")]
    pub yes: bool,
}

/// `policy`.
#[derive(Debug, Clone, Args)]
pub struct PolicyArgs {
    #[command(subcommand)]
    pub command: PolicyCommand,
}

/// `policy rules|test`.
#[derive(Debug, Clone, Subcommand)]
pub enum PolicyCommand {
    /// List the rules in the order they are checked: fixed, yours, built-in.
    /// The first that matches an agent's call decides.
    #[command(after_help = "Example:\n  {program} policy rules")]
    Rules,
    /// Explain what the rules would decide if an agent made a call: the
    /// decision, the rule, the prompt, and every rule checked. Runs nothing.
    #[command(after_help = "Examples:
  {program} policy test ACTION_ID '{\"name\": \"value\"}'
  {program} policy test --caller mcp:cursor ACTION_ID")]
    Test {
        /// Who calls: agent-cli:<harness>, mcp:<client> or agent:<session>.
        #[arg(long, default_value = "agent-cli:claude-code")]
        caller: String,
        /// The action's id.
        action: String,
        /// Its input as JSON.
        #[arg(value_name = "JSON")]
        input: Option<String>,
    },
}

/// `setup [--yes|--print] [--project]`.
#[derive(Debug, Clone, Args)]
#[command(after_help = "Examples:
  {program} setup
  {program} setup --yes
  {program} setup --print
  {program} setup --project --yes")]
pub struct SetupArgs {
    /// Don't ask before each change.
    #[arg(short, long, conflicts_with = "print")]
    pub yes: bool,
    /// Only print the commands that would configure each agent.
    #[arg(long)]
    pub print: bool,
    /// Configure the project (the git root around the current directory)
    /// instead of every project for this user.
    #[arg(long)]
    pub project: bool,
}

/// `completions SHELL`.
#[derive(Debug, Clone, Args)]
pub struct CompletionsArgs {
    /// The shell.
    #[arg(value_enum)]
    pub shell: clap_complete::Shell,
}

/// `C`'s clap command with the app's words filled in (see the module
/// docs): parse with it, or use [`parse`].
pub fn command<C: CommandFactory>(app: &impl AppRuntime) -> clap::Command {
    let cli = app.cli();
    let product = app.mcp_product();
    let tools = &product.tools;
    let groups: Vec<&str> = tools.groups.iter().map(|g| g.name.as_ref()).collect();
    let words = [
        ("{program}", cli.program.to_owned()),
        ("{display}", cli.identity.display_name.to_owned()),
        ("{prefix}", cli.identity.env_prefix.to_owned()),
        ("{groups}", groups.join(", ")),
        ("{default_groups}", tools.format(tools.default)),
        ("{http_addr}", app.mcp_http_addr().to_string()),
    ];
    let checked = {
        let product = Arc::clone(&product);
        move |s: &str| -> Result<String, String> { product.tools.parse(s).map(|_| s.to_owned()) }
    };
    let mut command = fill(C::command(), &words);
    if command.find_subcommand("mcp").is_some() {
        let tools_parser = checked.clone();
        command = command.mut_subcommand("mcp", move |mcp| {
            let config_parser = tools_parser.clone();
            mcp.mut_arg("tools", move |a| a.value_parser(tools_parser))
                .mut_subcommand("config", move |config| {
                    config.mut_arg("tools", move |a| a.value_parser(config_parser))
                })
        });
    }
    command
}

/// Parses this process's arguments with [`command`]; exits on bad ones
/// (clap's usage error, exit 2).
pub fn parse<C: CommandFactory + FromArgMatches>(app: &impl AppRuntime) -> C {
    let matches = command::<C>(app).get_matches();
    C::from_arg_matches(&matches).unwrap_or_else(|e| e.exit())
}

/// `cmd` with each `{word}` in its texts (and its arguments' and
/// subcommands') replaced.
fn fill(cmd: clap::Command, words: &[(&str, String)]) -> clap::Command {
    let replace = |text: String| -> Option<String> {
        text.contains('{').then(|| {
            words
                .iter()
                .fold(text, |text, (word, value)| text.replace(word, value))
        })
    };
    let mut cmd = cmd;
    if let Some(text) = cmd.get_about().map(ToString::to_string).and_then(replace) {
        cmd = cmd.about(text);
    }
    if let Some(text) = cmd
        .get_long_about()
        .map(ToString::to_string)
        .and_then(replace)
    {
        cmd = cmd.long_about(text);
    }
    if let Some(text) = cmd
        .get_after_help()
        .map(ToString::to_string)
        .and_then(replace)
    {
        cmd = cmd.after_help(text);
    }
    let ids: Vec<String> = cmd
        .get_arguments()
        .filter(|a| {
            a.get_help().is_some_and(|h| h.to_string().contains('{'))
                || a.get_long_help()
                    .is_some_and(|h| h.to_string().contains('{'))
        })
        .map(|a| a.get_id().to_string())
        .collect();
    for id in ids {
        cmd = cmd.mut_arg(id, |arg| {
            let help = arg.get_help().map(ToString::to_string).and_then(replace);
            let long = arg
                .get_long_help()
                .map(ToString::to_string)
                .and_then(replace);
            let arg = match help {
                Some(help) => arg.help(help),
                None => arg,
            };
            match long {
                Some(long) => arg.long_help(long),
                None => arg,
            }
        });
    }
    let names: Vec<String> = cmd
        .get_subcommands()
        .map(|s| s.get_name().to_owned())
        .collect();
    for name in names {
        cmd = cmd.mut_subcommand(name, |sub| fill(sub, words));
    }
    cmd
}

/// The backend a domain command runs on, in the workspace `root`: the
/// daemon (its connection names `root` as client root) or the app's
/// embedded registry (given the same root), as `--daemon`/`--no-daemon`
/// say ([`open_backend_at`]). Inside a tokio runtime.
pub async fn open<A: AppRuntime>(
    app: &A,
    global: &GlobalArgs,
    root: Option<&Path>,
) -> anyhow::Result<OpenedBackend<<A::Product as Product>::Event>> {
    let cli = app.cli();
    open_backend_at::<A::Product>(
        cli,
        global.mode(),
        &global.socket_path(cli)?,
        &global.spawn(None),
        BusyDaemon::RunInProcess,
        root,
        || embedded(app, root),
    )
    .await
}

/// The app's embedded registry as a backend, with `root` as its client
/// root. Inside a tokio runtime.
pub fn embedded<A: AppRuntime>(
    app: &A,
    root: Option<&Path>,
) -> anyhow::Result<DynBackend<<A::Product as Product>::Event>> {
    let registry = app.embedded_registry(root)?;
    Ok(Arc::new(
        RegistryBackend::try_tokio(registry)?.with_client_root(root.map(Path::to_path_buf)),
    ))
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

/// Runs a standard command; `C` is the app's whole parser (for
/// `completions`), `root` the workspace the command runs in (the client
/// root of `call`, `actions` and `mcp`).
pub fn run<A: AppRuntime, C: CommandFactory>(
    app: &A,
    global: &GlobalArgs,
    root: Option<PathBuf>,
    command: &StandardCommand,
) -> anyhow::Result<Code> {
    match command {
        StandardCommand::Daemon(args) => daemon(app, global, args),
        StandardCommand::Mcp(args) => mcp(app, global, root, args),
        StandardCommand::Setup(args) => setup(app, args),
        StandardCommand::Completions(args) => {
            let mut cmd = self::command::<C>(app);
            let program = app.cli().program;
            clap_complete::generate(args.shell, &mut cmd, program, &mut std::io::stdout());
            Ok(Code::OK)
        }
        StandardCommand::Approvals(args) => runtime()?.block_on(approvals(app, global, args)),
        StandardCommand::Actions(_) => runtime()?.block_on(async {
            let backend = open(app, global, root.as_deref()).await?.backend;
            actions_list(app.cli(), global.json, &*backend).await
        }),
        StandardCommand::Policy(args) => runtime()?.block_on(async {
            let backend = open(app, global, root.as_deref()).await?.backend;
            policy(
                app.cli(),
                global.json,
                &*backend,
                root.as_deref(),
                &args.command,
            )
            .await
        }),
        StandardCommand::Call(args) => runtime()?.block_on(async {
            let input = call_input(args.input.as_deref())?;
            let backend = open(app, global, root.as_deref()).await?.backend;
            call(app.cli(), &*backend, &args.action, input).await
        }),
    }
}

fn daemon<A: AppRuntime>(app: &A, global: &GlobalArgs, args: &DaemonArgs) -> anyhow::Result<Code> {
    let cli = app.cli();
    let socket = global.socket_path(cli)?;
    type E<A> = <<A as AppRuntime>::Product as Product>::Event;
    match &args.command {
        DaemonCommand::Run(run) => {
            let mut options = RunOptions::new(run.idle_timeout, run.detached, global.verbose);
            if let Some(addr) = run.mcp_http {
                options = options.mcp_http(
                    app.mcp_http_product(),
                    addr.unwrap_or_else(|| app.mcp_http_addr()),
                );
            }
            crate::daemon::run_foreground(cli, &socket, options, || app.daemon_registry())
        }
        DaemonCommand::Start(start) => runtime()?.block_on(crate::daemon::start::<E<A>>(
            cli,
            &socket,
            &global.spawn(start.idle_timeout),
        )),
        DaemonCommand::Restart(start) => runtime()?.block_on(crate::daemon::restart::<E<A>>(
            cli,
            &socket,
            &global.spawn(start.idle_timeout),
        )),
        DaemonCommand::Stop => runtime()?.block_on(crate::daemon::stop::<E<A>>(cli, &socket)),
        DaemonCommand::Status(status) => runtime()?.block_on(crate::daemon::status::<E<A>>(
            cli,
            &socket,
            status.json || global.json,
        )),
    }
}

/// `approvals ...`: only the user answers approvals, so an agent running
/// the CLI is refused before anything is sent.
async fn approvals<A: AppRuntime>(
    app: &A,
    global: &GlobalArgs,
    args: &ApprovalsArgs,
) -> anyhow::Result<Code> {
    type E<A> = <<A as AppRuntime>::Product as Product>::Event;
    let cli = app.cli();
    crate::user_only(
        cli.detected(),
        cli.program,
        &format!("{} approvals", cli.program),
    )?;
    let socket = global.socket_path(cli)?;
    let json = global.json;
    let command = match &args.command {
        None | Some(ApprovalsCommand::List) => Approvals::List { json },
        Some(ApprovalsCommand::Watch { rex: true }) => {
            let global_args = vec!["--socket".to_owned(), socket.display().to_string()];
            let exe =
                || -> anyhow::Result<String> { Ok(std::env::current_exe()?.display().to_string()) };
            return crate::approvals::watch_in_rex::<E<A>>(
                cli,
                &socket,
                &RexEnv::from_process(),
                exe,
                &global_args,
            )
            .await;
        }
        Some(ApprovalsCommand::Watch { rex: false }) => Approvals::Watch,
        Some(ApprovalsCommand::Allow { id, session }) => Approvals::Allow {
            id: id.clone(),
            session: *session,
        },
        Some(ApprovalsCommand::Deny { id, reason }) => Approvals::Deny {
            id: id.clone(),
            reason: reason.clone(),
        },
        Some(ApprovalsCommand::Grants) => Approvals::Grants { json },
        Some(ApprovalsCommand::Revoke { grant_id }) => Approvals::Revoke {
            grant_id: grant_id.clone(),
        },
    };
    crate::approvals::run::<E<A>>(cli, &socket, &command).await
}

fn groups(product: &McpProduct, tools: Option<&str>) -> anyhow::Result<GroupSet> {
    match tools {
        Some(tools) => Ok(product
            .tools
            .parse(tools)
            .map_err(|e| Exit::usage(format!("--tools: {e}")))?),
        None => Ok(product.tools.default),
    }
}

fn mcp<A: AppRuntime>(
    app: &A,
    global: &GlobalArgs,
    root: Option<PathBuf>,
    args: &McpArgs,
) -> anyhow::Result<Code> {
    if let Some(McpCommand::Config(config)) = &args.command {
        return mcp_config(app, global, config);
    }
    let product = app.mcp_product();
    let groups = groups(&product, args.tools.as_deref())?;
    // stdout is the MCP channel: logs go to stderr.
    init_logging(
        log_level(global.verbose, LevelFilter::WARN),
        LogTarget::Stderr,
    )?;
    runtime()?.block_on(async {
        let backend = if global.no_daemon {
            StdioBackend::Embedded(embedded(app, root.as_deref())?)
        } else {
            StdioBackend::Daemon {
                socket: global.socket_path(app.cli())?,
                spawn: global.spawn(None),
                root,
            }
        };
        crate::mcp::serve_stdio(app.cli(), product, groups, backend).await
    })
}

fn mcp_config<A: AppRuntime>(
    app: &A,
    global: &GlobalArgs,
    args: &ConfigArgs,
) -> anyhow::Result<Code> {
    let cli = app.cli();
    let product = app.mcp_product();
    let tools = match args.tools.as_deref() {
        Some(tools) => Some(product.tools.format(groups(&product, Some(tools))?)),
        None => None,
    };
    let transport = if args.http {
        let token_file = windlass_mcp::http_token::mcp_token_path(&global.socket_path(cli)?);
        let token = windlass_mcp::http_token::read_token(&token_file)
            .with_context(|| format!("cannot read {}", token_file.display()))?
            .ok_or_else(|| {
                Exit::usage(format!(
                    "no MCP token at {}: start the daemon with `{} daemon run --mcp-http` \
                     once to create it",
                    token_file.display(),
                    cli.program
                ))
            })?;
        let addr = args.addr.unwrap_or_else(|| app.mcp_http_addr());
        Transport::http_with(windlass_mcp::http::url(addr), token, tools)
    } else {
        Transport::stdio_with(stdio_command(cli.program), tools)
    };
    if args.apply {
        return apply(cli, args.client, &transport, args.project, args.yes);
    }
    let snippet = mcp_config::snippet(cli, args.client, &transport);
    if let Some(hint) = snippet.hint {
        eprintln!("{hint}");
    }
    print!("{}", snippet.text);
    Ok(Code::OK)
}

/// `mcp config --apply`: the diff (or the `claude mcp add` command), then
/// the write.
pub fn apply(
    app: &CliApp,
    client: McpClient,
    transport: &Transport,
    project: bool,
    yes: bool,
) -> anyhow::Result<Code> {
    let env = HarnessEnv::from_process()?;
    let plan = mcp_config::plan_apply(app, client, transport, project, &env)?;
    execute(&plan, if yes { Confirm::Yes } else { Confirm::Ask })
}

/// The command an MCP client runs: this executable by `program` name when
/// it is the one on `$PATH`, else by absolute path.
pub fn stdio_command(program: &str) -> String {
    let exe = std::env::current_exe().ok();
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(program))
            .find(|p| p.is_file())
    });
    let same = |a: &Path, b: &Path| std::fs::canonicalize(a).ok() == std::fs::canonicalize(b).ok();
    match (&exe, &on_path) {
        (Some(exe), Some(found)) if same(exe, found) => program.to_owned(),
        (Some(exe), _) => exe.display().to_string(),
        (None, _) => program.to_owned(),
    }
}

/// The MCP client of a coding harness.
pub fn harness_client(harness: Harness) -> McpClient {
    match harness {
        Harness::ClaudeCode => McpClient::ClaudeCode,
        Harness::Codex => McpClient::Codex,
        Harness::Grok => McpClient::Grok,
        Harness::Cursor => McpClient::Cursor,
    }
}

/// `setup`: for each coding harness found, `mcp config --client <it>
/// --apply`.
fn setup<A: AppRuntime>(app: &A, args: &SetupArgs) -> anyhow::Result<Code> {
    let cli = app.cli();
    let program = cli.program;
    let env = HarnessEnv::from_process()?;
    let found = detect(&env);
    println!("{}", found_line(&found));
    if found.is_empty() {
        println!(
            "Configure a client by hand with `{program} mcp config --client <client>` \
             (claude-code, codex, grok, cursor, vscode, claude-desktop)."
        );
        return Ok(Code::OK);
    }
    let project = if args.project { " --project" } else { "" };
    let mut code = Code::OK;
    for detected in &found {
        let id = detected.harness.id();
        if args.print {
            println!("{program} mcp config --client {id} --apply{project}");
            continue;
        }
        println!("\n{}:", detected.harness.label());
        let transport = Transport::stdio_with(stdio_command(program), None);
        match apply(
            cli,
            harness_client(detected.harness),
            &transport,
            args.project,
            args.yes,
        ) {
            Ok(Code::OK) => {}
            Ok(other) => code = other,
            Err(e) => {
                eprintln!("{}{}: {e:#}", cli.error_prefix, detected.harness.label());
                code = Code::FAILED;
            }
        }
    }
    if !args.print
        && let Some(next) = app.setup_next_steps()
    {
        println!("\n{next}");
    }
    Ok(code)
}

/// Reports an action error: JSON on stderr with `json`, else `<error
/// prefix><code>: <message>`; returns its exit code ([`code_for_error`]).
pub fn fail(app: &CliApp, json: bool, error: &ActionError) -> anyhow::Result<Code> {
    if json {
        eprintln!("{}", output::json(error)?);
    } else {
        eprintln!("{}{}: {}", app.error_prefix, error.code, error.message);
    }
    Ok(code_for_error(error))
}

/// `actions list [--json]`: every action with its side effect and title
/// (`--json`: the specs, schemas included).
pub async fn actions_list<E: WireEvent>(
    app: &CliApp,
    json: bool,
    backend: &dyn windlass_protocol::Backend<Event = E>,
) -> anyhow::Result<Code> {
    let specs = match backend.specs().await {
        Ok(specs) => specs,
        Err(error) => return fail(app, json, &error),
    };
    if json {
        println!("{}", output::json(&specs)?);
        return Ok(Code::OK);
    }
    let rows: Vec<Vec<String>> = specs
        .iter()
        .map(|s| {
            vec![
                s.id.to_string(),
                serde_json::to_value(s.side_effect)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                s.title.clone(),
            ]
        })
        .collect();
    println!(
        "{}",
        output::table(&["ACTION", "EFFECT", "TITLE"].map(String::from), &rows)
    );
    Ok(Code::OK)
}

/// `policy rules|test`: the `policy.*` actions' output as text (JSON with
/// `json`). `test` names `root` as the call's workspace.
pub async fn policy<E: WireEvent>(
    app: &CliApp,
    json: bool,
    backend: &dyn windlass_protocol::Backend<Event = E>,
    root: Option<&Path>,
    command: &PolicyCommand,
) -> anyhow::Result<Code> {
    let (action, input) = match command {
        PolicyCommand::Rules => ("policy.rules", json!({})),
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
            if let Some(root) = root {
                call["workspace"] = json!(root.display().to_string());
            }
            ("policy.test", call)
        }
    };
    let out = match backend
        .invoke(Invocation::new(action, input, app.caller()))
        .await
    {
        Ok(out) => out,
        Err(error) => return fail(app, json, &error),
    };
    if json {
        println!("{}", output::json(&out)?);
        return Ok(Code::OK);
    }
    let text = match command {
        PolicyCommand::Rules => rules_text(&serde_json::from_value(out)?),
        PolicyCommand::Test { .. } => test_text(&serde_json::from_value(out)?),
    };
    println!("{text}");
    Ok(Code::OK)
}

fn rules_text(out: &ListRulesOutput) -> String {
    let mut lines = Vec::new();
    match (&out.policy_file, &out.error) {
        (Some(path), Some(error)) => lines.push(format!("Your rules: {path} (refused: {error})")),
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
}

fn test_text(out: &TestPolicyOutput) -> String {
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
}

/// `call`'s `--input`: JSON, `-` for stdin, `{}` when absent or blank.
pub fn call_input(input: Option<&str>) -> anyhow::Result<Value> {
    let text = match input {
        None => String::new(),
        Some("-") => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            text
        }
        Some(text) => text.to_owned(),
    };
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    Ok(serde_json::from_str(&text)
        .map_err(|e| Exit::usage(format!("--input is not valid JSON: {e}")))?)
}

/// `call ACTION_ID`: the output as JSON on stdout; an error as JSON on
/// stderr, with its exit code ([`code_for_error`]).
pub async fn call<E: WireEvent>(
    app: &CliApp,
    backend: &dyn windlass_protocol::Backend<Event = E>,
    action: &str,
    input: Value,
) -> anyhow::Result<Code> {
    match backend
        .invoke(Invocation::new(action, input, app.caller()))
        .await
    {
        Ok(value) => {
            println!("{}", output::json(&value)?);
            Ok(Code::OK)
        }
        Err(error) => {
            eprintln!("{}", output::json(&error)?);
            Ok(code_for_error(&error))
        }
    }
}

impl ValueEnum for McpClient {
    fn value_variants<'a>() -> &'a [Self] {
        &[
            Self::ClaudeCode,
            Self::Codex,
            Self::Grok,
            Self::Cursor,
            Self::Vscode,
            Self::ClaudeDesktop,
            Self::Generic,
        ]
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::Cursor => "cursor",
            Self::Vscode => "vscode",
            Self::ClaudeDesktop => "claude-desktop",
            Self::Generic => "generic",
        }))
    }
}
