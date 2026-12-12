//! `dispatch docs export --out DIR` (hidden): writes the reference data the
//! website (dispatche.rs) builds its reference pages from, so they come from
//! the code and can't go stale.
//!
//! - `actions.json`: every action spec, as `dispatch actions list --json`
//!   prints them, from an embedded host with in-memory secrets.
//! - `cli.json`: the clap command tree (hidden commands and args skipped).
//! - `schemas/<name>.json`: JSON Schemas for the workspace files.
//!
//! The output is deterministic: sorted, pretty-printed, newline-terminated,
//! with nothing that depends on the machine or the clock.

use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Args, CommandFactory, Subcommand};
use dispatcher_core::action::input_schema_for;
use dispatcher_core::model::{Environment, Folder, LocalConfig, Manifest, Request};
use dispatcher_host::Host;
use serde_json::{Map, Value, json};

use crate::cli::Cli;
use crate::exit::Code;

/// Where the schemas are served, as `<BASE>/<name>.json`.
pub const SCHEMA_BASE_URL: &str = "https://dispatche.rs/schema";

#[derive(Debug, Args)]
pub struct DocsArgs {
    #[command(subcommand)]
    pub command: DocsCommand,
}

#[derive(Debug, Subcommand)]
pub enum DocsCommand {
    /// Write actions.json, cli.json and schemas/*.json for the website.
    Export(ExportArgs),
}

#[derive(Debug, Args)]
pub struct ExportArgs {
    /// The output directory (created if missing).
    #[arg(long, value_name = "DIR")]
    pub out: PathBuf,
}

pub fn run(args: &DocsArgs) -> anyhow::Result<Code> {
    match &args.command {
        DocsCommand::Export(export) => {
            let files = export_to(&export.out)?;
            println!("wrote {} files to {}", files.len(), export.out.display());
            Ok(Code::OK)
        }
    }
}

/// Writes every export file under `out` and returns their paths, relative
/// to `out`.
pub fn export_to(out: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    for (name, value) in export()? {
        let path = out.join(&name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let mut text = serde_json::to_string_pretty(&value)?;
        text.push('\n');
        std::fs::write(&path, text).with_context(|| format!("cannot write {}", path.display()))?;
        written.push(PathBuf::from(name));
    }
    Ok(written)
}

/// Every export file: its path (with `/`) and its JSON.
pub fn export() -> anyhow::Result<Vec<(String, Value)>> {
    let mut files = vec![
        ("actions.json".to_owned(), actions()?),
        ("cli.json".to_owned(), cli()),
    ];
    for (name, schema) in schemas() {
        files.push((format!("schemas/{name}.json"), schema));
    }
    Ok(files)
}

/// Every action spec, sorted by id. Uses in-memory secrets so exporting
/// never touches the keychain. The parked features (ARCHITECTURE.md §14)
/// are left out whatever the user's config says: agent browsing isn't
/// registered and `agent.*` is skipped (the Advanced guide covers both).
fn actions() -> anyhow::Result<Value> {
    let host = Host::builder()
        .memory_secrets()
        .agent_browsing(false)
        .build()?;
    let mut specs = host.specs();
    specs.retain(|s| !s.id.as_str().starts_with("agent."));
    specs.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
    Ok(serde_json::to_value(specs)?)
}

/// The workspace file schemas: name, file pattern, description, schema.
fn schemas() -> Vec<(&'static str, Value)> {
    let entries = [
        (
            "manifest",
            "dispatcher.toml",
            "The workspace manifest. Its presence marks the workspace root.",
            input_schema_for::<Manifest>(),
        ),
        (
            "request",
            "requests/**/*.toml",
            "One HTTP request. Its id is the path under requests/ without the extension.",
            input_schema_for::<Request>(),
        ),
        (
            "environment",
            "environments/*.toml",
            "An environment: variables and the names of the secrets it needs.",
            input_schema_for::<Environment>(),
        ),
        (
            "folder",
            "requests/**/folder.toml",
            "Folder metadata: the display name and the order of its children.",
            input_schema_for::<Folder>(),
        ),
        (
            "local",
            ".dispatcher/local.toml",
            "Per-developer variable overrides. Gitignored.",
            input_schema_for::<LocalConfig>(),
        ),
    ];
    entries
        .into_iter()
        .map(|(name, file, description, schema)| {
            let mut object = Map::new();
            object.insert(
                "$id".into(),
                json!(format!("{SCHEMA_BASE_URL}/{name}.json")),
            );
            object.insert("x-dispatcher-file".into(), json!(file));
            if let Value::Object(fields) = schema {
                for (key, value) in fields {
                    if key != "$id" {
                        object.insert(key, value);
                    }
                }
            }
            // The type's doc comment says what it is in Rust terms; the file
            // description is what a user editing the file needs.
            object.insert("description".into(), json!(description));
            (name, Value::Object(object))
        })
        .collect()
}

/// The clap command tree. Not built, so global flags appear once, on the
/// root, and clap's own `--help`/`--version` are left out. The crate version
/// is left out too, so a release bump doesn't change the committed export
/// (the site takes the version from site/src/data/status.json).
fn cli() -> Value {
    command(&Cli::command(), &[])
}

fn command(cmd: &clap::Command, parents: &[&str]) -> Value {
    let mut path: Vec<&str> = parents.to_vec();
    path.push(cmd.get_name());
    // The global options are hidden from each command's help but listed
    // once at the top; keep them on the root.
    let args: Vec<Value> = cmd
        .get_arguments()
        .filter(|a| !a.is_hide_set() || (parents.is_empty() && a.is_global_set()))
        .map(arg)
        .collect();
    let subcommands: Vec<Value> = cmd
        .get_subcommands()
        .filter(|c| !c.is_hide_set())
        .map(|c| command(c, &path))
        .collect();
    json!({
        "name": cmd.get_name(),
        "path": path.join(" "),
        "about": cmd.get_about().map(|s| s.to_string()),
        "long_about": cmd.get_long_about().map(|s| s.to_string()),
        "after_help": cmd
            .get_after_long_help()
            .or_else(|| cmd.get_after_help())
            .map(|s| s.to_string()),
        "args": args,
        "subcommands": subcommands,
    })
}

fn arg(a: &clap::Arg) -> Value {
    // The command isn't built, so `num_args` is unset; the action says
    // whether the arg takes a value. Flags get no value names or possible
    // values (clap's derive gives them `true`/`false` ones).
    let action = a.get_action();
    let takes_value = action.takes_values();
    let value_names: Vec<String> = if takes_value {
        a.get_value_names()
            .map(|names| names.iter().map(|n| n.to_string()).collect())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let defaults: Vec<String> = a
        .get_default_values()
        .iter()
        .map(|v| v.to_string_lossy().into_owned())
        .collect();
    let possible: Vec<Value> = if takes_value {
        a.get_possible_values()
            .iter()
            .filter(|p| !p.is_hide_set())
            .map(|p| {
                json!({
                    "name": p.get_name(),
                    "help": p.get_help().map(|s| s.to_string()),
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    json!({
        "id": a.get_id().as_str(),
        "long": a.get_long(),
        "short": a.get_short().map(String::from),
        "positional": a.is_positional(),
        "required": a.is_required_set(),
        "global": a.is_global_set(),
        "takes_value": takes_value,
        "multiple": matches!(action, clap::ArgAction::Append | clap::ArgAction::Count),
        "value_names": value_names,
        "help": a.get_help().map(|s| s.to_string()),
        "long_help": a.get_long_help().map(|s| s.to_string()),
        "defaults": defaults,
        "possible_values": possible,
        "env": a.get_env().map(|e| e.to_string_lossy().into_owned()),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn export_is_deterministic_and_complete() {
        let first = export().unwrap();
        let second = export().unwrap();
        assert_eq!(first, second);
        let names: Vec<&str> = first.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"actions.json"));
        assert!(names.contains(&"cli.json"));
        assert!(names.contains(&"schemas/request.json"));
    }

    #[test]
    fn cli_skips_hidden_commands() {
        let cli = cli();
        let names: Vec<&str> = cli["subcommands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"run"));
        assert!(!names.contains(&"docs"));
    }
}
