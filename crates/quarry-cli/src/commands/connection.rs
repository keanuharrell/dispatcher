//! `quarry connection list | add NAME | test NAME | password NAME`.

use std::io::{IsTerminal, Read};

use clap::{Args, Subcommand};
use quarry_core::Engine;
use quarry_core::actions::{
    ConnectionAddOutput, ConnectionListOutput, ConnectionTestOutput, SecretOutput,
};
use serde_json::json;

use super::{Ctx, invoke_and_print};
use crate::output::table;
use windlass_cli::{Code, Exit};

#[derive(Debug, Args)]
pub struct ConnectionArgs {
    #[command(subcommand)]
    pub command: ConnectionCommand,
}

#[derive(Debug, Subcommand)]
pub enum ConnectionCommand {
    /// List connections (never passwords).
    List,
    /// Create connections/NAME.toml. Never takes a password: set it with
    /// `quarry connection password NAME` afterwards.
    #[command(after_help = "Examples:
  quarry connection add app --engine postgres --host db.internal --database app \\
      --user agent_ro --tag prod
  quarry connection add scratch --engine sqlite --path scratch.db

For connections agents use, a read-only database role is the strongest guard.")]
    Add {
        /// The connection name.
        name: String,
        #[arg(long, value_enum)]
        engine: EngineArg,
        /// Postgres: server host.
        #[arg(long)]
        host: Option<String>,
        /// Postgres: server port (default 5432).
        #[arg(long)]
        port: Option<u16>,
        /// Postgres: database name.
        #[arg(long)]
        database: Option<String>,
        /// Postgres: user (a read-only role for agents).
        #[arg(long)]
        user: Option<String>,
        /// SQLite: the database file, relative to the workspace.
        #[arg(long)]
        path: Option<String>,
        /// Postgres: disable, allow, prefer, require, verify-ca, verify-full.
        #[arg(long)]
        sslmode: Option<String>,
        /// A tag (repeatable); `prod` makes every agent call ask.
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
    },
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

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum EngineArg {
    Sqlite,
    Postgres,
}

impl From<EngineArg> for Engine {
    fn from(e: EngineArg) -> Self {
        match e {
            EngineArg::Sqlite => Engine::Sqlite,
            EngineArg::Postgres => Engine::Postgres,
        }
    }
}

pub async fn run(ctx: &Ctx, args: &ConnectionArgs) -> anyhow::Result<Code> {
    match &args.command {
        ConnectionCommand::Add {
            name,
            engine,
            host,
            port,
            database,
            user,
            path,
            sslmode,
            tags,
        } => {
            let mut input = json!({
                "name": name,
                "engine": Engine::from(*engine),
                "tags": tags,
            });
            for (key, value) in [
                ("host", host),
                ("database", database),
                ("user", user),
                ("path", path),
                ("sslmode", sslmode),
            ] {
                if let Some(value) = value {
                    input[key] = json!(value);
                }
            }
            if let Some(port) = port {
                input["port"] = json!(port);
            }
            invoke_and_print(ctx, "connection.add", input, |out: &ConnectionAddOutput| {
                let mut text = format!("Added {:?} ({}).", out.name, out.path);
                if out.needs_password {
                    text.push_str(&format!(
                        "\nSet its password: quarry connection password {}",
                        out.name
                    ));
                }
                text
            })
            .await
        }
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
