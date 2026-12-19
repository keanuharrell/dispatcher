//! `dispatch secret set|list|rm`: a workspace's secrets, by name, from
//! inside it (ARCHITECTURE.md §5, Secrets; §8).
//!
//! The value is never an argument (it would land in shell history and in an
//! agent's transcript): `set` reads it from a hidden prompt on a terminal,
//! else from stdin. It is stored with `secret.set` (the OS keychain, keyed
//! by the workspace id and environment) and the name is declared in the
//! environment file with `environment.update`. `list` (`secret.list`) shows
//! names and where each value comes from, never values.

use std::io::{IsTerminal, Read};
use std::path::PathBuf;

use anyhow::Context;
use clap::{Args, Subcommand};
use dispatcher_core::actions::{EnvironmentSummary, ListSecretsOutput, WorkspaceSummary};
use dispatcher_protocol::Backend;
use serde_json::json;
use zeroize::Zeroizing;

use crate::cli::GlobalArgs;
use crate::commands::{
    block_on, code_for, invoke, open, open_workspace, stdout_is_tty, to_json, workspace_root,
};
use crate::exit::{Code, Exit};

pub const SECRET_ABOUT: &str = "\
Store API tokens and passwords once, use them as {{name}}.

A secret's value lives in your OS keychain (or, in CI, in an environment
variable DISPATCHER_SECRET_<NAME>); request and environment files only
name it, so they are safe to commit, and nothing an agent reads (files,
command lines, outputs) contains it:

  dispatch secret set token            # prompts for the value (hidden)
  dispatch get :3000/me -H 'Authorization: Bearer {{token}}'

Secrets belong to an environment (environments/<env>.toml): --env, else
the workspace's default environment. DISPATCHER_SECRET_<NAME> in your
shell is used when the keychain has no value, with or without a daemon.";

#[derive(Debug, Args)]
pub struct SecretArgs {
    #[command(subcommand)]
    pub command: SecretCommand,
}

#[derive(Debug, Subcommand)]
pub enum SecretCommand {
    /// Store a secret's value (prompted, or read from stdin) and declare it.
    #[command(after_help = "Examples:\n  \
        dispatch secret set token\n  \
        dispatch secret set token --env prod\n  \
        pbpaste | dispatch secret set token\n  \
        op read op://dev/api/token | dispatch secret set token")]
    Set(SetArgs),
    /// List declared secrets and where each value comes from (never values).
    #[command(
        visible_alias = "ls",
        after_help = "Examples:\n  \
        dispatch secret list\n  \
        dispatch secret list --env prod --json"
    )]
    List(ListArgs),
    /// Remove a secret's value (and with --undeclare, its declaration).
    #[command(
        visible_alias = "delete",
        after_help = "Examples:\n  \
        dispatch secret rm token\n  \
        dispatch secret rm token --env prod --undeclare"
    )]
    Rm(RmArgs),
}

/// Flags every `secret` subcommand takes.
#[derive(Debug, Clone, Args)]
pub struct Target {
    /// The environment. Default: the workspace's default environment (or
    /// its only one).
    #[arg(short, long, value_name = "ENV")]
    pub env: Option<String>,
    /// The workspace (or a directory inside it). Default: found by walking
    /// up from the current directory.
    #[arg(short, long, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct SetArgs {
    /// The secret's name, as used in {{NAME}}.
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Not accepted: a value on the command line ends up in shell history.
    #[arg(value_name = "VALUE", hide = true)]
    pub value: Option<String>,
    /// What the secret is for (written to the environment file).
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,
    #[command(flatten)]
    pub target: Target,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Print secret.list's JSON output.
    #[arg(long)]
    pub json: bool,
    /// The environment. Default: every environment.
    #[arg(short, long, value_name = "ENV")]
    pub env: Option<String>,
    /// The workspace (or a directory inside it).
    #[arg(short, long, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct RmArgs {
    /// The secret's name.
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Also remove the declaration from the environment file.
    #[arg(long)]
    pub undeclare: bool,
    #[command(flatten)]
    pub target: Target,
}

pub fn run(global: &GlobalArgs, args: &SecretArgs) -> anyhow::Result<Code> {
    if let SecretCommand::Set(set) = &args.command
        && set.value.is_some()
    {
        return Err(Exit::usage(format!(
            "don't pass the value as an argument: it would stay in your shell history. Run \
             `dispatch secret set {}` and paste it at the (hidden) prompt, or pipe it in: \
             `pbpaste | dispatch secret set {}`",
            set.name, set.name
        ))
        .into());
    }
    block_on(global, run_async(global, args))
}

async fn run_async(global: &GlobalArgs, args: &SecretArgs) -> anyhow::Result<Code> {
    let cwd = std::env::current_dir()?;
    let dir = match &args.command {
        SecretCommand::Set(a) => a.target.workspace.as_deref(),
        SecretCommand::List(a) => a.workspace.as_deref(),
        SecretCommand::Rm(a) => a.target.workspace.as_deref(),
    };
    let root = workspace_root(dir, &cwd)?;
    if let SecretCommand::Set(set) = &args.command {
        check_name(&set.name)?;
    }
    let backend = open(global).await?.backend;
    let workspace = open_workspace(&*backend, &root).await?.workspace;
    match &args.command {
        SecretCommand::Set(set) => set_secret(&*backend, &workspace, set).await,
        SecretCommand::List(list) => list_secrets(&*backend, &workspace, list).await,
        SecretCommand::Rm(rm) => remove_secret(&*backend, &workspace, rm).await,
    }
}

/// Names follow the interpolation grammar, so `{{name}}` can use them.
fn check_name(name: &str) -> anyhow::Result<()> {
    let mut chars = name.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if valid {
        return Ok(());
    }
    // `token=VALUE`: never echo the value.
    if let Some((before, _)) = name.split_once('=') {
        return Err(Exit::usage(format!(
            "don't put the value on the command line (it would stay in your shell history): \
             run `dispatch secret set {before}` and paste it at the hidden prompt, or pipe it in"
        ))
        .into());
    }
    Err(Exit::usage(format!(
        "{name:?} can't be a secret name: use letters, digits, `_`, `.` and `-`, starting \
         with a letter or `_` (it is used as {{{{{name}}}}})"
    ))
    .into())
}

/// The environment a command targets, and whether it must be created
/// (`--env` naming a new one in a workspace that has none yet).
fn environment<'a>(
    workspace: &'a WorkspaceSummary,
    env: Option<&str>,
) -> anyhow::Result<(String, Option<&'a EnvironmentSummary>)> {
    let envs = &workspace.environments;
    let available = || {
        envs.iter()
            .map(|e| e.key.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let key = match env {
        Some(env) => env.to_owned(),
        None => match (&workspace.default_environment, envs.as_slice()) {
            (Some(default), _) => default.clone(),
            (None, [only]) => only.key.clone(),
            (None, []) => {
                return Err(Exit::usage(
                    "this workspace has no environments yet; pick a name and it is created: \
                     `dispatch secret set NAME --env dev`",
                )
                .into());
            }
            (None, _) => {
                return Err(Exit::usage(format!(
                    "which environment? Pass --env (available: {}), or set \
                     default_environment in dispatcher.toml",
                    available()
                ))
                .into());
            }
        },
    };
    let found = envs.iter().find(|e| e.key == key);
    if found.is_none() && !envs.is_empty() {
        return Err(Exit::usage(format!(
            "unknown environment {key:?}; available: {}",
            available()
        ))
        .into());
    }
    Ok((key, found))
}

/// The value: a hidden prompt on a terminal, else stdin (one value, the
/// trailing newline dropped). Its buffers are zeroed when dropped (the copy
/// in the `secret.set` request is not).
fn read_value(name: &str, env: &str) -> anyhow::Result<Zeroizing<String>> {
    let raw = Zeroizing::new(if std::io::stdin().is_terminal() {
        rpassword::prompt_password(format!("Value for {name} ({env}, input hidden): "))
            .context("cannot read the value from the terminal")?
    } else {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .context("cannot read the value from stdin")?;
        text
    });
    let value = Zeroizing::new(raw.trim_end_matches(['\r', '\n']).to_owned());
    if value.trim().is_empty() {
        return Err(Exit::usage(format!(
            "no value given for {name}: type it at the prompt, or pipe it in \
             (`pbpaste | dispatch secret set {name}`)"
        ))
        .into());
    }
    Ok(value)
}

async fn set_secret(
    backend: &dyn Backend,
    workspace: &WorkspaceSummary,
    args: &SetArgs,
) -> anyhow::Result<Code> {
    let (env, summary) = environment(workspace, args.target.env.as_deref())?;
    let declared = summary.is_some_and(|e| e.secrets.contains(&args.name));
    if summary.is_some_and(|e| e.vars.contains(&args.name)) {
        eprintln!(
            "note: {env} also has a plain var {:?}; the secret takes precedence over it",
            args.name
        );
    }
    let value = read_value(&args.name, &env)?;
    let input = json!({
        "workspace_id": workspace.id,
        "environment": env,
        "name": args.name,
        "value": value.as_str(),
    });
    drop(value);
    if let Err(e) = invoke(backend, "secret.set", input).await {
        let hint = match e.code {
            dispatcher_core::action::ErrorCode::Unsupported => no_keychain_hint(&args.name),
            _ => String::new(),
        };
        return Err(Exit::new(
            unsupported_is_usage(e.code),
            format!("cannot store {}: {}{hint}", args.name, e.message),
        )
        .into());
    }
    if !declared || args.description.is_some() {
        let mut declaration = json!({});
        if let Some(description) = &args.description {
            declaration["description"] = json!(description);
        }
        invoke(
            backend,
            "environment.update",
            json!({
                "workspace": workspace.id,
                "env": env,
                "create": summary.is_none(),
                "secrets": { args.name.clone(): declaration },
            }),
        )
        .await
        .map_err(|e| {
            Exit::new(
                code_for(e.code),
                format!(
                    "stored {}, but cannot declare it in environments/{env}.toml: {}",
                    args.name, e.message
                ),
            )
        })?;
    }
    let declared_note = if declared {
        String::new()
    } else {
        format!(", declared in environments/{env}.toml")
    };
    eprintln!("stored secret {} for {env}{declared_note}", args.name);
    eprintln!(
        "use it as {{{{{}}}}}, e.g. -H 'Authorization: Bearer {{{{{}}}}}'",
        args.name, args.name
    );
    Ok(Code::OK)
}

/// What to do when no OS keychain can store `name`: the variable to set
/// instead, and on Linux what provides a keychain. `-v` logs why the
/// keychain could not be opened.
fn no_keychain_hint(name: &str) -> String {
    let fix = if cfg!(target_os = "linux") {
        ", or start a Secret Service (such as gnome-keyring) to save secrets"
    } else {
        ""
    };
    format!(
        ". No OS keychain is available here, so secrets come from environment variables: \
         set {} instead{fix} (`-v` shows why the keychain could not be opened)",
        dispatcher_core::EnvSecretStore::var_name(name)
    )
}

/// A missing keychain is a setup problem, not a failed operation (exit 2).
fn unsupported_is_usage(code: dispatcher_core::action::ErrorCode) -> Code {
    match code {
        dispatcher_core::action::ErrorCode::Unsupported => Code::USAGE,
        other => code_for(other),
    }
}

async fn list_secrets(
    backend: &dyn Backend,
    workspace: &WorkspaceSummary,
    args: &ListArgs,
) -> anyhow::Result<Code> {
    let mut input = json!({ "workspace": workspace.id });
    if let Some(env) = &args.env {
        input["env"] = json!(env);
    }
    let output = invoke(backend, "secret.list", input)
        .await
        .map_err(|e| Exit::new(code_for(e.code), e.message))?;
    if args.json {
        println!("{}", to_json(&output, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    let list: ListSecretsOutput =
        serde_json::from_value(output).context("unexpected secret.list output")?;
    for warning in &list.warnings {
        eprintln!("warning: {warning}");
    }
    if list.secrets.is_empty() {
        eprintln!(
            "no secrets declared{}. Store one with `dispatch secret set NAME` and use it as {{{{NAME}}}}",
            args.env
                .as_deref()
                .map_or_else(String::new, |e| format!(" in {e}"))
        );
        return Ok(Code::OK);
    }
    let env_w = list.secrets.iter().map(|s| s.env.len()).max().unwrap_or(3);
    let name_w = list.secrets.iter().map(|s| s.name.len()).max().unwrap_or(4);
    let multiple_envs = workspace.environments.len() > 1;
    for s in &list.secrets {
        let source = match s.source.as_deref() {
            Some("environment variable") => format!("env {}", s.variable),
            Some(source) => source.to_owned(),
            None => {
                let env_flag = if multiple_envs {
                    format!(" --env {}", s.env)
                } else {
                    String::new()
                };
                format!("not set (dispatch secret set {}{env_flag})", s.name)
            }
        };
        println!("{:<env_w$}  {:<name_w$}  {source}", s.env, s.name);
    }
    Ok(Code::OK)
}

async fn remove_secret(
    backend: &dyn Backend,
    workspace: &WorkspaceSummary,
    args: &RmArgs,
) -> anyhow::Result<Code> {
    let (env, summary) = environment(workspace, args.target.env.as_deref())?;
    let Some(summary) = summary else {
        return Err(Exit::usage(format!("unknown environment {env:?}")).into());
    };
    let declared = summary.secrets.contains(&args.name);
    if !declared && !args.undeclare {
        eprintln!("note: {env} doesn't declare {}", args.name);
    }
    invoke(
        backend,
        "secret.delete",
        json!({ "workspace_id": workspace.id, "environment": env, "name": args.name }),
    )
    .await
    .map_err(|e| {
        let hint = match e.code {
            dispatcher_core::action::ErrorCode::Unsupported => no_keychain_hint(&args.name),
            _ => String::new(),
        };
        Exit::new(
            unsupported_is_usage(e.code),
            format!("cannot remove {}: {}{hint}", args.name, e.message),
        )
    })?;
    if args.undeclare && declared {
        invoke(
            backend,
            "environment.update",
            json!({ "workspace": workspace.id, "env": env, "secrets": { args.name.clone(): null } }),
        )
        .await
        .map_err(|e| Exit::new(code_for(e.code), e.message))?;
        eprintln!(
            "removed secret {} from {env} and from environments/{env}.toml",
            args.name
        );
    } else {
        eprintln!("removed the value of {} for {env}", args.name);
        if declared {
            eprintln!(
                "it is still declared in environments/{env}.toml: set a new value with \
                 `dispatch secret set {}`, or pass --undeclare to drop it",
                args.name
            );
        }
    }
    Ok(Code::OK)
}
