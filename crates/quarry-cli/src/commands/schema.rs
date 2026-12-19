//! `quarry schema describe CONNECTION [--schema S] [--table T]`.

use clap::{Args, Subcommand};
use quarry_core::actions::SchemaDescribeOutput;
use serde_json::json;

use super::{Ctx, invoke_and_print};
use windlass_cli::Code;

#[derive(Debug, Args)]
pub struct SchemaArgs {
    #[command(subcommand)]
    pub command: SchemaCommand,
}

#[derive(Debug, Subcommand)]
pub enum SchemaCommand {
    /// Tables and views with columns, indexes and foreign keys.
    #[command(after_help = "Examples:
  quarry schema describe local
  quarry schema describe app --schema public --table users --json")]
    Describe {
        connection: String,
        /// Only this schema (Postgres).
        #[arg(long)]
        schema: Option<String>,
        /// Only this table or view.
        #[arg(long)]
        table: Option<String>,
    },
}

pub async fn run(ctx: &Ctx, args: &SchemaArgs) -> anyhow::Result<Code> {
    let SchemaCommand::Describe {
        connection,
        schema,
        table,
    } = &args.command;
    let mut input = json!({ "connection": connection });
    if let Some(schema) = schema {
        input["schema"] = json!(schema);
    }
    if let Some(table) = table {
        input["table"] = json!(table);
    }
    invoke_and_print(
        ctx,
        "schema.describe",
        input,
        |out: &SchemaDescribeOutput| {
            let mut lines = Vec::new();
            for t in &out.tables {
                let name = match &t.schema {
                    Some(s) => format!("{s}.{}", t.name),
                    None => t.name.clone(),
                };
                lines.push(format!("{} {name}", t.kind));
                for c in &t.columns {
                    let mut flags = Vec::new();
                    if c.primary_key {
                        flags.push("primary key".to_owned());
                    }
                    if !c.nullable {
                        flags.push("not null".to_owned());
                    }
                    if let Some(d) = &c.default {
                        flags.push(format!("default {d}"));
                    }
                    lines.push(
                        format!("  {}  {}  {}", c.name, c.data_type, flags.join(", "))
                            .trim_end()
                            .to_owned(),
                    );
                }
                for i in &t.indexes {
                    lines.push(format!(
                        "  index {} ({}){}",
                        i.name,
                        i.columns.join(", "),
                        if i.primary {
                            " primary"
                        } else if i.unique {
                            " unique"
                        } else {
                            ""
                        }
                    ));
                }
                for f in &t.foreign_keys {
                    let target = match &f.references_schema {
                        Some(s) => format!("{s}.{}", f.references_table),
                        None => f.references_table.clone(),
                    };
                    lines.push(format!(
                        "  foreign key ({}) -> {target} ({})",
                        f.columns.join(", "),
                        f.references_columns.join(", ")
                    ));
                }
            }
            if lines.is_empty() {
                "No tables.".to_owned()
            } else {
                lines.join("\n")
            }
        },
    )
    .await
}
