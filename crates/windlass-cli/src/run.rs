//! [`run_main`]: the end of every Windlass CLI's `main` (error printing,
//! exit codes, the audit log), and [`audit`]: the process's audit log, so
//! the runner can flush it.

use std::process::ExitCode;

use crate::{CliApp, Code, code_of};

/// Runs a command and turns its result into the process's exit code:
///
/// - `Ok(code)` exits with `code`;
/// - `Err(e)` prints `<error prefix><e:#>` on stderr and exits with its
///   [`Exit`](crate::Exit) code ([`code_of`]: 1 for any other error);
/// - a failure after an approval nobody could answer
///   ([`approval_was_unanswerable`](crate::agent::approval_was_unanswerable))
///   exits 3;
/// - the process's audit log ([`audit::open`]) is flushed first, so no
///   record is lost when `main` returns.
///
/// ```no_run
/// # use std::process::ExitCode;
/// # use std::sync::LazyLock;
/// # use windlass_cli::{CliApp, Code};
/// # const NOTES: windlass_protocol::AppIdentity =
/// #     windlass_protocol::AppIdentity::new("notes", "Notes", "NOTES", "0.1.0");
/// static APP: LazyLock<CliApp> = LazyLock::new(|| CliApp::new(NOTES, "notes", "0.1.0"));
///
/// fn main() -> ExitCode {
///     windlass_cli::run_main(&APP, || Ok(Code::OK))
/// }
/// ```
pub fn run_main(app: &CliApp, run: impl FnOnce() -> anyhow::Result<Code>) -> ExitCode {
    let result = run();
    audit::flush();
    exit_code(app, result).into()
}

/// [`run_main`]'s mapping, without running anything.
pub fn exit_code(app: &CliApp, result: anyhow::Result<Code>) -> Code {
    exit_code_with(app, result, crate::agent::approval_was_unanswerable())
}

fn exit_code_with(app: &CliApp, result: anyhow::Result<Code>, unanswerable: bool) -> Code {
    let code = result.unwrap_or_else(|e| {
        eprintln!("{}{e:#}", app.error_prefix);
        code_of(&e)
    });
    if code != Code::OK && unanswerable {
        Code::APPROVAL_NEEDED
    } else {
        code
    }
}

/// The process's audit log: opened once, shared by the in-process registry
/// and the daemon, flushed by [`run_main`] before the process exits. (A
/// `FileAudit` also flushes when dropped, but one kept for the whole
/// process never is.)
pub mod audit {
    use std::sync::{Arc, OnceLock};

    use windlass_core::action::AuditSink;
    use windlass_core::file_audit::FileAudit;

    static AUDIT: OnceLock<Option<Arc<FileAudit>>> = OnceLock::new();

    /// The audit log, opened by `open` on the first call (`None`: no log);
    /// later calls return the same one and ignore `open`.
    pub fn open(open: impl FnOnce() -> Option<FileAudit>) -> Option<Arc<dyn AuditSink>> {
        AUDIT
            .get_or_init(|| open().map(Arc::new))
            .clone()
            .map(|audit| audit as Arc<dyn AuditSink>)
    }

    /// Waits until every record so far is written (nothing if no log was
    /// opened).
    pub fn flush() {
        if let Some(Some(audit)) = AUDIT.get() {
            audit.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use windlass_protocol::AppIdentity;

    use super::*;
    use crate::Exit;

    #[test]
    fn maps_results_to_codes() {
        let app = CliApp::new(
            AppIdentity::new("notes", "Notes", "NOTES", "0.1.0"),
            "notes",
            "0.1.0",
        );
        let code = |result, unanswerable| exit_code_with(&app, result, unanswerable);
        assert_eq!(code(Ok(Code::OK), true), Code::OK);
        assert_eq!(code(Ok(Code::NOT_RUNNING), false), Code::NOT_RUNNING);
        assert_eq!(code(Err(Exit::usage("bad").into()), false), Code::USAGE);
        assert_eq!(code(Err(anyhow::anyhow!("boom")), false), Code::FAILED);
        assert_eq!(code(Ok(Code::FAILED), true), Code::APPROVAL_NEEDED);
    }
}
