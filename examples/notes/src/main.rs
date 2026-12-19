//! `notes`: the CLI. The note commands are the app's; `windlass-cli`'s
//! `commands` (feature `clap`) brings the rest: `daemon`, `approvals`,
//! `mcp`, `mcp config`, `actions`, `call`, `setup`, `completions`, with
//! the daemon wiring, agent detection, exit codes and the audit log.

use std::io::{IsTerminal, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, LazyLock};

use clap::{Parser, Subcommand};
use notes::workspace::Workspace;
use notes::{NOTES, Notes, NotesHome, Options, Registry};
use serde_json::{Value, json};
use windlass_cli::commands::{self, AppRuntime, GlobalArgs, StandardCommand};
use windlass_cli::{CliApp, Code, Exit};
use windlass_core::action::{ApprovalBroker, Invocation};
use windlass_core::file_audit::FileAudit;
use windlass_mcp::McpProduct;

static APP: LazyLock<CliApp> =
    LazyLock::new(|| CliApp::new(NOTES, "notes", env!("CARGO_PKG_VERSION")));

/// What the kernel's commands need from Notes.
struct NotesApp;

impl NotesApp {
    fn registry(
        root: Option<&Path>,
        broker: ApprovalBroker<Notes>,
    ) -> anyhow::Result<Arc<Registry>> {
        let audit = windlass_cli::audit::open(|| FileAudit::open(NOTES.audit_log_path()?).ok());
        Ok(notes::registry(Options {
            home: NotesHome {
                default: root.map(Path::to_path_buf),
            },
            known: notes::known_roots(),
            policy_file: NOTES.policy_path(),
            audit,
            broker,
        })?)
    }
}

impl AppRuntime for NotesApp {
    type Product = Notes;

    fn cli(&self) -> &CliApp {
        &APP
    }

    /// Nobody can answer an approval here: an agent's "ask" is denied at
    /// once (and the CLI exits 3).
    fn embedded_registry(&self, root: Option<&Path>) -> anyhow::Result<Arc<Registry>> {
        Self::registry(root, ApprovalBroker::no_responder())
    }

    /// Agents' asks wait for `notes approvals watch`.
    fn daemon_registry(&self) -> anyhow::Result<Arc<Registry>> {
        Self::registry(None, ApprovalBroker::interactive())
    }

    fn mcp_product(&self) -> Arc<McpProduct> {
        notes::mcp::product()
    }

    fn mcp_http_addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 7379))
    }

    fn setup_next_steps(&self) -> Option<String> {
        Some(
            "Then: `notes init` in a directory of notes, and `notes daemon start` with `notes \
             approvals watch` to answer agents' writes."
                .into(),
        )
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "notes",
    version,
    about = "Local-first Markdown notes your coding agent can use safely"
)]
struct Cli {
    #[command(flatten)]
    global: GlobalArgs,
    /// The workspace (default: the nearest notes.toml above the current directory).
    #[arg(short, long, global = true, value_name = "DIR")]
    workspace: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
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
    #[command(flatten)]
    Standard(StandardCommand),
}

fn main() -> ExitCode {
    let cli: Cli = commands::parse(&NotesApp);
    windlass_cli::run_main(&APP, || run(&cli))
}

fn run(cli: &Cli) -> anyhow::Result<Code> {
    // The workspace of this call: `-w`, else the nearest one above here.
    let root = match &cli.workspace {
        Some(dir) => Some(std::path::absolute(dir)?),
        None => Workspace::find(&std::env::current_dir()?),
    };
    let (action, input) = match &cli.command {
        Command::Standard(command) => {
            return commands::run::<_, Cli>(&NotesApp, &cli.global, root, command);
        }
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
            let input = json!({ "title": title, "tags": tags, "body": body });
            ("note.create", input)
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
    // Optional arguments the user left out are absent, not `null`.
    let mut input = input;
    if let Value::Object(map) = &mut input {
        map.retain(|_, v| !v.is_null());
    }
    let runtime = tokio::runtime::Runtime::new()?;
    let out = runtime.block_on(async {
        let backend = commands::open(&NotesApp, &cli.global, root.as_deref()).await?;
        let call = Invocation::new(action, input, APP.caller());
        anyhow::Ok(backend.backend.invoke(call).await.map_err(Exit::from)?)
    })?;
    if cli.global.json {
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
