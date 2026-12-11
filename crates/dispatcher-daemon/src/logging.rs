//! Logging for the daemon process: `tracing` to stderr, or to a size-capped
//! `daemon.log` when detached.

use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The log file is truncated once it grows past this (simple rotation).
pub const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

/// Where log lines go.
#[derive(Debug, Clone, Copy)]
pub enum LogTarget<'a> {
    /// Standard error (foreground `dispatch daemon run`).
    Stderr,
    /// A file, truncated past [`MAX_LOG_BYTES`] (detached daemons; their
    /// stderr is redirected to the same file so panics land there too).
    File(&'a Path),
}

/// Installs the global `tracing` subscriber. `RUST_LOG` overrides `level`.
/// Does nothing if a subscriber is already installed (tests).
///
/// Stderr output is colored only when stderr is a terminal and `NO_COLOR` is
/// unset or empty (<https://no-color.org>); file output never is.
pub fn init_logging(level: LevelFilter, target: LogTarget<'_>) -> io::Result<()> {
    let filter = EnvFilter::builder()
        .with_default_directive(level.into())
        .from_env_lossy();
    let registry = tracing_subscriber::registry().with(filter);
    let _ = match target {
        LogTarget::Stderr => registry
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(ansi_enabled(
                        io::stderr().is_terminal(),
                        std::env::var_os("NO_COLOR").as_deref(),
                    ))
                    .with_writer(io::stderr),
            )
            .try_init(),
        LogTarget::File(path) => {
            let file = RotatingFile::open(path, MAX_LOG_BYTES)?;
            registry
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_ansi(false)
                        .with_writer(move || file.clone()),
                )
                .try_init()
        }
    };
    Ok(())
}

/// Whether log output should carry ANSI colors: only on a terminal, and
/// never when `NO_COLOR` is set to a non-empty value.
fn ansi_enabled(is_terminal: bool, no_color: Option<&std::ffi::OsStr>) -> bool {
    is_terminal && no_color.is_none_or(|v| v.is_empty())
}

/// An append-only file that truncates itself once it exceeds `max` bytes.
#[derive(Debug, Clone)]
pub struct RotatingFile {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Debug)]
struct Inner {
    file: File,
    len: u64,
    max: u64,
}

impl RotatingFile {
    /// Opens (or creates, mode 0600) `path` for appending.
    pub fn open(path: &Path, max: u64) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner { file, len, max })),
        })
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        // Other writers (a redirected stderr) may have appended too.
        if let Ok(meta) = inner.file.metadata() {
            inner.len = meta.len();
        }
        if inner.len.saturating_add(buf.len() as u64) > inner.max {
            // The file is in append mode, so the next write lands at 0.
            inner.file.set_len(0)?;
            inner.len = 0;
        }
        let n = inner.file.write(buf)?;
        inner.len += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .file
            .flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_only_on_a_terminal_without_no_color() {
        use std::ffi::OsStr;
        assert!(ansi_enabled(true, None));
        assert!(ansi_enabled(true, Some(OsStr::new(""))));
        assert!(!ansi_enabled(true, Some(OsStr::new("1"))));
        assert!(!ansi_enabled(false, None));
        assert!(!ansi_enabled(false, Some(OsStr::new("1"))));
    }

    #[test]
    fn truncates_past_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.log");
        let mut file = RotatingFile::open(&path, 16).unwrap();
        file.write_all(b"0123456789\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len(), 11);
        file.write_all(b"abcdefghij\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "abcdefghij\n");
    }
}
