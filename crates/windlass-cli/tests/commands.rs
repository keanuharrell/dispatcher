//! The standard commands (feature `clap`) on a bare test app: parsing,
//! the app's words in help texts, `--tools` checked against the product's
//! groups, and the embedded backend's client root.

#![cfg(feature = "clap")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use clap::{Args, Parser, Subcommand};
use futures::FutureExt;
use serde_json::{Value, json};
use windlass_cli::CliApp;
use windlass_cli::commands::{
    self, AppRuntime, DaemonCommand, GlobalArgs, McpCommand, StandardCommand,
};
use windlass_cli::mcp_config::{McpClient, Transport, snippet};
use windlass_core::Product;
use windlass_core::action::{
    ActionContext, ActionError, ActionSpec, ApprovalPolicy, Caller, Decision, Invocation, Registry,
    SideEffect,
};
use windlass_core::events::Event;
use windlass_mcp::{GroupSet, HiddenActions, McpProduct, ToolCatalog, ToolGroupDef};
use windlass_protocol::{AppIdentity, Backend};

enum TestApp {}

impl Product for TestApp {
    type Event = Event;
    windlass_core::cli_product_texts!(program: "test-app", env_prefix: "TESTAPP");
}

const IDENTITY: AppIdentity = AppIdentity::new("test-app", "Test App", "TESTAPP", "0.0.0");

static APP: LazyLock<CliApp> = LazyLock::new(|| CliApp::new(IDENTITY, "test-app", "0.0.0"));

struct AllowAll;

impl ApprovalPolicy for AllowAll {
    fn check(&self, _: &Caller, _: &ActionSpec, _: &Value) -> Decision {
        Decision::Allow
    }
}

struct Runtime;

impl AppRuntime for Runtime {
    type Product = TestApp;

    fn cli(&self) -> &CliApp {
        &APP
    }

    fn embedded_registry(&self, _root: Option<&Path>) -> anyhow::Result<Arc<Registry<TestApp>>> {
        let spec = ActionSpec {
            id: "test.root".parse().unwrap(),
            title: "Root".into(),
            description: "The client's root.".into(),
            side_effect: SideEffect::Read,
            long_running: false,
            input_schema: json!({ "type": "object" }),
            output_schema: json!({}),
        };
        let handler = |cx: ActionContext, _: Value| {
            let root = cx.client_root().map(|p| p.display().to_string());
            async move { Ok::<_, ActionError>(json!({ "root": root })) }.boxed()
        };
        let mut builder = Registry::<TestApp>::builder().policy(AllowAll);
        builder.register_dynamic(spec, Arc::new(handler))?;
        Ok(builder.build())
    }

    fn daemon_registry(&self) -> anyhow::Result<Arc<Registry<TestApp>>> {
        self.embedded_registry(None)
    }

    fn mcp_product(&self) -> Arc<McpProduct> {
        Arc::new(McpProduct {
            identity: IDENTITY,
            instructions: "Test.".into(),
            tools: ToolCatalog {
                groups: vec![
                    ToolGroupDef::new("core").ids(["test.root"]),
                    ToolGroupDef::new("extra"),
                ],
                fallback: 1,
                default: GroupSet::of(0),
                example: "core,extra".into(),
                hidden: HiddenActions::default(),
                hidden_arguments: Vec::new(),
                shape_by_reference: Vec::new(),
            },
            approval_hint: TestApp::APPROVAL_HINT.into(),
        })
    }

    fn mcp_http_addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 7999))
    }
}

/// An app's parser: its own global options (a struct also named
/// `GlobalArgs`) next to the kernel's, a domain command, and the standard
/// ones.
#[derive(Debug, Parser)]
#[command(name = "test-app")]
struct Cli {
    #[command(flatten)]
    global: app::GlobalArgs,
    #[command(subcommand)]
    command: Command,
}

mod app {
    use super::*;

    #[derive(Debug, Args)]
    pub struct GlobalArgs {
        #[arg(short, long, global = true)]
        pub workspace: Option<PathBuf>,
        #[command(flatten)]
        pub common: super::GlobalArgs,
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// A domain command.
    List,
    #[command(flatten)]
    Standard(StandardCommand),
}

fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
    use clap::FromArgMatches;
    let matches = commands::command::<Cli>(&Runtime).try_get_matches_from(args)?;
    Cli::from_arg_matches(&matches)
}

fn standard(args: &[&str]) -> StandardCommand {
    match parse(args).unwrap().command {
        Command::Standard(command) => command,
        Command::List => panic!("not a standard command"),
    }
}

#[test]
fn the_command_is_valid_and_speaks_the_apps_words() {
    let mut command = commands::command::<Cli>(&Runtime);
    command.clone().debug_assert();
    command.build();
    let top = command.render_long_help().to_string();
    assert!(top.contains("$TESTAPP_SOCKET"), "{top}");
    let mcp = command.find_subcommand_mut("mcp").unwrap();
    let help = mcp.render_long_help().to_string();
    assert!(help.contains("test-app mcp --tools all"), "{help}");
    assert!(
        help.contains("a comma-separated list of core, extra"),
        "{help}"
    );
    assert!(help.contains("Serve Test App to an MCP client"), "{help}");
    assert!(!help.contains("{program}"), "{help}");
}

#[test]
fn parses_the_standard_commands() {
    assert!(matches!(
        parse(&["test-app", "list"]).unwrap().command,
        Command::List
    ));
    let cli = parse(&["test-app", "--no-daemon", "-w", "/w", "call", "test.root"]).unwrap();
    assert!(cli.global.common.no_daemon);
    assert_eq!(cli.global.workspace.as_deref(), Some(Path::new("/w")));
    match standard(&[
        "test-app",
        "mcp",
        "config",
        "--client",
        "claude-code",
        "--tools",
        "all",
    ]) {
        StandardCommand::Mcp(args) => match args.command {
            Some(McpCommand::Config(config)) => {
                assert_eq!(config.client, McpClient::ClaudeCode);
                assert_eq!(config.tools.as_deref(), Some("all"));
            }
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
    let run = |args: &[&str]| match standard(args) {
        StandardCommand::Daemon(d) => match d.command {
            DaemonCommand::Run(run) => run.mcp_http,
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    };
    assert_eq!(run(&["test-app", "daemon", "run"]), None);
    assert_eq!(
        run(&["test-app", "daemon", "run", "--mcp-http"]),
        Some(None)
    );
    assert_eq!(
        run(&["test-app", "daemon", "run", "--mcp-http", "127.0.0.1:1"]),
        Some(Some("127.0.0.1:1".parse().unwrap()))
    );
    let error = parse(&["test-app", "mcp", "--tools", "nope"]).unwrap_err();
    assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
    assert!(parse(&["test-app", "completions", "zsh"]).is_ok());
}

#[tokio::test]
async fn the_embedded_backend_has_the_commands_root() {
    let backend = commands::embedded(&Runtime, Some(Path::new("/w/here"))).unwrap();
    let out = backend
        .invoke(Invocation::new("test.root", json!({}), APP.caller()))
        .await
        .unwrap();
    assert_eq!(out, json!({ "root": "/w/here" }));
}

#[test]
fn client_snippets_name_the_program() {
    let transport = Transport::stdio_with("test-app".to_owned(), Some("all".to_owned()));
    let claude = snippet(&APP, McpClient::ClaudeCode, &transport).text;
    assert!(claude.contains("test-app -- test-app mcp"), "{claude}");
    let codex = snippet(&APP, McpClient::Codex, &transport).text;
    assert!(codex.contains("[mcp_servers.test-app]"), "{codex}");
}
