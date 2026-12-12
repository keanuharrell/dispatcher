//! `dispatch import curl|har|http`: turn a cURL command, a HAR file or an
//! `.http` file into saved requests (`request.from_curl`, `import.har`,
//! `import.http`; `--dry-run` previews with `import.curl` or the others'
//! `dry_run`).

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Args, Subcommand, ValueEnum};
use dispatcher_core::action::{ActionError, ErrorCode};
use dispatcher_core::convert::shell::quote;
use serde_json::{Map, Value, json};

use crate::cli::GlobalArgs;
use crate::commands::{
    block_on, code_for, invoke, open, open_workspace, stdout_is_tty, to_json, workspace_root,
};
use crate::exit::{Code, Exit};

const CREDENTIALS_HELP: &str = "\
Credentials (Authorization, Cookie, API-key headers and parameters) are not
written to request files by default: each value becomes a {{variable}}
(`Bearer {{token}}`, `{{cookie}}`) and the variables are listed. Use
--secret-env ENV to also store the values in the keychain as that
environment's secrets, --credentials drop to remove them, or
--credentials keep to write them verbatim.";

#[derive(Debug, Args)]
pub struct ImportArgs {
    #[command(subcommand)]
    pub command: ImportCommand,
}

#[derive(Debug, Subcommand)]
pub enum ImportCommand {
    /// Save a cURL command (e.g. a browser's "Copy as cURL") as a request.
    Curl(CurlArgs),
    /// Create one request per entry of a HAR file.
    Har(HarArgs),
    /// Create one request per request in an .http file (JetBrains HTTP
    /// Client, VS Code REST Client).
    Http(HttpArgs),
}

/// What to do with credentials found in an import.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum Credentials {
    /// Replace each value with a {{variable}}.
    #[default]
    Variable,
    /// Remove them.
    Drop,
    /// Write them verbatim.
    Keep,
}

impl Credentials {
    fn as_str(self) -> &'static str {
        match self {
            Self::Variable => "variable",
            Self::Drop => "drop",
            Self::Keep => "keep",
        }
    }
}

/// Options both imports share.
#[derive(Debug, Args)]
pub struct CommonArgs {
    /// What to do with credentials.
    #[arg(long, value_enum, default_value_t = Credentials::Variable)]
    pub credentials: Credentials,
    /// Store credential values as secrets of this environment (keychain) and
    /// declare them in its file.
    #[arg(long, value_name = "ENV")]
    pub secret_env: Option<String>,
    /// Show what would be imported without writing anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Print the action's JSON output.
    #[arg(long)]
    pub json: bool,
    /// The workspace (or a directory inside it). Default: found by walking
    /// up from the current directory.
    #[arg(long, short, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
}

#[derive(Debug, Args)]
#[command(after_long_help = CREDENTIALS_HELP)]
pub struct CurlArgs {
    /// Folder under requests/ for the new request.
    #[arg(long, short, value_name = "FOLDER")]
    pub folder: Option<String>,
    /// Display name. Default: the method and path, e.g. "POST /users".
    #[arg(long, short, value_name = "NAME")]
    pub name: Option<String>,
    #[command(flatten)]
    pub common: CommonArgs,
    /// The command: one quoted argument, the words after `--`
    /// (`dispatch import curl -- curl -X POST ...`), or `-`/nothing to read
    /// it from stdin (e.g. `pbpaste | dispatch import curl`).
    #[arg(
        value_name = "COMMAND",
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    pub command: Vec<String>,
}

#[derive(Debug, Args)]
#[command(after_long_help = CREDENTIALS_HELP)]
pub struct HarArgs {
    /// The .har file, or `-` for stdin.
    #[arg(value_name = "FILE")]
    pub file: PathBuf,
    /// Folder under requests/ for the new requests.
    #[arg(long, short, value_name = "FOLDER", default_value = "imported")]
    pub folder: String,
    /// Only this host (subdomains match too). Repeatable.
    #[arg(long = "host", value_name = "HOST")]
    pub hosts: Vec<String>,
    /// Only this method. Repeatable.
    #[arg(long = "method", value_name = "METHOD")]
    pub methods: Vec<String>,
    /// Only entries whose response content type contains this (e.g. `json`).
    /// Repeatable.
    #[arg(long = "content-type", value_name = "TYPE")]
    pub content_types: Vec<String>,
    /// Also import scripts, styles, images, fonts and media.
    #[arg(long)]
    pub include_static: bool,
    /// Also import exact repeats of an earlier entry.
    #[arg(long)]
    pub keep_duplicates: bool,
    /// Create at most N requests (default 200).
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Args)]
#[command(after_long_help = HTTP_HELP)]
pub struct HttpArgs {
    /// The .http file, or `-` for stdin.
    #[arg(value_name = "FILE")]
    pub file: PathBuf,
    /// Folder under requests/ for the new requests. Default: the top level.
    #[arg(long, short, value_name = "FOLDER")]
    pub folder: Option<String>,
    #[command(flatten)]
    pub common: CommonArgs,
}

const HTTP_HELP: &str = "\
Requests are separated by `###` lines and named by `### Name` or
`# @name`. {{variables}} are kept as written. File variables
(`@host = ...`), scripts and response handlers (`> {% %}`), file bodies
(`< ./file`) and output redirects (`>> file`) are not imported: each is
reported with its line number. Define file variables in an environment,
or pass them with `dispatch run ... --var NAME=VALUE`.

Credentials (Authorization, Cookie, API-key headers and parameters) are not
written to request files by default: each value becomes a {{variable}}.
Use --secret-env ENV to also store the values in the keychain as that
environment's secrets, --credentials drop to remove them, or
--credentials keep to write them verbatim.";

pub fn run(global: &GlobalArgs, args: &ImportArgs) -> anyhow::Result<Code> {
    block_on(global, import(global, args))
}

/// An action error: JSON on stderr with --json, else an `error:` line.
/// A missing keychain (`--secret-env` with no writable store) is a setup
/// problem: exit 2.
fn fail(error: &ActionError, json: bool) -> anyhow::Result<Code> {
    if json {
        eprintln!("{}", to_json(error, std::io::stderr().is_terminal())?);
    } else {
        eprintln!("error: {}", error.message);
    }
    Ok(match error.code {
        ErrorCode::Unsupported => Code::USAGE,
        code => code_for(code),
    })
}

fn read_stdin(what: &str) -> anyhow::Result<String> {
    if std::io::stdin().is_terminal() {
        eprintln!("Paste the {what}, then press Ctrl-D:");
    }
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .context("cannot read stdin")?;
    Ok(text)
}

/// The command text: stdin, one argument as is, or several words re-quoted.
fn command_text(words: &[String]) -> anyhow::Result<String> {
    match words {
        [] => read_stdin("cURL command"),
        [one] if one == "-" => read_stdin("cURL command"),
        [one] => Ok(one.clone()),
        // `import curl 'curl URL' --json`: the trailing words are our
        // options, misplaced (everything after COMMAND belongs to it).
        [first, rest @ ..]
            if first.trim().contains(char::is_whitespace)
                && rest.iter().any(|w| w.starts_with('-')) =>
        {
            let options = rest.join(" ");
            Err(Exit::usage(format!(
                "`{options}` after the quoted command would become part of it: put options \
                 first, e.g. `dispatch import curl {options} 'curl ...'`"
            ))
            .into())
        }
        many => Ok(many.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ")),
    }
}

fn read_file(file: &Path, what: &str) -> anyhow::Result<String> {
    if file == Path::new("-") {
        return read_stdin(what);
    }
    std::fs::read_to_string(file)
        .map_err(|e| Exit::usage(format!("cannot read {}: {e}", file.display())).into())
}

async fn import(global: &GlobalArgs, args: &ImportArgs) -> anyhow::Result<Code> {
    let common = match &args.command {
        ImportCommand::Curl(curl) => &curl.common,
        ImportCommand::Har(har) => &har.common,
        ImportCommand::Http(http) => &http.common,
    };
    // Read the input before connecting, so a bad file fails fast.
    let input_text = match &args.command {
        ImportCommand::Curl(curl) => command_text(&curl.command)?,
        ImportCommand::Har(har) => read_file(&har.file, "HAR JSON")?,
        ImportCommand::Http(http) => read_file(&http.file, ".http text")?,
    };
    if input_text.trim().is_empty() {
        return Err(Exit::usage("nothing to import: the input is empty").into());
    }
    let backend = open(global).await?.backend;
    let preview_curl = matches!(args.command, ImportCommand::Curl(_)) && common.dry_run;
    let workspace = if preview_curl {
        None
    } else {
        let cwd = std::env::current_dir()?;
        let root = workspace_root(common.workspace.as_deref(), &cwd)?;
        Some(open_workspace(&*backend, &root).await?.workspace.id)
    };

    let mut input = Map::new();
    if let Some(workspace) = workspace {
        input.insert("workspace".into(), json!(workspace));
    }
    input.insert("credentials".into(), json!(common.credentials.as_str()));
    if let Some(env) = &common.secret_env
        && !preview_curl
    {
        input.insert("secret_env".into(), json!(env));
    }
    let action = match &args.command {
        ImportCommand::Curl(curl) => {
            input.insert("command".into(), json!(input_text));
            if let Some(name) = &curl.name {
                input.insert("name".into(), json!(name));
            }
            if preview_curl {
                "import.curl"
            } else {
                if let Some(folder) = &curl.folder {
                    input.insert("folder".into(), json!(folder));
                }
                "request.from_curl"
            }
        }
        ImportCommand::Har(har) => {
            input.insert("content".into(), json!(input_text));
            input.insert("folder".into(), json!(har.folder));
            input.insert("hosts".into(), json!(har.hosts));
            input.insert("methods".into(), json!(har.methods));
            input.insert("content_types".into(), json!(har.content_types));
            input.insert("include_static".into(), json!(har.include_static));
            input.insert("keep_duplicates".into(), json!(har.keep_duplicates));
            if let Some(limit) = har.limit {
                input.insert("limit".into(), json!(limit));
            }
            input.insert("dry_run".into(), json!(common.dry_run));
            "import.har"
        }
        ImportCommand::Http(http) => {
            input.insert("content".into(), json!(input_text));
            if let Some(folder) = &http.folder {
                input.insert("folder".into(), json!(folder));
            }
            input.insert("dry_run".into(), json!(common.dry_run));
            "import.http"
        }
    };
    let output = match invoke(&*backend, action, Value::Object(input)).await {
        Ok(output) => output,
        Err(e) => return fail(&e, common.json),
    };
    if common.json {
        println!("{}", to_json(&output, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    print_warnings(&output);
    match action {
        "import.curl" => println!("{}", to_json(&output["request"], true)?),
        "request.from_curl" => {
            let request = &output["request"];
            println!(
                "Created {} ({} {})",
                output["id"].as_str().unwrap_or_default(),
                request["method"].as_str().unwrap_or_default(),
                request["url"].as_str().unwrap_or_default()
            );
        }
        "import.http" => print_http(&output),
        _ => print_har(&output),
    }
    print_credentials(&output, common.secret_env.as_deref());
    Ok(Code::OK)
}

fn print_warnings(output: &Value) {
    for warning in output["warnings"].as_array().into_iter().flatten() {
        if let Some(warning) = warning.as_str() {
            eprintln!("warning: {warning}");
        }
    }
}

fn print_credentials(output: &Value, secret_env: Option<&str>) {
    let mut unset = Vec::new();
    for c in output["credentials"].as_array().into_iter().flatten() {
        let place = format!(
            "{} {}",
            c["location"].as_str().unwrap_or_default(),
            c["name"].as_str().unwrap_or_default()
        );
        let line = match c["variable"].as_str() {
            Some(variable) if c["existing"] == true => {
                format!("credential: {place} -> {{{{{variable}}}}} (already stored)")
            }
            Some(variable) => {
                if !unset.contains(&variable) {
                    unset.push(variable);
                }
                format!("credential: {place} -> {{{{{variable}}}}}")
            }
            None => format!(
                "credential: {place} {}",
                c["action"].as_str().unwrap_or_default()
            ),
        };
        eprintln!("{line}");
    }
    if secret_env.is_none() && !unset.is_empty() {
        eprintln!("{}", set_hint(&unset, None));
    }
}

/// "store the values with `dispatch secret set token`" for `names`.
pub fn set_hint(names: &[&str], env: Option<&str>) -> String {
    let env = env.map_or_else(String::new, |e| format!(" --env {e}"));
    let commands: Vec<String> = names
        .iter()
        .map(|n| format!("`dispatch secret set {n}{env}`"))
        .collect();
    let (what, them) = if names.len() == 1 {
        ("value", "it")
    } else {
        ("values", "them")
    };
    format!(
        "hint: the {what} {} not saved; store {them} in the keychain with {}",
        if names.len() == 1 { "was" } else { "were" },
        commands.join(", ")
    )
}

fn print_har(output: &Value) {
    let dry_run = output["dry_run"].as_bool().unwrap_or(false);
    let imported = output["imported"].as_array().cloned().unwrap_or_default();
    for item in &imported {
        let target = item["id"]
            .as_str()
            .map_or_else(String::new, |id| format!("{id}  "));
        println!(
            "{target}{} {}",
            item["method"].as_str().unwrap_or_default(),
            item["url"].as_str().unwrap_or_default()
        );
    }
    let skipped: Vec<String> = output["skipped"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(reason, n)| format!("{n} {reason}"))
        .collect();
    let verb = if dry_run { "Would import" } else { "Imported" };
    let mut summary = format!(
        "{verb} {} of {} entries",
        imported.len(),
        output["total"].as_u64().unwrap_or_default()
    );
    if !skipped.is_empty() {
        summary.push_str(&format!(" (skipped: {})", skipped.join(", ")));
    }
    eprintln!("{summary}");
}

fn print_http(output: &Value) {
    let dry_run = output["dry_run"].as_bool().unwrap_or(false);
    let imported = output["imported"].as_array().cloned().unwrap_or_default();
    for item in &imported {
        let target = item["id"]
            .as_str()
            .map_or_else(String::new, |id| format!("{id}  "));
        println!(
            "{target}{} {}",
            item["method"].as_str().unwrap_or_default(),
            item["url"].as_str().unwrap_or_default()
        );
    }
    let diagnostics = output["diagnostics"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for d in &diagnostics {
        eprintln!(
            "line {}: {}",
            d["line"].as_u64().unwrap_or_default(),
            d["message"].as_str().unwrap_or_default()
        );
    }
    let verb = if dry_run { "Would import" } else { "Imported" };
    let mut summary = format!("{verb} {} requests", imported.len());
    if !diagnostics.is_empty() {
        summary.push_str(&format!(
            " ({} lines skipped or approximated, listed above)",
            diagnostics.len()
        ));
    }
    eprintln!("{summary}");
}
