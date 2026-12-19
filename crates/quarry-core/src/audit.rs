//! An append-only JSON Lines audit log.
//!
//! Dispatcher's `FileAudit` lives in `dispatcher-host`, which Quarry may not
//! depend on, so this is a small copy (no rotation yet). Inputs are masked
//! with the kernel's `redact_action_input` (`secret.*` inputs entirely).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use dispatcher_core::action::{AuditRecord, AuditSink, redact_action_input};

/// Writes one JSON object per invocation to a file.
#[derive(Debug)]
pub struct JsonlAudit {
    path: PathBuf,
    lock: Mutex<()>,
}

impl JsonlAudit {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn append(&self, line: &str) -> std::io::Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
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
