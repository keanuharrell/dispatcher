//! `quarry call ACTION_ID [--input JSON|-]`: any action, JSON in and out.

use std::io::Read;

use clap::Args;
use serde_json::{Value, json};

use super::Ctx;
use crate::exit::{Code, Exit};
use crate::output;

#[derive(Debug, Args)]
#[command(after_help = "Examples:
  quarry call connection.list
  quarry call query.run --input '{\"connection\": \"local\", \"sql\": \"SELECT 1\"}'
  echo '{\"connection\": \"local\"}' | quarry call schema.describe --input -

On error, the ActionError { code, message, details } is printed as JSON on
stderr. Exit codes: 0 ok; 2 invalid_input or not_found; 3 approval_required;
1 anything else.")]
pub struct CallArgs {
    /// The action id (see `quarry actions list`).
    #[arg(value_name = "ACTION_ID")]
    pub action: String,
    /// The input as JSON, or `-` for stdin. Default: `{}`.
    #[arg(long, short, value_name = "JSON|-")]
    pub input: Option<String>,
}

pub async fn run(ctx: &Ctx, args: &CallArgs) -> anyhow::Result<Code> {
    let text = match args.input.as_deref() {
        None => String::new(),
        Some("-") => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            text
        }
        Some(text) => text.to_owned(),
    };
    let input: Value = if text.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&text)
            .map_err(|e| Exit::usage(format!("--input is not valid JSON: {e}")))?
    };
    match ctx.invoke(&args.action, input).await {
        Ok(value) => {
            println!("{}", output::json(&value)?);
            Ok(Code::OK)
        }
        Err(error) => {
            let mut error = error;
            if ctx.detection.is_some()
                && error.code == dispatcher_core::action::ErrorCode::ApprovalRequired
            {
                error.message.push_str(
                    "\nThe user must approve this, but Quarry can't ask them yet (no daemon or \
                     app). Ask the user to run the same command in their own terminal.",
                );
            }
            eprintln!("{}", output::json(&error)?);
            Ok(crate::exit::code_for(error.code))
        }
    }
}
