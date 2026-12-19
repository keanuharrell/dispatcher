//! `dispatch` with no arguments (or `dispatch status`): where am I, what is
//! running, and what to type next.
//!
//! Read-only and quick: it connects to a daemon if one answers but never
//! starts one, and otherwise reads through an embedded host.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anstream::println;
use anstyle::{AnsiColor, Style};
use clap::Args;
use dispatcher_core::actions::ListSecretsOutput;
use dispatcher_core::find_root;
use dispatcher_protocol::Backend;
use serde_json::{Value, json};

use crate::backend::{embedded_host, forward_secret_env, secrets_from_env};
use crate::cli::GlobalArgs;
use crate::commands::{agent, block_on, invoke, open_workspace, stdout_is_tty, to_json};
use crate::daemon_spawn::connect;
use crate::exit::Code;

/// How long the agent credential check may take (it can ask `ant`).
const CREDENTIAL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default, Args)]
#[command(after_help = "Examples:\n  dispatch\n  dispatch status --json")]
pub struct StatusArgs {
    /// Print the status as one JSON object.
    #[arg(long)]
    pub json: bool,
}

/// The status line when the OS keychain can't be opened (the reason is
/// logged at debug level, `-v`).
const NO_KEYCHAIN: &str = if cfg!(target_os = "linux") {
    "secrets come from DISPATCHER_SECRET_<NAME> environment variables and can't be saved; \
     start a Secret Service such as gnome-keyring to save them (DISPATCHER_SECRETS=env hides this)"
} else {
    "secrets come from DISPATCHER_SECRET_<NAME> environment variables and can't be saved \
     (`dispatch -v` shows why; DISPATCHER_SECRETS=env hides this)"
};

const GREEN: Style = AnsiColor::Green.on_default();
const YELLOW: Style = AnsiColor::Yellow.on_default();
const DIM: Style = Style::new().dimmed();
const BOLD: Style = Style::new().bold();

pub fn run(global: &GlobalArgs, args: &StatusArgs) -> anyhow::Result<Code> {
    block_on(global, run_async(global, args))
}

async fn run_async(global: &GlobalArgs, args: &StatusArgs) -> anyhow::Result<Code> {
    let socket = global.socket_path()?;
    let daemon = connect(&socket).await.ok().flatten();
    let daemon_pid = daemon.as_ref().map(|(_, init)| init.server.pid);
    let backend: Arc<dyn Backend> = match daemon {
        Some((client, _)) => Arc::new(forward_secret_env(client)),
        None => Arc::new(embedded_host()?),
    };

    let cwd = std::env::current_dir()?;
    let workspace = match find_root(&cwd) {
        Some(root) => Some(workspace_status(&*backend, root).await),
        None => None,
    };
    let browser = if daemon_pid.is_some() {
        invoke(&*backend, "browser.status", json!({})).await.ok()
    } else {
        None
    };
    let extensions: Vec<String> = browser
        .as_ref()
        .and_then(|b| b["peers"].as_array())
        .map(|peers| {
            peers
                .iter()
                .map(|p| p["version"].as_str().unwrap_or("?").to_owned())
                .collect()
        })
        .unwrap_or_default();
    let (provider, credential) =
        match tokio::time::timeout(CREDENTIAL_TIMEOUT, agent::configured_credential(&*backend))
            .await
        {
            Ok(Ok((provider, source))) => (provider, source),
            _ => ("anthropic".to_owned(), None),
        };

    let secrets = match &workspace {
        Some(WorkspaceStatus::Open {
            id, default_env, ..
        }) => tokio::time::timeout(
            CREDENTIAL_TIMEOUT,
            secrets_status(&*backend, id, default_env.as_deref()),
        )
        .await
        .ok()
        .flatten(),
        _ => None,
    };

    // Whether secrets can be saved: only asked when the keychain is in use
    // (`DISPATCHER_SECRETS=env` or `memory` chose to do without it).
    let keychain = match secrets_from_env() {
        Ok(None) => Some(dispatcher_host::keychain_unavailable().is_none()),
        _ => None,
    };

    let mut next = suggestions(workspace.as_ref());
    if let Some(secrets) = &secrets
        && keychain != Some(false)
        && let Some(first) = secrets.unset.first()
    {
        next.insert(
            0,
            (
                format!("dispatch secret set {first}{}", secrets.env_flag()),
                "store a missing secret in the keychain (prompted, never in history)",
            ),
        );
    }
    if args.json {
        let doc = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "workspace": workspace.as_ref().map(WorkspaceStatus::to_json),
            "daemon": {
                "running": daemon_pid.is_some(),
                "pid": daemon_pid,
                "socket": socket,
            },
            "browser": {
                "connected": !extensions.is_empty(),
                "checked": daemon_pid.is_some(),
            },
            "secrets": secrets.as_ref().map(SecretsStatus::to_json),
            "keychain": { "available": keychain },
            "agent": { "provider": provider, "credential": credential },
            "next": next.iter().map(|(cmd, what)| json!({ "command": cmd, "description": what })).collect::<Vec<_>>(),
        });
        println!("{}", to_json(&doc, stdout_is_tty())?);
        return Ok(Code::OK);
    }

    println!(
        "{BOLD}dispatch {}{BOLD:#} {DIM}· HTTP client for you and your coding agent{DIM:#}\n",
        env!("CARGO_PKG_VERSION")
    );
    match &workspace {
        Some(WorkspaceStatus::Open {
            name,
            root,
            requests,
            default_env,
            ..
        }) => {
            let env = default_env
                .as_deref()
                .map_or_else(String::new, |e| format!(" · default env {e}"));
            let noun = if *requests == 1 {
                "request"
            } else {
                "requests"
            };
            println!(
                "  workspace  {GREEN}{name}{GREEN:#} {DIM}{}{DIM:#} · {requests} {noun}{env}",
                root.display()
            );
        }
        Some(WorkspaceStatus::Broken { root, error }) => println!(
            "  workspace  {YELLOW}cannot open {}{YELLOW:#}: {error}",
            root.display()
        ),
        None => println!(
            "  workspace  {DIM}none here (one-off requests don't need one; `dispatch init` creates one, `dispatch init --example` a sample){DIM:#}"
        ),
    }
    if let Some(secrets) = &secrets {
        let scope = secrets
            .env
            .as_deref()
            .map_or_else(String::new, |e| format!(" in {e}"));
        if secrets.declared == 0 {
            println!(
                "  secrets    {DIM}none declared{scope} (`dispatch secret set token` stores one in the keychain){DIM:#}"
            );
        } else if secrets.unset.is_empty() {
            println!(
                "  secrets    {GREEN}{} set{GREEN:#}{DIM}{scope} (`dispatch secret list`){DIM:#}",
                secrets.declared
            );
        } else {
            println!(
                "  secrets    {YELLOW}{} of {} not set{YELLOW:#}{scope}: {} {DIM}(`dispatch secret set {}{}`){DIM:#}",
                secrets.unset.len(),
                secrets.declared,
                secrets.unset.join(", "),
                secrets.unset[0],
                secrets.env_flag(),
            );
        }
    }
    if keychain == Some(false) {
        println!("  keychain   {YELLOW}none available{YELLOW:#}{DIM}: {NO_KEYCHAIN}{DIM:#}");
    }
    match daemon_pid {
        Some(pid) => println!("  daemon     {GREEN}running{GREEN:#} {DIM}(pid {pid}){DIM:#}"),
        None => println!(
            "  daemon     {DIM}not running (fine: commands run in-process; `dispatch daemon start` for live app sync){DIM:#}"
        ),
    }
    match (daemon_pid, extensions.is_empty()) {
        (Some(_), false) => println!(
            "  browser    {GREEN}extension connected{GREEN:#} {DIM}({}){DIM:#}",
            extensions.join(", ")
        ),
        (Some(_), true) => println!(
            "  browser    {DIM}extension not connected (`dispatch browser install`){DIM:#}"
        ),
        (None, _) => {
            println!("  browser    {DIM}unknown (the daemon talks to the extension){DIM:#}")
        }
    }
    // The built-in agent is parked (ARCHITECTURE.md §14): only shown once
    // someone gave it a credential.
    if let Some(source) = &credential {
        println!("  agent      {GREEN}{provider}{GREEN:#} {DIM}credential from {source}{DIM:#}")
    }
    println!("\n{BOLD}Try:{BOLD:#}");
    let width = next.iter().map(|(c, _)| c.len()).max().unwrap_or(0);
    for (cmd, what) in &next {
        println!("  {cmd:<width$}  {DIM}{what}{DIM:#}");
    }
    println!(
        "\n{DIM}`dispatch --help` lists every command; `dispatch help agents` is the guide for coding agents.{DIM:#}"
    );
    Ok(Code::OK)
}

/// The default environment's secrets: how many it declares, which have no
/// value. Never values.
#[derive(Debug)]
struct SecretsStatus {
    env: Option<String>,
    declared: usize,
    unset: Vec<String>,
    /// Several environments: commands name `--env`.
    several_envs: bool,
}

impl SecretsStatus {
    fn env_flag(&self) -> String {
        match (&self.env, self.several_envs) {
            (Some(env), true) => format!(" --env {env}"),
            _ => String::new(),
        }
    }

    fn to_json(&self) -> Value {
        json!({ "env": self.env, "declared": self.declared, "unset": self.unset })
    }
}

/// `secret.list` for the default environment (every one without a default).
async fn secrets_status(
    backend: &dyn Backend,
    workspace: &str,
    env: Option<&str>,
) -> Option<SecretsStatus> {
    let mut input = json!({ "workspace": workspace });
    if let Some(env) = env {
        input["env"] = json!(env);
    }
    let out = invoke(backend, "secret.list", input).await.ok()?;
    let list: ListSecretsOutput = serde_json::from_value(out).ok()?;
    let envs: std::collections::BTreeSet<&str> =
        list.secrets.iter().map(|s| s.env.as_str()).collect();
    Some(SecretsStatus {
        env: env.map(str::to_owned),
        declared: list.secrets.len(),
        unset: list
            .secrets
            .iter()
            .filter(|s| s.source.is_none())
            .map(|s| s.name.clone())
            .collect(),
        several_envs: env.is_none() && envs.len() > 1,
    })
}

#[derive(Debug)]
enum WorkspaceStatus {
    Open {
        name: String,
        id: String,
        root: PathBuf,
        requests: usize,
        default_env: Option<String>,
        environments: Vec<String>,
        first_request: Option<String>,
    },
    Broken {
        root: PathBuf,
        error: String,
    },
}

impl WorkspaceStatus {
    fn to_json(&self) -> Value {
        match self {
            Self::Open {
                name,
                id,
                root,
                requests,
                default_env,
                environments,
                ..
            } => json!({
                "name": name,
                "id": id,
                "root": root,
                "requests": requests,
                "default_environment": default_env,
                "environments": environments,
            }),
            Self::Broken { root, error } => json!({ "root": root, "error": error }),
        }
    }
}

async fn workspace_status(backend: &dyn Backend, root: PathBuf) -> WorkspaceStatus {
    match open_workspace(backend, &root).await {
        Ok(ws) => {
            let mut ids = Vec::new();
            collect_ids(&ws.tree, &mut ids);
            ids.sort_by(|a, b| a.segments().cmp(b.segments()));
            WorkspaceStatus::Open {
                name: ws.workspace.name,
                id: ws.workspace.id,
                root: PathBuf::from(ws.workspace.root),
                requests: ids.len(),
                default_env: ws.workspace.default_environment,
                environments: ws
                    .workspace
                    .environments
                    .into_iter()
                    .map(|e| e.key)
                    .collect(),
                first_request: ids.first().map(ToString::to_string),
            }
        }
        Err(e) => WorkspaceStatus::Broken {
            root,
            error: format!("{e:#}"),
        },
    }
}

fn collect_ids(nodes: &[dispatcher_core::TreeNode], out: &mut Vec<dispatcher_core::RequestId>) {
    for node in nodes {
        match node {
            dispatcher_core::TreeNode::Folder { children, .. } => collect_ids(children, out),
            dispatcher_core::TreeNode::Request { id, .. } => out.push(id.clone()),
        }
    }
}

/// Two or three commands that make sense from here.
fn suggestions(workspace: Option<&WorkspaceStatus>) -> Vec<(String, &'static str)> {
    match workspace {
        Some(WorkspaceStatus::Open { requests: 0, .. }) => vec![
            (
                "dispatch get localhost:3000/health".into(),
                "send a one-off request",
            ),
            (
                "dispatch get localhost:3000/health --save health".into(),
                "... and save it in this workspace",
            ),
            (
                "dispatch import curl 'curl ...'".into(),
                "import a cURL command",
            ),
        ],
        Some(WorkspaceStatus::Open { first_request, .. }) => vec![
            ("dispatch ls".into(), "list the saved requests"),
            (
                format!(
                    "dispatch run {}",
                    first_request.as_deref().unwrap_or("<id>")
                ),
                "send one (or a folder: `dispatch run .`)",
            ),
            (
                "dispatch get localhost:3000/health".into(),
                "send a one-off request",
            ),
        ],
        Some(WorkspaceStatus::Broken { .. }) => vec![
            (
                "dispatch get localhost:3000/health".into(),
                "one-off requests still work",
            ),
            ("dispatch --help".into(), "every command"),
        ],
        None => vec![
            (
                "dispatch get dispatche.rs/demo/api/users".into(),
                "send a one-off request to the public demo API (no setup needed)",
            ),
            (
                "dispatch init --example".into(),
                "create a sample workspace for the demo API, ready to run",
            ),
            (
                "dispatch init".into(),
                "create an empty workspace here to save requests",
            ),
        ],
    }
}
