//! [`FileAudit`]: the JSONL audit sink (ARCHITECTURE.md §8b, "Audit"): the
//! kernel's [`windlass_core::file_audit::FileAudit`] with what Dispatcher
//! keeps, how it masks inputs and where the file lives.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use dispatcher_core::action::{AuditRecord, AuditSink, redact_action_input};
use dispatcher_protocol::DISPATCHER;
use windlass_core::file_audit::FileAudit as KernelAudit;

/// Rotate the audit file once it would grow past this many bytes.
pub const DEFAULT_AUDIT_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// How many rotated files Dispatcher keeps: one, `audit.jsonl.1`.
const KEEP: usize = 1;

/// The per-user state directory: `dirs::state_dir()`, else
/// `dirs::data_local_dir()`, plus `dispatcher` ([`DISPATCHER`]'s
/// `state_dir`).
pub fn state_dir() -> Option<PathBuf> {
    DISPATCHER.state_dir()
}

/// `<state dir>/dispatcher/audit.jsonl`.
pub fn default_audit_path() -> Option<PathBuf> {
    DISPATCHER.audit_path()
}

/// Appends one JSON line per audited invocation to a file:
///
/// - every invocation by an `Agent`, `Mcp` or `AgentCli` caller;
/// - every `approval.respond` call, whoever makes it;
/// - every `browser.*` invocation, whoever makes it, and every in-page
///   fetch (`browser.in_page.fetch`): they touch the user's browser session
///   (ARCHITECTURE.md §8c, §9).
///
/// Inputs are [redacted](redact_action_input) first. Writes happen on a background
/// thread, so [`record`](AuditSink::record) never blocks on disk. When the
/// file would pass its size limit (default [`DEFAULT_AUDIT_MAX_BYTES`]) it is
/// renamed to `<name>.1`, replacing an older one, and a new file is started.
/// On Unix the file is created with mode 0600.
pub struct FileAudit(KernelAudit);

impl fmt::Debug for FileAudit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FileAudit {
    /// Audits to `path`, creating its directory.
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        Self::with_max_bytes(path, DEFAULT_AUDIT_MAX_BYTES)
    }

    /// Audits to [`default_audit_path`].
    pub fn open_default() -> io::Result<Self> {
        let path = default_audit_path().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no state or local data directory for the audit log",
            )
        })?;
        Self::open(path)
    }

    /// Like [`open`](Self::open), rotating at `max_bytes`.
    pub fn with_max_bytes(path: impl Into<PathBuf>, max_bytes: u64) -> io::Result<Self> {
        KernelAudit::builder(path)
            .max_bytes(max_bytes)
            .keep(KEEP)
            .filter(Self::wants)
            .redact(redact_action_input)
            .thread_name("dispatcher-audit")
            .open()
            .map(Self)
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }

    /// Waits until every record sent so far is written.
    pub fn flush(&self) {
        self.0.flush();
    }

    /// Whether `record` belongs in the audit log.
    pub fn wants(record: &AuditRecord) -> bool {
        record.caller.is_agent()
            || record.action == "approval.respond"
            || record.action.starts_with("browser.")
    }
}

impl AuditSink for FileAudit {
    fn record(&self, record: &AuditRecord) {
        self.0.record(record);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::fs;

    use dispatcher_core::action::{AuditOutcome, Caller, REDACTED};
    use serde_json::{Value, json};

    use super::*;

    fn record(caller: Caller, action: &str) -> AuditRecord {
        AuditRecord {
            ts: 1,
            caller,
            action: action.into(),
            input: json!({"id": "x", "password": "hunter2"}),
            outcome: AuditOutcome::Completed,
            duration_ms: 2,
            effect: None,
            invocation_id: None,
        }
    }

    fn lines(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn records_agents_mcp_and_approval_answers_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/audit.jsonl");
        let audit = FileAudit::open(&path).unwrap();
        audit.record(&record(Caller::Ui { client: "w".into() }, "request.send"));
        audit.record(&record(
            Caller::Agent {
                session: "s".into(),
            },
            "request.send",
        ));
        audit.record(&record(Caller::Mcp { client: "c".into() }, "request.get"));
        audit.record(&record(
            Caller::Ui { client: "w".into() },
            "approval.respond",
        ));
        audit.record(&record(
            Caller::AgentCli {
                harness: "codex".into(),
            },
            "request.send",
        ));
        audit.flush();
        let got = lines(&path);
        assert_eq!(got.len(), 4);
        assert_eq!(
            got[3]["caller"],
            json!({"kind": "agent_cli", "harness": "codex"})
        );
        assert_eq!(got[0]["caller"], json!({"kind": "agent", "session": "s"}));
        assert_eq!(got[0]["input"]["password"], REDACTED);
        assert_eq!(got[0]["input"]["id"], "x");
        assert_eq!(got[0]["outcome"], json!({"status": "completed"}));
        assert_eq!(got[2]["action"], "approval.respond");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn browser_actions_are_audited_for_every_caller() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let audit = FileAudit::open(&path).unwrap();
        audit.record(&record(
            Caller::Cli { client: "c".into() },
            "browser.cookies.allow",
        ));
        audit.record(&record(
            Caller::Ui { client: "w".into() },
            "browser.in_page.fetch",
        ));
        audit.record(&record(Caller::Cli { client: "c".into() }, "request.get"));
        audit.flush();
        let got = lines(&path);
        let actions: Vec<&str> = got.iter().map(|l| l["action"].as_str().unwrap()).collect();
        assert_eq!(actions, ["browser.cookies.allow", "browser.in_page.fetch"]);
    }

    #[test]
    fn secret_inputs_are_masked_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let audit = FileAudit::open(&path).unwrap();
        let mut rec = record(Caller::Mcp { client: "c".into() }, "secret.set");
        rec.input = json!({"workspace_id": "providers", "environment": "api-key", "name": "anthropic", "value": "sk-live-1"});
        audit.record(&rec);
        audit.flush();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sk-live-1"), "{text}");
        assert_eq!(lines(&path)[0]["input"], REDACTED);
    }

    #[test]
    fn rotates_when_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let audit = FileAudit::with_max_bytes(&path, 300).unwrap();
        let agent = Caller::Agent {
            session: "s".into(),
        };
        for _ in 0..5 {
            audit.record(&record(agent.clone(), "request.send"));
        }
        audit.flush();
        let rotated = dir.path().join("audit.jsonl.1");
        assert!(rotated.exists());
        assert!(fs::metadata(&path).unwrap().len() <= 300);
        assert!(fs::metadata(&rotated).unwrap().len() <= 300);
        assert!(!lines(&path).is_empty());
    }

    /// The exact bytes of a line: what earlier releases wrote.
    #[test]
    fn lines_are_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let audit = FileAudit::open(&path).unwrap();
        let mut rec = record(
            Caller::AgentCli {
                harness: "claude-code".into(),
            },
            "request.send",
        );
        rec.outcome = AuditOutcome::Failed {
            code: dispatcher_core::action::ErrorCode::Denied,
            message: "no".into(),
        };
        audit.record(&rec);
        audit.flush();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"ts\":1,\"caller\":{\"kind\":\"agent_cli\",\"harness\":\"claude-code\"},\
             \"action\":\"request.send\",\"input\":{\"id\":\"x\",\"password\":\"••••\"},\
             \"outcome\":{\"status\":\"failed\",\"code\":\"denied\",\"message\":\"no\"},\
             \"duration_ms\":2}\n"
        );
    }

    #[test]
    fn the_path_is_dispatchers() {
        if let Some(path) = default_audit_path() {
            assert!(
                path.ends_with("dispatcher/audit.jsonl"),
                "{}",
                path.display()
            );
            let expected = dirs::state_dir()
                .or_else(dirs::data_local_dir)
                .map(|d| d.join("dispatcher").join("audit.jsonl"));
            assert_eq!(Some(path), expected);
        }
    }
}
