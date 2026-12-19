//! `quarry query run CONNECTION [SQL|-] [--file F]`,
//! `quarry query explain CONNECTION [SQL|-] [--file F]`,
//! `quarry query save NAME [SQL|-] [--file F] [--overwrite]` and
//! `quarry query list [FOLDER]`.

use std::io::Read;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use quarry_core::Workspace;
use quarry_core::actions::{QueryExplainOutput, QueryListOutput, QueryRunOutput, QuerySaveOutput};
use serde_json::json;

use super::{Ctx, invoke_and_print};
use crate::output::{cell, table};
use windlass_cli::{Code, Exit};

#[derive(Debug, Args)]
pub struct QueryArgs {
    #[command(subcommand)]
    pub command: QueryCommand,
}

#[derive(Debug, Args)]
pub struct SqlArgs {
    /// The connection name.
    pub connection: String,
    /// The SQL, or `-` for stdin.
    #[arg(conflicts_with = "file")]
    pub sql: Option<String>,
    /// A .sql file. Files under queries/ run as that saved query.
    #[arg(long, short)]
    pub file: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum QueryCommand {
    /// Run SQL. Reads run read-only; an agent's writes ask the user.
    #[command(after_help = "Examples:
  quarry query run local 'SELECT * FROM users'
  quarry query run local --file queries/report.sql --limit 50
  echo 'SELECT 1' | quarry query run local -")]
    Run {
        #[command(flatten)]
        sql: SqlArgs,
        /// Most rows to return (default 500, from quarry.toml).
        #[arg(long)]
        limit: Option<u32>,
        /// Statement timeout in milliseconds (default 30000).
        #[arg(long, value_name = "MS")]
        timeout_ms: Option<u64>,
    },
    /// Show the plan of one statement without running it.
    Explain {
        #[command(flatten)]
        sql: SqlArgs,
    },
    /// Save SQL as queries/NAME.sql without running it.
    #[command(after_help = "Examples:
  quarry query save reports/top 'SELECT * FROM users ORDER BY score DESC'
  quarry query save cleanup --file /tmp/cleanup.sql --overwrite
  quarry query run local --file queries/reports/top.sql

A leading `--` comment becomes the query's description in `quarry query list`.")]
    Save {
        /// The name: queries/NAME.sql (folders with `/`).
        name: String,
        /// The SQL, or `-` for stdin.
        #[arg(conflicts_with = "file")]
        sql: Option<String>,
        /// Read the SQL from this file.
        #[arg(long, short)]
        file: Option<PathBuf>,
        /// Replace an existing query of that name.
        #[arg(long)]
        overwrite: bool,
    },
    /// List saved queries (queries/**/*.sql).
    #[command(after_help = "Examples:
  quarry query list
  quarry query list reports --json")]
    List {
        /// Only queries under queries/FOLDER/.
        folder: Option<String>,
    },
}

/// `sql` or `query` for the action input.
fn source(ctx: &Ctx, args: &SqlArgs) -> anyhow::Result<(&'static str, String)> {
    if let Some(file) = &args.file {
        if let Some(root) = ctx.root()
            && let Ok(workspace) = Workspace::open(root)
            && let Some(name) = workspace.query_name_of(file)
        {
            return Ok(("query", name));
        }
        let text = std::fs::read_to_string(file)
            .map_err(|e| Exit::usage(format!("cannot read {}: {e}", file.display())))?;
        return Ok(("sql", text));
    }
    match args.sql.as_deref() {
        Some("-") => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            Ok(("sql", text))
        }
        Some(sql) => Ok(("sql", sql.to_owned())),
        None => Err(Exit::usage("give the SQL, `-` for stdin, or --file").into()),
    }
}

pub async fn run(ctx: &Ctx, args: &QueryArgs) -> anyhow::Result<Code> {
    match &args.command {
        QueryCommand::Run {
            sql,
            limit,
            timeout_ms,
        } => {
            let (key, value) = source(ctx, sql)?;
            let mut input = json!({ "connection": sql.connection, key: value });
            if let Some(limit) = limit {
                input["limit"] = json!(limit);
            }
            if let Some(ms) = timeout_ms {
                input["timeout_ms"] = json!(ms);
            }
            invoke_and_print(ctx, "query.run", input, render_run).await
        }
        QueryCommand::Save {
            name,
            sql,
            file,
            overwrite,
        } => {
            let text = match (file, sql.as_deref()) {
                (Some(file), _) => std::fs::read_to_string(file)
                    .map_err(|e| Exit::usage(format!("cannot read {}: {e}", file.display())))?,
                (None, Some("-")) => {
                    let mut text = String::new();
                    std::io::stdin().read_to_string(&mut text)?;
                    text
                }
                (None, Some(sql)) => sql.to_owned(),
                (None, None) => {
                    return Err(Exit::usage("give the SQL, `-` for stdin, or --file").into());
                }
            };
            let input = json!({ "name": name, "sql": text, "overwrite": overwrite });
            invoke_and_print(ctx, "query.save", input, |out: &QuerySaveOutput| {
                format!("Saved {} ({}).", out.name, out.path)
            })
            .await
        }
        QueryCommand::List { folder } => {
            let mut input = json!({});
            if let Some(folder) = folder {
                input["folder"] = json!(folder);
            }
            invoke_and_print(ctx, "query.list", input, |out: &QueryListOutput| {
                if out.queries.is_empty() {
                    return "No saved queries. Add queries/<name>.sql or run `quarry query save`."
                        .to_owned();
                }
                let rows: Vec<Vec<String>> = out
                    .queries
                    .iter()
                    .map(|q| vec![q.name.clone(), q.description.clone().unwrap_or_default()])
                    .collect();
                table(&["NAME", "DESCRIPTION"].map(String::from), &rows)
            })
            .await
        }
        QueryCommand::Explain { sql } => {
            let (key, value) = source(ctx, sql)?;
            let input = json!({ "connection": sql.connection, key: value });
            invoke_and_print(ctx, "query.explain", input, |out: &QueryExplainOutput| {
                out.plan.text.clone()
            })
            .await
        }
    }
}

fn render_run(out: &QueryRunOutput) -> String {
    let mut parts = Vec::new();
    for set in &out.result_sets {
        let header: Vec<String> = set.columns.iter().map(|c| c.name.clone()).collect();
        let rows: Vec<Vec<String>> = set
            .rows
            .iter()
            .map(|r| r.iter().map(cell).collect())
            .collect();
        parts.push(table(&header, &rows));
    }
    let mut summary = format!(
        "({} row{}",
        out.row_count,
        if out.row_count == 1 { "" } else { "s" }
    );
    if out.truncated {
        summary.push_str(", truncated at the row limit");
    }
    if !out.read_only || out.rows_affected > 0 {
        summary.push_str(&format!(", {} affected", out.rows_affected));
    }
    summary.push_str(&format!(
        "; {} {}, {} ms)",
        out.kind,
        if out.read_only {
            "read-only"
        } else {
            "read-write"
        },
        out.elapsed_ms
    ));
    parts.push(summary);
    parts.join("\n\n")
}
