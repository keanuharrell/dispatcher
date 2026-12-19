//! `quarry connection list | test NAME | password NAME`.

use std::io::{IsTerminal, Read};

use clap::{Args, Subcommand};
use quarry_core::actions::{ConnectionListOutput, ConnectionTestOutput, SecretOutput};
use serde_json::json;

use super::{Ctx, invoke_and_print};
use crate::exit::{Code, Exit};
use crate::output::table;

#[derive(Debug, Args)]
pub struct ConnectionArgs {
    #[command(subcommand)]
    pub command: ConnectionCommand,
}

#[derive(Debug, Subcommand)]
pub enum ConnectionCommand {
    /// List connections (never passwords).
    List,
    /// Connect read-only and print the server version.
    Test {
        /// The connection name (connections/<NAME>.toml).
        name: String,
    },
    /// Store a connection's password in the OS keychain (you only, never an
    /// agent). Reads it from a prompt, or from stdin when piped.
    #[command(
        after_help = "In CI, set QUARRY_SECRET_<CONNECTION> instead (the connection name \
uppercased, other characters `_`; `app-db` reads QUARRY_SECRET_APP_DB)."
    )]
    Password {
        name: String,
        /// Remove the stored password instead.
        #[arg(long)]
        delete: bool,
    },
}

pub async fn run(ctx: &Ctx, args: &ConnectionArgs) -> anyhow::Result<Code> {
    match &args.command {
        ConnectionCommand::List => {
            invoke_and_print(
                ctx,
                "connection.list",
                json!({}),
                |out: &ConnectionListOutput| {
                    if out.connections.is_empty() {
                        return format!(
                            "No connections in {:?}. Add connections/<name>.toml.",
                            out.workspace
                        );
                    }
                    let rows: Vec<Vec<String>> = out
                        .connections
                        .iter()
                        .map(|c| {
                            let target = match (&c.path, &c.host) {
                                (Some(path), _) => path.clone(),
                                (None, Some(host)) => format!(
                                    "{}{host}{}/{}",
                                    c.user.as_ref().map_or(String::new(), |u| format!("{u}@")),
                                    c.port.map_or(String::new(), |p| format!(":{p}")),
                                    c.database.clone().unwrap_or_default()
                                ),
                                (None, None) => String::new(),
                            };
                            vec![
                                c.name.clone(),
                                c.engine.as_str().to_owned(),
                                target,
                                c.tags.join(","),
                                if c.password_stored { "stored" } else { "-" }.to_owned(),
                            ]
                        })
                        .collect();
                    table(
                        &["NAME", "ENGINE", "TARGET", "TAGS", "PASSWORD"].map(String::from),
                        &rows,
                    )
                },
            )
            .await
        }
        ConnectionCommand::Test { name } => {
            invoke_and_print(
                ctx,
                "connection.test",
                json!({ "connection": name }),
                |out: &ConnectionTestOutput| {
                    format!(
                        "ok: {} ({}) in {} ms\n{}",
                        out.connection,
                        out.engine.as_str(),
                        out.elapsed_ms,
                        out.server_version
                    )
                },
            )
            .await
        }
        ConnectionCommand::Password { name, delete } => {
            ctx.user_only("quarry connection password")?;
            if *delete {
                return invoke_and_print(
                    ctx,
                    "secret.delete",
                    json!({ "connection": name }),
                    |out: &SecretOutput| {
                        format!(
                            "Removed the password of {:?} ({}).",
                            out.connection, out.store
                        )
                    },
                )
                .await;
            }
            let value = if std::io::stdin().is_terminal() {
                rpassword::prompt_password(format!("Password for {name}: "))?
            } else {
                let mut text = String::new();
                std::io::stdin().read_to_string(&mut text)?;
                text.trim_end_matches(['\n', '\r']).to_owned()
            };
            if value.is_empty() {
                return Err(Exit::usage("empty password").into());
            }
            invoke_and_print(
                ctx,
                "secret.set",
                json!({ "connection": name, "value": value }),
                |out: &SecretOutput| {
                    format!(
                        "Stored the password of {:?} ({}).",
                        out.connection, out.store
                    )
                },
            )
            .await
        }
    }
}
