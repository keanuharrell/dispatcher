//! `dispatch init [DIR] [--name NAME]`: create a workspace.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::Args;
use dispatcher_core::{FsStore, Workspace, WorkspaceError, find_root};

use crate::exit::{Code, Exit};

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Where to create it (created if missing). Default: the current
    /// directory.
    #[arg(value_name = "DIR")]
    pub dir: Option<PathBuf>,
    /// The workspace name. Default: the directory name.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
}

pub fn run(args: &InitArgs) -> anyhow::Result<Code> {
    let cwd = std::env::current_dir()?;
    let dir = args
        .dir
        .as_ref()
        .map_or_else(|| cwd.clone(), |d| cwd.join(d));
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let dir = std::fs::canonicalize(&dir)?;
    if let Some(parent) = dir.parent().and_then(find_root) {
        tracing::warn!(parent = %parent.display(), "creating a workspace inside another one");
    }
    let name = args.name.clone().unwrap_or_else(|| {
        dir.file_name()
            .map_or_else(|| "My API".to_owned(), |n| n.to_string_lossy().into_owned())
    });
    match Workspace::init(Arc::new(FsStore::new(&dir)), &name) {
        Ok(_) => {}
        Err(WorkspaceError::AlreadyInitialized) => {
            return Err(Exit::usage(format!(
                "{} is already a Dispatcher workspace (it has a dispatcher.toml)",
                dir.display()
            ))
            .into());
        }
        Err(e) => {
            return Err(Exit::usage(format!(
                "cannot create a workspace in {}: {e}",
                dir.display()
            ))
            .into());
        }
    }

    let shown = dir
        .strip_prefix(&cwd)
        .ok()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.display().to_string());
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
         url = \"https://httpbin.org/get\"\n  \
         EOF\n  \
         dispatch run hello"
    );
    Ok(Code::OK)
}
