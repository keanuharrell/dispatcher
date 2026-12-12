//! `dispatch open [WORKSPACE]`: launch the desktop app.
//!
//! `$DISPATCHER_APP` (a path to the app binary) wins; then, on macOS,
//! `open -a Dispatcher`; then a `dispatcher-app` binary next to this one
//! (a tarball install or `cargo build`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Context;
use clap::Args;
use dispatcher_core::find_root;

use crate::exit::{Code, Exit};

/// A path to the desktop app's binary, used instead of looking for it.
pub const APP_ENV: &str = "DISPATCHER_APP";

#[derive(Debug, Args)]
#[command(after_help = "Examples:\n  dispatch open\n  dispatch open ~/code/my-api")]
pub struct OpenArgs {
    /// The workspace to open (or a directory inside it). Default: the one
    /// around the current directory, else the app's last one.
    #[arg(value_name = "WORKSPACE")]
    pub workspace: Option<PathBuf>,
}

pub fn run(args: &OpenArgs) -> anyhow::Result<Code> {
    let cwd = std::env::current_dir()?;
    let workspace = match &args.workspace {
        Some(dir) => {
            let dir = cwd.join(dir);
            if !dir.exists() {
                return Err(Exit::usage(format!("{} does not exist", dir.display())).into());
            }
            Some(find_root(&dir).unwrap_or(dir))
        }
        // A coding agent doesn't get to pick the workspace (even
        // implicitly, by its working directory): the app opens its last.
        None if crate::agent_caller::detected().is_some() => None,
        None => find_root(&cwd),
    };

    if let Some(app) = std::env::var_os(APP_ENV).filter(|v| !v.is_empty()) {
        let app = PathBuf::from(app);
        if !app.is_file() {
            return Err(not_installed(&format!(
                "${APP_ENV} is {}, which is not a file",
                app.display()
            ))
            .into());
        }
        return spawn(&app, workspace.as_deref());
    }
    if cfg!(target_os = "macos") {
        let mut open = Command::new("open");
        open.args(["-a", "Dispatcher"]);
        if let Some(ws) = &workspace {
            open.arg("--args").arg(ws);
        }
        let status = open.stdout(Stdio::null()).stderr(Stdio::null()).status();
        if status.is_ok_and(|s| s.success()) {
            println!("opened Dispatcher{}", shown(workspace.as_deref()));
            return Ok(Code::OK);
        }
    }
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("dispatcher-app")));
    match sibling {
        Some(app) if app.is_file() => spawn(&app, workspace.as_deref()),
        _ => Err(not_installed("no Dispatcher app found").into()),
    }
}

fn shown(workspace: Option<&Path>) -> String {
    workspace.map_or_else(String::new, |ws| format!(" on {}", ws.display()))
}

/// Starts the app detached from this terminal and returns at once.
fn spawn(app: &Path, workspace: Option<&Path>) -> anyhow::Result<Code> {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(app);
    if let Some(ws) = workspace {
        command.arg(ws);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .with_context(|| format!("cannot start {}", app.display()))?;
    println!("opened {}{}", app.display(), shown(workspace));
    Ok(Code::OK)
}

fn not_installed(why: &str) -> Exit {
    Exit::new(
        Code::FAILED,
        format!(
            "cannot open the desktop app: {why}. Install Dispatcher.app (https://dispatche.rs), \
             put dispatcher-app next to dispatch, or set ${APP_ENV}. \
             Everything else works without it: `dispatch --help`"
        ),
    )
}
