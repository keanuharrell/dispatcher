//! `dispatch images ls|pull|rm` (ARCHITECTURE.md §8c): the `image.*`
//! actions. Exit codes as for `dispatch containers`; 130 for Ctrl-C during
//! a pull (which cancels it).

use std::io::{IsTerminal, Write};

use clap::{Args, Subcommand};
use dispatcher_core::action::Invocation;
use dispatcher_core::events::Event;
use dispatcher_protocol::Backend;
use serde_json::json;

use crate::cli::GlobalArgs;
use crate::commands::containers::{Followed, ago, bytes, follow_job, report, table, with_engine};
use crate::commands::{block_on, caller, invoke, open, stdout_is_tty, to_json};
use crate::exit::Code;

#[derive(Debug, Args)]
pub struct ImagesArgs {
    /// The engine to use (see `dispatch containers engines`); the default
    /// one if omitted.
    #[arg(long, global = true, value_name = "NAME")]
    pub engine: Option<String>,
    #[command(subcommand)]
    pub command: ImagesCommand,
}

#[derive(Debug, Subcommand)]
pub enum ImagesCommand {
    /// List images.
    #[command(alias = "list")]
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Pull an image (`:latest` if no tag), showing layer progress.
    Pull {
        image: String,
        /// e.g. linux/amd64.
        #[arg(long)]
        platform: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Remove images.
    #[command(alias = "remove")]
    Rm {
        #[arg(required = true)]
        images: Vec<String>,
        /// Remove images in use by stopped containers, or with several tags.
        #[arg(short, long)]
        force: bool,
    },
}

pub fn run(global: &GlobalArgs, args: &ImagesArgs) -> anyhow::Result<Code> {
    block_on(global, images(global, args))
}

async fn images(global: &GlobalArgs, args: &ImagesArgs) -> anyhow::Result<Code> {
    let opened = open(global).await?;
    let backend: &dyn Backend = &*opened.backend;
    let engine = args.engine.as_deref();
    match &args.command {
        ImagesCommand::Ls { json } => {
            let out = match invoke(backend, "image.list", with_engine(json!({}), engine)).await {
                Ok(out) => out,
                Err(e) => return Ok(report(&e)),
            };
            if *json {
                println!("{}", to_json(&out, stdout_is_tty())?);
                return Ok(Code::OK);
            }
            let rows: Vec<Vec<String>> = out["images"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|i| {
                    let id: String = i["id"]
                        .as_str()
                        .unwrap_or_default()
                        .trim_start_matches("sha256:")
                        .chars()
                        .take(12)
                        .collect();
                    let size = bytes(i["size"].as_f64().unwrap_or(0.0));
                    let created = ago(i["created"].as_i64().unwrap_or(0));
                    let tags: Vec<String> = i["tags"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|t| t.as_str().map(str::to_owned))
                        .collect();
                    let tags = if tags.is_empty() {
                        vec!["<none>".to_owned()]
                    } else {
                        tags
                    };
                    tags.into_iter()
                        .map(|t| vec![t, id.clone(), size.clone(), created.clone()])
                        .collect::<Vec<_>>()
                })
                .collect();
            print!("{}", table(&["IMAGE", "ID", "SIZE", "CREATED"], &rows));
            Ok(Code::OK)
        }
        ImagesCommand::Pull {
            image,
            platform,
            json,
        } => {
            let input = with_engine(json!({ "image": image, "platform": platform }), engine);
            let tty = std::io::stderr().is_terminal();
            let mut shown = false;
            let followed = follow_job(
                backend,
                Invocation::new("image.pull", input, caller()),
                |job, event| {
                    if let Event::JobProgress {
                        job_id,
                        message,
                        fraction,
                    } = event
                        && job_id == job
                        && tty
                    {
                        let pct = fraction.map(|f| format!(" {:>3.0}%", f * 100.0));
                        eprint!(
                            "\r\x1b[2Kpulling {image}: {}{}",
                            message.as_deref().unwrap_or(""),
                            pct.unwrap_or_default()
                        );
                        let _ = std::io::stderr().flush();
                        shown = true;
                    }
                },
            )
            .await?;
            if shown {
                eprintln!();
            }
            match followed {
                Followed::Interrupted => Ok(Code::INTERRUPTED),
                Followed::Done(Ok(out)) => {
                    if *json {
                        println!("{}", to_json(&out, stdout_is_tty())?);
                    } else {
                        let status = out["status"].as_str().unwrap_or_default();
                        if !status.is_empty() {
                            eprintln!("{status}");
                        }
                        println!("{}", out["image"].as_str().unwrap_or_default());
                    }
                    Ok(Code::OK)
                }
                Followed::Done(Err(e)) => Ok(report(&e)),
            }
        }
        ImagesCommand::Rm { images, force } => {
            let mut code = Code::OK;
            for image in images {
                let input = json!({ "image": image, "confirm": true, "force": force });
                match invoke(backend, "image.remove", with_engine(input, engine)).await {
                    Ok(_) => println!("{image}"),
                    Err(e) => {
                        let c = report(&e);
                        if code != Code::USAGE {
                            code = c;
                        }
                    }
                }
            }
            Ok(code)
        }
    }
}
