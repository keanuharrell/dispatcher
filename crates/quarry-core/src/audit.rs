//! An append-only JSON Lines audit log with size-based rotation.
//!
//! Dispatcher's `FileAudit` lives in `dispatcher-host`, which Quarry may not
//! depend on, so this is a small copy. Inputs are masked with the kernel's
//! `redact_action_input` (`secret.*` inputs entirely).
//!
//! Rotation: before a record is appended, a file that has reached
//! [`DEFAULT_MAX_BYTES`] becomes `audit.jsonl.1` (the previous `.1` becomes
//! `.2`, and so on), and the oldest beyond [`DEFAULT_KEEP`] is removed.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use windlass_core::action::{AuditRecord, AuditSink, redact_action_input};

/// The size at which the log rotates: 10 MB.
pub const DEFAULT_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// How many rotated files are kept (`.1` to `.3`).
pub const DEFAULT_KEEP: usize = 3;

/// Writes one JSON object per invocation to a file.
#[derive(Debug)]
pub struct JsonlAudit {
    path: PathBuf,
    max_bytes: u64,
    keep: usize,
    lock: Mutex<()>,
}

impl JsonlAudit {
    /// A log at `path` rotating at [`DEFAULT_MAX_BYTES`], keeping
    /// [`DEFAULT_KEEP`] old files.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::with_rotation(path, DEFAULT_MAX_BYTES, DEFAULT_KEEP)
    }

    /// A log rotating once it holds `max_bytes`, keeping `keep` old files
    /// (`0`: the full file is removed instead of renamed).
    pub fn with_rotation(path: impl Into<PathBuf>, max_bytes: u64, keep: usize) -> Self {
        Self {
            path: path.into(),
            max_bytes,
            keep,
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `audit.jsonl.<n>`.
    fn rotated(&self, n: usize) -> PathBuf {
        let mut name = self.path.as_os_str().to_owned();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    }

    /// Shifts `.1`..`.keep-1` up by one (dropping the oldest) and moves the
    /// current file to `.1`, if it has reached `max_bytes`.
    fn rotate_if_full(&self) -> std::io::Result<()> {
        let size = match fs::metadata(&self.path) {
            Ok(meta) => meta.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        if size < self.max_bytes {
            return Ok(());
        }
        if self.keep == 0 {
            return fs::remove_file(&self.path);
        }
        match fs::remove_file(self.rotated(self.keep)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        for n in (1..self.keep).rev() {
            match fs::rename(self.rotated(n), self.rotated(n + 1)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        fs::rename(&self.path, self.rotated(1))
    }

    fn append(&self, line: &str) -> std::io::Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        self.rotate_if_full()?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(file, "{line}")
    }
}

impl AuditSink for JsonlAudit {
    fn record(&self, record: &AuditRecord) {
        let mut record = record.clone();
        record.input = redact_action_input(&record.action, &record.input);
        // An audit failure must not fail the call; it is reported on stderr.
        match serde_json::to_string(&record) {
            Ok(line) => {
                if let Err(e) = self.append(&line) {
                    eprintln!(
                        "quarry: cannot write the audit log {}: {e}",
                        self.path.display()
                    );
                }
            }
            Err(e) => eprintln!("quarry: cannot serialize an audit record: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn rotates_at_the_size_limit_and_keeps_three() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/audit.jsonl");
        // Each line is 7 bytes ("line N" + newline); 20 bytes hold three.
        let audit = JsonlAudit::with_rotation(&path, 20, 3);
        for n in 0..10 {
            audit.append(&format!("line {n}")).unwrap();
        }
        assert_eq!(lines(&path), ["line 9"]);
        assert_eq!(lines(&audit.rotated(1)), ["line 6", "line 7", "line 8"]);
        assert_eq!(lines(&audit.rotated(2)), ["line 3", "line 4", "line 5"]);
        assert_eq!(lines(&audit.rotated(3)), ["line 0", "line 1", "line 2"]);
        assert!(!audit.rotated(4).exists());
        for n in 10..13 {
            audit.append(&format!("line {n}")).unwrap();
        }
        assert_eq!(lines(&audit.rotated(3)), ["line 3", "line 4", "line 5"]);
        assert!(!audit.rotated(4).exists(), "the oldest file is dropped");
    }

    #[test]
    fn keep_zero_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let audit = JsonlAudit::with_rotation(&path, 10, 0);
        for n in 0..3 {
            audit.append(&format!("line {n}")).unwrap();
        }
        assert_eq!(lines(&path), ["line 2"]);
        assert!(!audit.rotated(1).exists());
    }

    #[test]
    fn the_default_is_ten_megabytes_and_three_files() {
        let audit = JsonlAudit::new("/nonexistent/audit.jsonl");
        assert_eq!(audit.max_bytes, 10 * 1024 * 1024);
        assert_eq!(audit.keep, 3);
        assert_eq!(
            audit.rotated(2),
            PathBuf::from("/nonexistent/audit.jsonl.2")
        );
    }
}
