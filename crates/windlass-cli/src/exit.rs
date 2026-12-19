//! Exit codes, the same for every Windlass CLI.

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
    /// The daemon is not running (`daemon status`, `daemon stop`,
    /// `approvals`, `jobs`), or an agent's call needed an approval nobody
    /// could answer ([`APPROVAL_NEEDED`](Self::APPROVAL_NEEDED)).
    pub const NOT_RUNNING: Self = Self(3);
    /// An approval was needed and nobody could answer it: the same code as
    /// [`NOT_RUNNING`](Self::NOT_RUNNING), since the fix is the same (start
    /// something that can ask the user).
    pub const APPROVAL_NEEDED: Self = Self(3);
    /// Cancelled with Ctrl-C: 128 + SIGINT.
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

    /// A usage or workspace error (exit 2).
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

/// The exit code for an error: an [`Exit`]'s code, otherwise
/// [`Code::FAILED`].
pub fn code_of(error: &anyhow::Error) -> Code {
    error
        .downcast_ref::<Exit>()
        .map_or(Code::FAILED, |exit| exit.code)
}

/// The exit code for an action error: 2 for errors in what the user asked
/// (`invalid_input`, `not_found`), 1 for everything else. An approval
/// nobody could answer is the caller's to map to
/// [`Code::APPROVAL_NEEDED`] (see [`crate::agent::is_unanswerable`]).
pub fn code_for(code: ErrorCode) -> Code {
    match code {
        ErrorCode::InvalidInput | ErrorCode::NotFound => Code::USAGE,
        _ => Code::FAILED,
    }
}

/// The exit code for an action error a command ends with: 3 for an
/// approval nobody could answer (`approval_required` from a registry with
/// no broker, or a denial [`AgentCliBackend`](crate::agent_backend::AgentCliBackend)
/// marked unanswerable), else [`code_for`].
pub fn code_for_error(error: &ActionError) -> Code {
    error_code(error, crate::agent::approval_was_unanswerable())
}

fn error_code(error: &ActionError, unanswerable: bool) -> Code {
    if error.code == ErrorCode::ApprovalRequired || unanswerable {
        Code::APPROVAL_NEEDED
    } else {
        code_for(error.code)
    }
}

/// An action error as the command's exit: [`code_for_error`] and the
/// error's message.
impl From<ActionError> for Exit {
    fn from(error: ActionError) -> Self {
        Self::new(code_for_error(&error), error.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes() {
        assert_eq!(
            [
                Code::OK,
                Code::FAILED,
                Code::USAGE,
                Code::NOT_RUNNING,
                Code::APPROVAL_NEEDED,
                Code::INTERRUPTED
            ]
            .map(|c| c.0),
            [0, 1, 2, 3, 3, 130]
        );
        assert_eq!(code_for(ErrorCode::InvalidInput), Code::USAGE);
        assert_eq!(code_for(ErrorCode::NotFound), Code::USAGE);
        assert_eq!(code_for(ErrorCode::Denied), Code::FAILED);
        assert_eq!(code_for(ErrorCode::Internal), Code::FAILED);
        let error = anyhow::Error::from(Exit::usage("bad"));
        assert_eq!(code_of(&error), Code::USAGE);
        assert_eq!(error.to_string(), "bad");
        assert_eq!(code_of(&anyhow::anyhow!("x")), Code::FAILED);
        let error = ActionError::not_found("no such note");
        assert_eq!(error_code(&error, false), Code::USAGE);
        assert_eq!(error_code(&error, true), Code::APPROVAL_NEEDED);
        let ask = ActionError::new(ErrorCode::ApprovalRequired, "ask");
        assert_eq!(error_code(&ask, false), Code::APPROVAL_NEEDED);
        assert_eq!(Exit::from(ask).message, "ask");
    }
}
