//! `dispatch init [DIR] [--name NAME] [--example]`: create a workspace with
//! `workspace.create`, or the demo workspace (`examples/demo-workspace/`,
//! embedded in the binary) through `dispatcher_host::example`.

use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::Args;
use dispatcher_core::action::{ActionError, ErrorCode};
use dispatcher_core::actions::OpenWorkspaceOutput;
use dispatcher_core::workspace::MANIFEST_FILE;
use dispatcher_core::{TreeNode, find_root};
use dispatcher_host::example::create_demo_workspace;
use serde_json::json;

use crate::cli::GlobalArgs;
use crate::commands::{block_on, caller, invoke, open};
use crate::exit::{Code, Exit};

/// Where `--example` goes without a DIR.
const EXAMPLE_DIR: &str = "dispatcher-demo";

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Where to create it (created if missing). Default: the current
    /// directory, or ./dispatcher-demo with --example.
    #[arg(value_name = "DIR")]
    pub dir: Option<PathBuf>,
    /// The workspace name. Default: the directory name (with --example, the
    /// example's name).
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// Create the sample workspace for the public demo API
    /// (https://dispatche.rs/demo/api): environments, variables and requests
    /// to run right away.
    #[arg(long)]
    pub example: bool,
}

pub fn run(global: &GlobalArgs, args: &InitArgs) -> anyhow::Result<Code> {
    block_on(global, init(global, args))
}

async fn init(global: &GlobalArgs, args: &InitArgs) -> anyhow::Result<Code> {
    let cwd = std::env::current_dir()?;
    let dir = match (&args.dir, args.example) {
        (Some(dir), _) => cwd.join(dir),
        (None, true) => cwd.join(EXAMPLE_DIR),
        (None, false) => cwd.clone(),
    };
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let dir = std::fs::canonicalize(&dir)?;
    if dir.join(MANIFEST_FILE).exists() {
        return Err(already(&dir).into());
    }
    if let Some(parent) = dir.parent().and_then(find_root) {
        tracing::warn!(parent = %parent.display(), "creating a workspace inside another one");
    }

    let backend = open(global).await?.backend;
    let created = if args.example {
        create_demo_workspace(&*backend, caller(), &dir, args.name.as_deref()).await
    } else {
        let mut input = json!({ "path": dir });
        if let Some(name) = &args.name {
            input["name"] = json!(name);
        }
        invoke(&*backend, "workspace.create", input)
            .await
            .and_then(|output| {
                serde_json::from_value::<OpenWorkspaceOutput>(output).map_err(|e| {
                    ActionError::internal(format!("unexpected workspace.create output: {e}"))
                })
            })
    };
    let created = match created {
        Ok(created) => created,
        Err(e) if e.code == ErrorCode::Conflict => return Err(already(&dir).into()),
        Err(e) => {
            return Err(Exit::usage(format!(
                "cannot create a workspace in {}: {e}",
                dir.display()
            ))
            .into());
        }
    };

    let shown = dir
        .strip_prefix(&cwd)
        .ok()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.display().to_string());
    if args.example {
        print_example(&created, &dir, shown.as_deref());
    } else {
        print_empty(&created.workspace.name, &dir, shown.as_deref());
    }
    Ok(Code::OK)
}

fn already(dir: &Path) -> Exit {
    Exit::usage(format!(
        "{} is already a Dispatcher workspace (it has a {MANIFEST_FILE})",
        dir.display()
    ))
}

fn print_empty(name: &str, dir: &Path, shown: Option<&str>) {
    println!("Created workspace {name:?} in {}", dir.display());
    println!(
        "  dispatcher.toml        workspace manifest (commit it)\n  \
         environments/dev.toml  the default environment: variables and secret names\n  \
         requests/              one .toml file per request"
    );
    println!("\nNext steps:");
    if let Some(rel) = shown {
        println!("  cd {rel}");
    }
    println!(
        "  cat > requests/hello.toml <<'EOF'\n  \
         name = \"Hello\"\n  \
         method = \"GET\"\n  \
         url = \"https://dispatche.rs/demo/api/health\"\n  \
         EOF\n  \
         dispatch run hello\n\n\
         Or start from a full example: dispatch init --example"
    );
}

fn print_example(created: &OpenWorkspaceOutput, dir: &Path, shown: Option<&str>) {
    println!(
        "Created the demo workspace {:?} in {} ({} requests)",
        created.workspace.name,
        dir.display(),
        count_requests(&created.tree)
    );
    println!(
        "  It targets the public demo API, https://dispatche.rs/demo/api (environment `demo`);\n  \
         `local` points at http://localhost:8787/demo/api. The demo credentials and token\n  \
         are variables in dispatcher.toml."
    );
    println!("\nNext steps:");
    if let Some(rel) = shown {
        println!("  cd {rel}");
    }
    println!(
        "  dispatch ls                     # the requests\n  \
         dispatch run users/list-users   # one request\n  \
         dispatch run .                  # all of them\n  \
         dispatch open .                 # in the desktop app"
    );
}

fn count_requests(nodes: &[TreeNode]) -> usize {
    nodes
        .iter()
        .map(|node| match node {
            TreeNode::Request { .. } => 1,
            TreeNode::Folder { children, .. } => count_requests(children),
        })
        .sum()
}
