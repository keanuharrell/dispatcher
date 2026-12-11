//! Exit codes (ARCHITECTURE.md §8).

use std::fmt;
use std::process::ExitCode;

/// A process exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Code(pub u8);

impl Code {
    /// Success.
    pub const OK: Self = Self(0);
    /// A request or operation failed.
    pub const FAILED: Self = Self(1);
    /// A usage or workspace error (clap also exits 2 on bad arguments).
    pub const USAGE: Self = Self(2);
    /// The daemon is not running (`daemon status`, `daemon stop`,
    /// `approvals`, `jobs`).
    pub const NOT_RUNNING: Self = Self(3);
    /// Cancelled with Ctrl-C (`agent`, `approvals watch`): 128 + SIGINT.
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
