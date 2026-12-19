//! [`FileAudit`]: the JSONL audit sink (ARCHITECTURE.md §8b, "Audit").

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;

use dispatcher_core::action::{AuditRecord, AuditSink, redact_action_input};

/// Rotate the audit file once it would grow past this many bytes.
pub const DEFAULT_AUDIT_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// The per-user state directory: `dirs::state_dir()`, else
/// `dirs::data_local_dir()`, plus `dispatcher`.
pub fn state_dir() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .map(|d| d.join("dispatcher"))
}

/// `<state dir>/dispatcher/audit.jsonl`.
pub fn default_audit_path() -> Option<PathBuf> {
    state_dir().map(|d| d.join("audit.jsonl"))
}

enum Msg {
    Line(String),
    Flush(mpsc::Sender<()>),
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
pub struct FileAudit {
    path: PathBuf,
    tx: mpsc::Sender<Msg>,
}

impl fmt::Debug for FileAudit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileAudit")
            .field("path", &self.path)
            .finish_non_exhaustive()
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
        let path = path.into();
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            fs::create_dir_all(dir)?;
        }
        let (tx, rx) = mpsc::channel();
        let mut writer = Writer {
            path: path.clone(),
            max_bytes,
            file: None,
        };
        thread::Builder::new()
            .name("dispatcher-audit".into())
            .spawn(move || {
                for msg in rx {
                    match msg {
                        Msg::Line(line) => {
                            if let Err(e) = writer.append(&line) {
                                tracing::warn!(path = %writer.path.display(), error = %e, "cannot write the audit log");
                                writer.file = None;
                            }
                        }
                        Msg::Flush(ack) => {
                            if let Some(file) = &mut writer.file {
                                let _ = file.flush();
                            }
                            let _ = ack.send(());
                        }
                    }
                }
            })?;
        Ok(Self { path, tx })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Waits until every record sent so far is written.
    pub fn flush(&self) {
        let (ack, done) = mpsc::channel();
        if self.tx.send(Msg::Flush(ack)).is_ok() {
            let _ = done.recv();
        }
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
        if !Self::wants(record) {
            return;
        }
        let mut record = record.clone();
        record.input = redact_action_input(&record.action, &record.input);
        match serde_json::to_string(&record) {
            Ok(line) => {
                // The writer thread only stops when we are dropped.
                let _ = self.tx.send(Msg::Line(line));
            }
            Err(e) => tracing::warn!(error = %e, "cannot serialize an audit record"),
        }
    }
}

struct Writer {
    path: PathBuf,
    max_bytes: u64,
    file: Option<File>,
}

impl Writer {
    fn append(&mut self, line: &str) -> io::Result<()> {
        let len = u64::try_from(line.len())
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let size = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        if size > 0 && size.saturating_add(len) > self.max_bytes {
            self.file = None;
            let mut rotated = self.path.clone().into_os_string();
            rotated.push(".1");
            fs::rename(&self.path, rotated)?;
        }
        if self.file.is_none() {
            self.file = Some(open_append(&self.path)?);
        }
        match &mut self.file {
            Some(file) => writeln!(file, "{line}"),
            None => Ok(()),
        }
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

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
}
