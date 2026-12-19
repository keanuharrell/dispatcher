//! `notes`: the CLI. clap parses; `windlass-cli` does the daemon wiring,
//! agent detection, approvals console, exit codes and MCP client configs.

use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, LazyLock, OnceLock};

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use futures::FutureExt;
use notes::backend::{DynBackend, WithWorkspace};
use notes::workspace::Workspace;
use notes::{Event, NOTES, Notes, NotesHome, Options};
use serde_json::{Value, json};
use tracing::level_filters::LevelFilter;
use windlass_cli::approvals::ApprovalsCommand;
use windlass_cli::backend::{BackendMode, BusyDaemon, open_backend};
use windlass_cli::daemon::IdleTimeout;
use windlass_cli::mcp_config::{McpClient, Transport, snippet};
use windlass_cli::spawn::{SpawnOptions, connect_or_start_as};
use windlass_cli::{CliApp, Code, Exit, code_for, code_of};
use windlass_core::action::{ActionError, ApprovalBroker, AuditSink, Invocation};
use windlass_core::file_audit::FileAudit;
use windlass_daemon::{DaemonConfig, LogTarget, init_logging};
use windlass_mcp::{Connect, GroupSet, McpServer, PerClientBackend};
use windlass_protocol::{Backend, ClientInfo, ClientKind, RegistryBackend};

static APP: LazyLock<CliApp> =
    LazyLock::new(|| CliApp::new(NOTES, "notes", env!("CARGO_PKG_VERSION")));

#[derive(Debug, Parser)]
#[command(
    name = "notes",
    version,
    about = "Local-first Markdown notes your coding agent can use safely"
)]
struct Cli {
    #[command(flatten)]
    global: Global,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Args)]
struct Global {
    /// The daemon's socket (default: $NOTES_SOCKET, else the per-user one).
    #[arg(long, global = true, value_name = "PATH")]
    socket: Option<PathBuf>,
    /// Run in the daemon, starting it if needed.
    #[arg(long, global = true, conflicts_with = "no_daemon")]
    daemon: bool,
    /// Run in this process.
    #[arg(long, global = true)]
    no_daemon: bool,
    /// The workspace (default: the nearest notes.toml above the current directory).
    #[arg(short, long, global = true, value_name = "DIR")]
    workspace: Option<PathBuf>,
    /// Print results as JSON.
    #[arg(long, global = true)]
    json: bool,
    /// More logging (-vv: even more).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Make a directory a workspace (and approve it for agents).
    Init {
        path: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
    },
    /// List notes.
    List {
        #[arg(long)]
        tag: Option<String>,
    },
    /// Print a note.
    Get { id: String },
    /// Create a note (body from --body, else from stdin when piped).
    New {
        title: String,
        #[arg(long = "tag")]
        tags: Vec<String>,
        #[arg(long)]
        body: Option<String>,
    },
    /// Replace a note's body with stdin.
    Edit {
        id: String,
        #[arg(long)]
        title: Option<String>,
        /// Replace the tags (repeat for several).
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
    /// Delete a note.
    Rm { id: String },
    /// Find notes containing some text.
    Search { query: String },
    /// "Publish" a note (copies it to outbox/).
    Publish { id: String },
    /// The background daemon that holds approvals.
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
    /// Answer agents' approvals (needs the daemon).
    Approvals {
        #[command(subcommand)]
        command: Option<ApprovalsCmd>,
    },
    /// The notes as MCP tools over stdio.
    Mcp(McpArgs),
}

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    /// Run in the foreground.
    Run {
        #[arg(long, value_name = "SECS|never")]
        idle_timeout: Option<IdleTimeout>,
        #[arg(long, hide = true)]
        detached: bool,
    },
    Start {
        #[arg(long, value_name = "SECS|never")]
        idle_timeout: Option<IdleTimeout>,
    },
    Stop,
    Restart,
    Status,
}

#[derive(Debug, Subcommand)]
enum ApprovalsCmd {
    List,
    /// Prompt for each approval until Ctrl-C.
    Watch,
    Allow {
        id: String,
        /// Also allow later calls the approval covers.
        #[arg(long)]
        session: bool,
    },
    Deny {
        id: String,
        #[arg(long)]
        reason: Option<String>,
    },
    Grants,
    Revoke {
        grant_id: String,
    },
}

#[derive(Debug, Args)]
struct McpArgs {
    /// Tool groups: core (the default), extra, or all.
    #[arg(long, default_value = "core", value_parser = notes::mcp::parse_tools)]
    tools: GroupSet,
    #[command(subcommand)]
    command: Option<McpCommand>,
}

#[derive(Debug, Subcommand)]
enum McpCommand {
    /// Print an MCP client's config for `notes mcp`.
    Config {
        #[arg(long, default_value = "generic", value_parser = [
            "claude-code", "codex", "grok", "cursor", "vscode", "claude-desktop", "generic"
        ])]
        client: String,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = run(&cli);
    if let Some(Some(audit)) = AUDIT.get() {
        audit.flush();
    }
    let code = result.unwrap_or_else(|e| {
        eprintln!("error: {e:#}");
        code_of(&e)
    });
    if code != Code::OK && windlass_cli::agent::approval_was_unanswerable() {
        return Code::APPROVAL_NEEDED.into();
    }
    code.into()
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

fn run(cli: &Cli) -> anyhow::Result<Code> {
    let g = &cli.global;
    let (action, input) = match &cli.command {
        Command::Daemon { command } => return daemon(g, command),
        Command::Approvals { command } => return approvals(g, command.as_ref()),
        Command::Mcp(args) => return mcp(g, args),
        Command::Init { path, name } => {
            let path = std::path::absolute(path.clone().unwrap_or_else(|| ".".into()))?;
            ("workspace.init", json!({ "path": path, "name": name }))
        }
        Command::List { tag } => ("note.list", json!({ "tag": tag })),
        Command::Get { id } => ("note.get", json!({ "id": id })),
        Command::New { title, tags, body } => {
            let body = match body {
                Some(body) => body.clone(),
                None if !std::io::stdin().is_terminal() => stdin()?,
                None => String::new(),
            };
            (
                "note.create",
                json!({ "title": title, "tags": tags, "body": body }),
            )
        }
        Command::Edit { id, title, tags } => {
            let mut input = json!({ "id": id, "body": stdin()?, "title": title });
            if !tags.is_empty() {
                input["tags"] = json!(tags);
            }
            ("note.update", input)
        }
        Command::Rm { id } => ("note.delete", json!({ "id": id })),
        Command::Search { query } => ("note.search", json!({ "query": query })),
        Command::Publish { id } => ("note.publish", json!({ "id": id })),
    };
    let out = runtime()?.block_on(async {
        let backend = open(g).await?;
        backend
            .invoke(Invocation::new(action, without_nulls(input), APP.caller()))
            .await
            .map_err(action_error)
    })?;
    if g.json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        print_human(action, &out);
    }
    Ok(Code::OK)
}

fn stdin() -> anyhow::Result<String> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    Ok(text)
}

/// Optional arguments the user left out are absent, not `null`.
fn without_nulls(mut input: Value) -> Value {
    if let Value::Object(map) = &mut input {
        map.retain(|_, v| !v.is_null());
    }
    input
}

fn action_error(e: ActionError) -> anyhow::Error {
    Exit::new(code_for(e.code), e.message).into()
}

fn print_human(action: &str, out: &Value) {
    let s = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    match action {
        "workspace.init" => println!(
            "workspace {:?} at {} (agents may use it)",
            s(&out["name"]),
            s(&out["root"])
        ),
        "note.list" => {
            for n in out["notes"].as_array().into_iter().flatten() {
                println!("{}\t{}\t{}", s(&n["id"]), s(&n["title"]), n["tags"]);
            }
        }
        "note.get" => println!(
            "# {}\ntags: {}\n\n{}",
            s(&out["title"]),
            out["tags"],
            s(&out["body"]).trim_end()
        ),
        "note.search" => {
            for m in out["matches"].as_array().into_iter().flatten() {
                println!("{}: {}", s(&m["id"]), s(&m["line"]));
            }
        }
        "note.publish" => println!("published {} to {}", s(&out["id"]), s(&out["path"])),
        "note.delete" => println!("deleted {}", s(&out["id"])),
        _ => println!("saved {}", s(&out["id"])),
    }
}

fn socket(g: &Global) -> anyhow::Result<PathBuf> {
    match &g.socket {
        Some(path) => Ok(path.clone()),
        None => Ok(NOTES.default_socket_path()?),
    }
}

/// The workspace of this call: `-w`, else the nearest one above here.
fn workspace_root(g: &Global) -> Option<String> {
    let dir = match &g.workspace {
        Some(dir) => std::path::absolute(dir).ok()?,
        None => Workspace::find(&std::env::current_dir().ok()?)?,
    };
    Some(dir.display().to_string())
}

static AUDIT: OnceLock<Option<Arc<FileAudit>>> = OnceLock::new();

/// The audit log (`$NOTES_AUDIT_LOG`, else `<state dir>/notes/audit.jsonl`).
fn audit() -> Option<Arc<dyn AuditSink>> {
    let audit = AUDIT.get_or_init(|| {
        let path = std::env::var_os("NOTES_AUDIT_LOG")
            .map(PathBuf::from)
            .or_else(|| NOTES.audit_path())?;
        FileAudit::open(path).ok().map(Arc::new)
    });
    audit.clone().map(|a| a as Arc<dyn AuditSink>)
}

/// The registry in this process. Nobody can answer an approval here, so
/// an agent's "ask" is denied at once (and the CLI exits 3).
fn embedded(root: Option<String>) -> anyhow::Result<DynBackend> {
    let registry = notes::registry(Options {
        home: NotesHome {
            default: root.map(PathBuf::from),
        },
        known: notes::known_roots(),
        policy_file: notes::policy_path(),
        audit: audit(),
        broker: ApprovalBroker::no_responder(),
    })?;
    Ok(Arc::new(RegistryBackend::tokio(registry)))
}

/// The daemon if one runs (or `--daemon`), else this process.
async fn open(g: &Global) -> anyhow::Result<DynBackend> {
    let root = workspace_root(g);
    let spawn = SpawnOptions {
        verbose: g.verbose,
        ..SpawnOptions::default()
    };
    let mode = BackendMode::from_flags(g.daemon, g.no_daemon);
    let embedded_root = root.clone();
    let opened = open_backend::<Notes>(
        &APP,
        mode,
        &socket(g)?,
        &spawn,
        BusyDaemon::RunInProcess,
        || embedded(embedded_root),
    )
    .await?;
    Ok(Arc::new(WithWorkspace::new(opened.backend, root)))
}

fn log_level(verbose: u8, base: LevelFilter) -> LevelFilter {
    match verbose {
        0 => base,
        1 => LevelFilter::DEBUG,
        _ => LevelFilter::TRACE,
    }
}

fn daemon(g: &Global, command: &DaemonCommand) -> anyhow::Result<Code> {
    let socket = socket(g)?;
    let spawn = |idle: &Option<IdleTimeout>| SpawnOptions {
        idle_timeout: idle.map(|t| t.to_string()),
        verbose: g.verbose,
        ..SpawnOptions::default()
    };
    let rt = runtime()?;
    match command {
        DaemonCommand::Run {
            idle_timeout,
            detached,
        } => {
            drop(rt);
            let mut config = DaemonConfig::new(NOTES, &socket);
            if let Some(idle) = idle_timeout {
                config.idle_timeout = idle.0;
            }
            // Only a daemon started on demand may be replaced by another build.
            config.replaceable = *detached && idle_timeout.is_none();
            let level = log_level(g.verbose, LevelFilter::INFO);
            if *detached {
                init_logging(level, LogTarget::File(&config.log_path()))?;
            } else {
                init_logging(level, LogTarget::Stderr)?;
            }
            notes::daemon::run_blocking(config, audit())?;
            Ok(Code::OK)
        }
        DaemonCommand::Start { idle_timeout } => rt.block_on(windlass_cli::daemon::start::<Event>(
            &APP,
            &socket,
            &spawn(idle_timeout),
        )),
        DaemonCommand::Stop => rt.block_on(windlass_cli::daemon::stop::<Event>(&APP, &socket)),
        DaemonCommand::Restart => rt.block_on(windlass_cli::daemon::restart::<Event>(
            &APP,
            &socket,
            &spawn(&None),
        )),
        DaemonCommand::Status => {
            rt.block_on(windlass_cli::daemon::status::<Event>(&APP, &socket, g.json))
        }
    }
}

fn approvals(g: &Global, command: Option<&ApprovalsCmd>) -> anyhow::Result<Code> {
    windlass_cli::user_only(APP.detected(), "notes", "notes approvals")?;
    let command = match command {
        None | Some(ApprovalsCmd::List) => ApprovalsCommand::List { json: g.json },
        Some(ApprovalsCmd::Watch) => ApprovalsCommand::Watch,
        Some(ApprovalsCmd::Allow { id, session }) => ApprovalsCommand::Allow {
            id: id.clone(),
            session: *session,
        },
        Some(ApprovalsCmd::Deny { id, reason }) => ApprovalsCommand::Deny {
            id: id.clone(),
            reason: reason.clone(),
        },
        Some(ApprovalsCmd::Grants) => ApprovalsCommand::Grants { json: g.json },
        Some(ApprovalsCmd::Revoke { grant_id }) => ApprovalsCommand::Revoke {
            grant_id: grant_id.clone(),
        },
    };
    runtime()?.block_on(windlass_cli::approvals::run::<Event>(
        &APP,
        &socket(g)?,
        &command,
    ))
}

fn mcp(g: &Global, args: &McpArgs) -> anyhow::Result<Code> {
    if let Some(McpCommand::Config { client }) = &args.command {
        let client = match client.as_str() {
            "claude-code" => McpClient::ClaudeCode,
            "codex" => McpClient::Codex,
            "grok" => McpClient::Grok,
            "cursor" => McpClient::Cursor,
            "vscode" => McpClient::Vscode,
            "claude-desktop" => McpClient::ClaudeDesktop,
            _ => McpClient::Generic,
        };
        let exe = std::env::current_exe()?.display().to_string();
        let out = snippet(&APP, client, &Transport::stdio_with(exe, None));
        if let Some(hint) = out.hint {
            eprintln!("{hint}");
        }
        print!("{}", out.text);
        return Ok(Code::OK);
    }
    // stdout is the MCP channel: logs go to stderr.
    init_logging(log_level(g.verbose, LevelFilter::WARN), LogTarget::Stderr)?;
    let root = workspace_root(g);
    let server = if g.no_daemon {
        let backend = Arc::new(WithWorkspace::new(embedded(root.clone())?, root));
        McpServer::in_process(notes::mcp::product(), backend)
    } else {
        let socket = socket(g)?;
        let spawn = SpawnOptions {
            verbose: g.verbose,
            ..SpawnOptions::default()
        };
        // One daemon connection per MCP client name, opened after the MCP
        // handshake told us that name (the daemon fixes a connection's caller).
        let connect: Connect<Event> = Arc::new(move |name: String| {
            let (socket, spawn, root) = (socket.clone(), spawn.clone(), root.clone());
            async move {
                let info = ClientInfo::new(name, ClientKind::Mcp, env!("CARGO_PKG_VERSION"))
                    .with_reconnects(true);
                let connected = connect_or_start_as::<Event>(&APP, &socket, &spawn, info)
                    .await
                    .map_err(|e| ActionError::transport(format!("daemon: {e:#}")))?;
                let client: DynBackend = Arc::new(connected.client);
                Ok(Arc::new(WithWorkspace::new(client, root)) as Arc<dyn Backend<Event = Event>>)
            }
            .boxed()
        });
        McpServer::new(notes::mcp::product(), PerClientBackend::new(connect))
    };
    runtime()?
        .block_on(windlass_mcp::serve_stdio(server.tools(args.tools)))
        .map_err(|e| anyhow::anyhow!("the MCP server failed: {e}"))
        .context("notes mcp")?;
    Ok(Code::OK)
}
