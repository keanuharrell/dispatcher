//! Exit codes, the same as `dispatch`'s (ARCHITECTURE.md §8).

use std::fmt;
use std::process::ExitCode;

use windlass_core::action::{ActionError, ErrorCode};

/// A process exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Code(pub u8);

impl Code {
    /// Success.
    pub const OK: Self = Self(0);
    /// An operation failed.
    pub const FAILED: Self = Self(1);
    /// A usage or workspace error (clap also exits 2 on bad arguments).
    pub const USAGE: Self = Self(2);
    /// An approval was needed and nobody could answer it (an agent's call;
    /// `dispatch` uses 3 for "the daemon is not running", which is the same
    /// situation here: there is no daemon to ask).
    pub const NO_APPROVER: Self = Self(3);
    /// The daemon is not running (`daemon status`, `daemon stop`,
    /// `approvals`): the same code.
    pub const NOT_RUNNING: Self = Self(3);
    /// Ctrl-C.
    pub const INTERRUPTED: Self = Self(130);
}

impl From<Code> for ExitCode {
    fn from(code: Code) -> Self {
        ExitCode::from(code.0)
    }
}

/// An error that exits with a specific code. Wrap it in `anyhow::Error`;
/// any other error exits with [`Code::FAILED`].
#[derive(Debug)]
pub struct Exit {
    pub code: Code,
    pub message: String,
}

impl Exit {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(Code::USAGE, message)
    }
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Exit {}

pub fn code_of(error: &anyhow::Error) -> Code {
    error
        .downcast_ref::<Exit>()
        .map_or(Code::FAILED, |exit| exit.code)
}

/// The exit code of an action error: [`code_for`] its code, and 3 for an
/// approval the daemon could not get answered (nobody was watching).
pub fn code_for_error(error: &ActionError) -> Code {
    let no_responder = error.code == ErrorCode::Denied
        && error
            .details
            .as_ref()
            .and_then(|d| d.get("no_responder"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
    if no_responder {
        Code::NO_APPROVER
    } else {
        code_for(error.code)
    }
}

/// The exit code of an action error code.
pub fn code_for(code: ErrorCode) -> Code {
    match code {
        ErrorCode::InvalidInput | ErrorCode::NotFound => Code::USAGE,
        ErrorCode::ApprovalRequired => Code::NO_APPROVER,
        _ => Code::FAILED,
    }
}
