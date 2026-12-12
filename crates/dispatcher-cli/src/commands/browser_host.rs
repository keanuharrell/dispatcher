//! `dispatch browser install|uninstall|native-host`: the native-messaging
//! host Chrome starts for the extension (ARCHITECTURE.md §8c, "Install").

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use clap::{Args, ValueEnum};
use dispatcher_browser::config::{add_extension_id, default_config_path};
use dispatcher_browser::install::{self, Browser, InstallOptions, Os, default_wrapper_path};
use dispatcher_browser::native_host::{self, NativeHostOptions};
use dispatcher_browser::wire::{EXTENSION_ID, extension_id_of};
use dispatcher_daemon::{LogTarget, init_logging};
use tracing::level_filters::LevelFilter;

use crate::cli::GlobalArgs;
use crate::daemon_spawn::{SpawnOptions, spawn_daemon};
use crate::exit::{Code, Exit};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BrowserArg {
    Chrome,
    Chromium,
    Brave,
    Edge,
}

impl From<BrowserArg> for Browser {
    fn from(b: BrowserArg) -> Self {
        match b {
            BrowserArg::Chrome => Browser::Chrome,
            BrowserArg::Chromium => Browser::Chromium,
            BrowserArg::Brave => Browser::Brave,
            BrowserArg::Edge => Browser::Edge,
        }
    }
}

#[derive(Debug, Args)]
pub struct InstallArgs {
    /// Install for this browser (repeatable). Default: every installed one
    /// (Chrome if none is found).
    #[arg(long = "browser", value_enum, value_name = "BROWSER")]
    pub browsers: Vec<BrowserArg>,
    /// Also allow and trust this extension id (repeatable): a fork or a
    /// build packed with another key. The published extension is always
    /// allowed.
    #[arg(long = "extension-id", value_name = "ID")]
    pub extension_ids: Vec<String>,
    /// Print what would be written instead of writing it.
    #[arg(long)]
    pub print: bool,
}

#[derive(Debug, Args)]
pub struct UninstallArgs {
    /// Remove only this browser's manifest (repeatable); default all.
    #[arg(long = "browser", value_enum, value_name = "BROWSER")]
    pub browsers: Vec<BrowserArg>,
}

#[derive(Debug, Args)]
pub struct NativeHostArgs {
    /// What Chrome passes: the extension's origin
    /// (`chrome-extension://<id>/`), and on some platforms more.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

fn os() -> anyhow::Result<Os> {
    Os::current().ok_or_else(|| {
        Exit::usage("the browser bridge supports macOS and Linux for now (Windows is planned)")
            .into()
    })
}

fn home() -> anyhow::Result<PathBuf> {
    dirs::home_dir().ok_or_else(|| Exit::usage("no home directory").into())
}

fn wrapper() -> anyhow::Result<PathBuf> {
    default_wrapper_path()
        .ok_or_else(|| Exit::usage("no data directory for the native host").into())
}

pub fn install(global: &GlobalArgs, args: &InstallArgs) -> anyhow::Result<Code> {
    let exe = std::env::current_exe().context("cannot find the dispatch executable")?;
    let exe = crate::stable_exe::stabilize(&exe.canonicalize().unwrap_or(exe));
    let options = InstallOptions {
        home: home()?,
        os: os()?,
        browsers: args.browsers.iter().map(|b| Browser::from(*b)).collect(),
        extension_ids: args.extension_ids.clone(),
        dispatch_exe: exe,
        daemon_socket: global.socket_path()?,
        wrapper: wrapper()?,
    };
    let plan = install::plan(&options).map_err(|e| Exit::usage(e.to_string()))?;
    if args.print {
        println!("# {}", plan.wrapper.display());
        print!("{}", plan.wrapper_script);
        for (browser, path) in &plan.manifests {
            println!("\n# {browser}: {}", path.display());
            print!("{}", plan.manifest);
        }
        return Ok(Code::OK);
    }
    install::install(&plan).map_err(|e| Exit::new(Code::FAILED, e.to_string()))?;
    // The daemon only trusts extension ids it knows.
    if !args.extension_ids.is_empty() {
        let config = default_config_path()
            .ok_or_else(|| Exit::usage("no config directory for browser.toml"))?;
        for id in &args.extension_ids {
            add_extension_id(&config, id).map_err(|e| Exit::usage(e.to_string()))?;
        }
    }
    println!("native host  {}", plan.wrapper.display());
    for (browser, path) in &plan.manifests {
        println!("{:<12} {}", browser.name(), path.display());
    }
    println!("allowed      {}", plan.allowed_origins.join(", "));
    eprintln!(
        "\nnext:\n  1. build the extension: cd extension && pnpm install && pnpm build\n  \
         2. load extension/dist in chrome://extensions (Developer mode, Load unpacked); its id is {EXTENSION_ID}\n  \
         3. keep the daemon running: dispatch daemon start\n  \
         4. dispatch browser status"
    );
    Ok(Code::OK)
}

pub fn uninstall(args: &UninstallArgs) -> anyhow::Result<Code> {
    let browsers: Vec<Browser> = args.browsers.iter().map(|b| Browser::from(*b)).collect();
    let removed = install::uninstall(&home()?, os()?, &browsers, &wrapper()?)
        .map_err(|e| Exit::new(Code::FAILED, e.to_string()))?;
    if removed.is_empty() {
        println!("nothing to remove");
    }
    for path in removed {
        println!("removed {}", path.display());
    }
    Ok(Code::OK)
}

/// Relays between Chrome (stdio) and the daemon's bridge socket until
/// Chrome closes the port. stdout is the native-messaging channel: logs go
/// to stderr only.
pub fn native_host(global: &GlobalArgs, args: &NativeHostArgs) -> anyhow::Result<Code> {
    let origin = args
        .args
        .iter()
        .find(|a| extension_id_of(a).is_some())
        .cloned()
        .ok_or_else(|| {
            Exit::usage(
                "this is the native-messaging host Chrome starts for the Dispatcher extension; \
                 install it with `dispatch browser install`",
            )
        })?;
    let _ = init_logging(global.log_level(LevelFilter::WARN), LogTarget::Stderr);
    let socket = global.socket_path()?;
    let bridge_socket = dispatcher_browser::bridge_socket_path(&socket);
    let verbose = global.verbose;
    let start_daemon: native_host::StartDaemon = Box::new(move || {
        let socket = socket.clone();
        Box::pin(async move {
            let options = SpawnOptions {
                verbose,
                ..SpawnOptions::default()
            };
            spawn_daemon(&socket, &options)
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the tokio runtime")?;
    let result = runtime.block_on(native_host::run(
        tokio::io::stdin(),
        tokio::io::stdout(),
        NativeHostOptions {
            bridge_socket,
            origin,
            retry: Duration::from_secs(2),
            start_daemon: Some(start_daemon),
        },
    ));
    // stdin's reader thread may still be blocked; don't wait for it.
    runtime.shutdown_timeout(Duration::from_millis(100));
    result.context("native messaging")?;
    Ok(Code::OK)
}
