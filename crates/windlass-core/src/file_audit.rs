//! [`FileAudit`]: an append-only JSON Lines audit log with size-based
//! rotation, for any product.
//!
//! The product decides three things: which records it keeps
//! ([`FileAuditBuilder::filter`]), how each action's input is masked before
//! it is written ([`FileAuditBuilder::redact`] for every action,
//! [`FileAuditBuilder::redact_action`] for one) and where the file lives
//! (usually its identity's state directory, `<state dir>/<app>/audit.jsonl`).
//!
//! Writes happen on a background thread, so
//! [`record`](AuditSink::record) never blocks on disk. Before a line is
//! appended, a file that would grow past its size limit is rotated:
//! `audit.jsonl` becomes `audit.jsonl.1`, `.1` becomes `.2`, and so on, and
//! the oldest beyond the number of kept files is removed. On Unix the file
//! is created with mode 0600.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;

use serde_json::Value;

use crate::action::{AuditRecord, AuditSink, redact_action_input};

/// Rotate once the file would grow past this many bytes: 10 MB.
pub const DEFAULT_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// How many rotated files are kept by default (`.1` to `.3`).
pub const DEFAULT_KEEP: usize = 3;

/// Masks the input of an action before it is written: `(action id, input)`
/// in, the input to write out.
pub type Redactor = Arc<dyn Fn(&str, &Value) -> Value + Send + Sync>;
/// Masks the input of one action.
pub type ActionRedactor = Arc<dyn Fn(&Value) -> Value + Send + Sync>;
/// Whether a record belongs in the log.
pub type AuditFilter = Arc<dyn Fn(&AuditRecord) -> bool + Send + Sync>;

/// Configures a [`FileAudit`]; start with [`FileAudit::builder`].
#[must_use]
pub struct FileAuditBuilder {
    path: PathBuf,
    max_bytes: u64,
    keep: usize,
    filter: Option<AuditFilter>,
    redact: Redactor,
    per_action: HashMap<String, ActionRedactor>,
    thread_name: String,
}

impl fmt::Debug for FileAuditBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut actions: Vec<&String> = self.per_action.keys().collect();
        actions.sort();
        f.debug_struct("FileAuditBuilder")
            .field("path", &self.path)
            .field("max_bytes", &self.max_bytes)
            .field("keep", &self.keep)
            .field("filter", &self.filter.is_some())
            .field("redacted_actions", &actions)
            .field("thread_name", &self.thread_name)
            .finish_non_exhaustive()
    }
}

impl FileAuditBuilder {
    /// Rotate once the file would grow past `max_bytes` (default
    /// [`DEFAULT_MAX_BYTES`]).
    pub fn max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Keep `keep` rotated files (default [`DEFAULT_KEEP`]); `0` drops a full
    /// file instead of renaming it.
    pub fn keep(mut self, keep: usize) -> Self {
        self.keep = keep;
        self
    }

    /// Write only the records `filter` accepts (default: every record).
    pub fn filter(mut self, filter: impl Fn(&AuditRecord) -> bool + Send + Sync + 'static) -> Self {
        self.filter = Some(Arc::new(filter));
        self
    }

    /// How every action's input is masked (default: the kernel's
    /// [`redact_action_input`]). Pass the product's
    /// [`Product::redact_input`](crate::Product::redact_input) to mask free
    /// text its actions take.
    pub fn redact(
        mut self,
        redact: impl Fn(&str, &Value) -> Value + Send + Sync + 'static,
    ) -> Self {
        self.redact = Arc::new(redact);
        self
    }

    /// How the input of `action` is masked, in place of
    /// [`redact`](Self::redact) (a query action masking SQL literals, say).
    pub fn redact_action(
        mut self,
        action: impl Into<String>,
        redact: impl Fn(&Value) -> Value + Send + Sync + 'static,
    ) -> Self {
        self.per_action.insert(action.into(), Arc::new(redact));
        self
    }

    /// The writer thread's name (default `windlass-audit`).
    pub fn thread_name(mut self, name: impl Into<String>) -> Self {
        self.thread_name = name.into();
        self
    }

    /// Creates the file's directory and starts the writer thread. The file
    /// itself is created on the first write.
    pub fn open(self) -> io::Result<FileAudit> {
        let path = self.path;
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            fs::create_dir_all(dir)?;
        }
        let (tx, rx) = mpsc::channel();
        let mut writer = Writer {
            path: path.clone(),
            max_bytes: self.max_bytes,
            keep: self.keep,
            file: None,
        };
        thread::Builder::new()
            .name(self.thread_name)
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
        Ok(FileAudit {
            path,
            tx,
            filter: self.filter,
            redact: self.redact,
            per_action: self.per_action,
        })
    }
}

enum Msg {
    Line(String),
    Flush(mpsc::Sender<()>),
}

/// Appends one JSON line per accepted [`AuditRecord`] to a file, with its
/// input masked. See the [module docs](self).
pub struct FileAudit {
    path: PathBuf,
    tx: mpsc::Sender<Msg>,
    filter: Option<AuditFilter>,
    redact: Redactor,
    per_action: HashMap<String, ActionRedactor>,
}

impl fmt::Debug for FileAudit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileAudit")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl FileAudit {
    /// A log at `path`, with the defaults: every record, the kernel's
    /// masking, [`DEFAULT_MAX_BYTES`] and [`DEFAULT_KEEP`].
    pub fn builder(path: impl Into<PathBuf>) -> FileAuditBuilder {
        FileAuditBuilder {
            path: path.into(),
            max_bytes: DEFAULT_MAX_BYTES,
            keep: DEFAULT_KEEP,
            filter: None,
            redact: Arc::new(redact_action_input),
            per_action: HashMap::new(),
            thread_name: "windlass-audit".to_owned(),
        }
    }

    /// [`builder`](Self::builder) with the defaults, opened.
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        Self::builder(path).open()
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

    /// `record`'s input as this log writes it.
    pub fn redacted_input(&self, action: &str, input: &Value) -> Value {
        match self.per_action.get(action) {
            Some(redact) => redact(input),
            None => (self.redact)(action, input),
        }
    }
}

/// Flushes: a short-lived process that drops its log before exiting
/// keeps every record. (A log in a `static` is never dropped; flush it
/// before exiting, as `windlass_cli::run_main` does.)
impl Drop for FileAudit {
    fn drop(&mut self) {
        self.flush();
    }
}

impl AuditSink for FileAudit {
    fn record(&self, record: &AuditRecord) {
        if let Some(filter) = &self.filter
            && !filter(record)
        {
            return;
        }
        let mut record = record.clone();
        record.input = self.redacted_input(&record.action, &record.input);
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
    keep: usize,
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
            self.rotate()?;
        }
        if self.file.is_none() {
            self.file = Some(open_append(&self.path)?);
        }
        match &mut self.file {
            Some(file) => writeln!(file, "{line}"),
            None => Ok(()),
        }
    }

    /// `<path>.<n>`.
    fn rotated(&self, n: usize) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    }

    /// Shifts `.1`..`.keep-1` up by one (the old `.keep` is replaced) and
    /// moves the current file to `.1`; with `keep == 0`, removes it.
    fn rotate(&self) -> io::Result<()> {
        if self.keep == 0 {
            return fs::remove_file(&self.path);
        }
        for n in (1..self.keep).rev() {
            match fs::rename(self.rotated(n), self.rotated(n + 1)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        fs::rename(&self.path, self.rotated(1))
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

    use serde_json::json;

    use super::*;
    use crate::action::{AuditOutcome, Caller, REDACTED};

    fn record(caller: Caller, action: &str) -> AuditRecord {
        AuditRecord {
            ts: 1,
            caller,
            action: action.into(),
            input: json!({"id": "x", "password": "hunter2", "sql": "select 'a'"}),
            outcome: AuditOutcome::Completed,
            duration_ms: 2,
            effect: None,
            invocation_id: None,
        }
    }

    fn cli() -> Caller {
        Caller::Cli { client: "c".into() }
    }

    fn lines(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn writes_every_record_masked_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/audit.jsonl");
        let audit = FileAudit::open(&path).unwrap();
        audit.record(&record(cli(), "note.get"));
        audit.record(&record(Caller::Mcp { client: "m".into() }, "secret.set"));
        audit.flush();
        let got = lines(&path);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0]["input"]["password"], REDACTED);
        assert_eq!(got[0]["input"]["id"], "x");
        assert_eq!(got[0]["outcome"], json!({"status": "completed"}));
        assert_eq!(got[1]["input"], REDACTED);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn dropping_the_log_flushes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let audit = FileAudit::open(&path).unwrap();
        for _ in 0..50 {
            audit.record(&record(cli(), "note.get"));
        }
        drop(audit);
        assert_eq!(lines(&path).len(), 50);
    }

    #[test]
    fn the_product_filters_and_masks_per_action() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let audit = FileAudit::builder(&path)
            .filter(|r| r.action != "note.list")
            .redact(|_, input| {
                let mut input = input.clone();
                input["id"] = json!("masked by the product");
                input
            })
            .redact_action("query.run", |input| {
                let mut input = input.clone();
                input["sql"] = json!("select ?");
                input
            })
            .open()
            .unwrap();
        audit.record(&record(cli(), "note.list"));
        audit.record(&record(cli(), "note.get"));
        audit.record(&record(cli(), "query.run"));
        audit.flush();
        let got = lines(&path);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0]["input"]["id"], "masked by the product");
        assert_eq!(got[1]["input"]["sql"], "select ?");
        assert_eq!(got[1]["input"]["id"], "x");
    }

    fn texts(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn rotates_and_keeps_the_newest_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let mut writer = Writer {
            path: path.clone(),
            // "line N\n" is 7 bytes: three fit in 21.
            max_bytes: 21,
            keep: 3,
            file: None,
        };
        for n in 0..10 {
            writer.append(&format!("line {n}")).unwrap();
        }
        assert_eq!(texts(&path), ["line 9"]);
        assert_eq!(texts(&writer.rotated(1)), ["line 6", "line 7", "line 8"]);
        assert_eq!(texts(&writer.rotated(2)), ["line 3", "line 4", "line 5"]);
        assert_eq!(texts(&writer.rotated(3)), ["line 0", "line 1", "line 2"]);
        for n in 10..13 {
            writer.append(&format!("line {n}")).unwrap();
        }
        assert_eq!(texts(&writer.rotated(3)), ["line 3", "line 4", "line 5"]);
        assert!(!writer.rotated(4).exists(), "the oldest file is dropped");
    }

    #[test]
    fn keep_zero_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let mut writer = Writer {
            path: path.clone(),
            max_bytes: 10,
            keep: 0,
            file: None,
        };
        for n in 0..3 {
            writer.append(&format!("line {n}")).unwrap();
        }
        assert_eq!(texts(&path), ["line 2"]);
        assert!(!writer.rotated(1).exists());
    }

    #[test]
    fn the_default_is_ten_megabytes_and_three_files() {
        let builder = FileAudit::builder("/nonexistent/audit.jsonl");
        assert_eq!(builder.max_bytes, 10 * 1024 * 1024);
        assert_eq!(builder.keep, 3);
    }
}
