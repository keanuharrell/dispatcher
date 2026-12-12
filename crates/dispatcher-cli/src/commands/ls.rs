//! `dispatch ls [FOLDER]`: the workspace's saved requests, the ids
//! `dispatch run` takes.

use std::path::PathBuf;

use anstream::println;
use anstyle::Style;
use clap::Args;
use dispatcher_core::{RequestId, TreeNode};
use serde_json::json;

use crate::cli::GlobalArgs;
use crate::commands::run::normalize;
use crate::commands::{block_on, open, open_workspace, stdout_is_tty, to_json, workspace_root};
use crate::exit::{Code, Exit};

#[derive(Debug, Args)]
#[command(after_help = "Examples:\n  \
    dispatch ls\n  \
    dispatch ls users\n  \
    dispatch ls --json")]
pub struct LsArgs {
    /// Only requests under this folder (`users`, `requests/users`).
    #[arg(value_name = "FOLDER")]
    pub folder: Option<String>,
    /// Print `{ workspace, requests: [{ id, method, name }] }`.
    #[arg(long)]
    pub json: bool,
    /// The workspace (or a directory inside it). Default: found by walking
    /// up from the current directory.
    #[arg(long, short, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
}

/// One saved request.
#[derive(Debug, Clone)]
struct Entry {
    id: RequestId,
    method: String,
    name: String,
}

pub fn run(global: &GlobalArgs, args: &LsArgs) -> anyhow::Result<Code> {
    block_on(global, run_async(global, args))
}

async fn run_async(global: &GlobalArgs, args: &LsArgs) -> anyhow::Result<Code> {
    let cwd = std::env::current_dir()?;
    let root = workspace_root(args.workspace.as_deref(), &cwd)?;
    let opened = open(global).await?;
    let ws = open_workspace(&*opened.backend, &root).await?;

    let mut entries = Vec::new();
    collect(&ws.tree, &mut entries);
    // The order `dispatch run` uses: path order, except where a folder.toml
    // orders a folder's children.
    let rank: std::collections::HashMap<&dispatcher_core::RequestId, usize> =
        dispatcher_core::run_order(&ws.tree, &ws.order)
            .into_iter()
            .enumerate()
            .map(|(i, (id, _))| (id, i))
            .collect();
    entries.sort_by_key(|e| rank.get(&e.id).copied().unwrap_or(usize::MAX));
    if let Some(folder) = &args.folder {
        let folder = normalize(folder);
        if !folder.is_empty() && folder != "." {
            let prefix = format!("{folder}/");
            entries.retain(|e| e.id.as_str().starts_with(&prefix));
            if entries.is_empty() {
                return Err(Exit::usage(format!(
                    "no requests under {folder:?}; `dispatch ls` lists them all"
                ))
                .into());
            }
        }
    }

    if args.json {
        let requests: Vec<_> = entries
            .iter()
            .map(|e| json!({ "id": e.id, "method": e.method, "name": e.name }))
            .collect();
        let doc = json!({ "workspace": ws.workspace.root, "requests": requests });
        println!("{}", to_json(&doc, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    if entries.is_empty() {
        println!(
            "no requests in {} yet: save one with `dispatch get URL --save NAME`, \
             import one with `dispatch import curl '...'`, or add requests/NAME.toml",
            ws.workspace.root
        );
        return Ok(Code::OK);
    }
    let dim = Style::new().dimmed();
    let mw = entries.iter().map(|e| e.method.len()).max().unwrap_or(0);
    let iw = entries
        .iter()
        .map(|e| e.id.as_str().len())
        .max()
        .unwrap_or(0);
    for e in &entries {
        println!(
            "{:<mw$}  {:<iw$}  {dim}{}{dim:#}",
            e.method,
            e.id.as_str(),
            e.name
        );
    }
    Ok(Code::OK)
}

fn collect(nodes: &[TreeNode], out: &mut Vec<Entry>) {
    for node in nodes {
        match node {
            TreeNode::Folder { children, .. } => collect(children, out),
            TreeNode::Request { id, name, method } => out.push(Entry {
                id: id.clone(),
                method: method.to_string(),
                name: name.clone(),
            }),
        }
    }
}
