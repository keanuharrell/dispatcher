//! The single-instance lock: an advisory lock on a file next to the socket.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Holds the per-socket lock for as long as it lives. The OS releases the
/// lock when the process exits, however it exits, so a crashed daemon never
/// leaves a lock behind (the file itself stays, which is harmless).
#[derive(Debug)]
pub(crate) struct InstanceLock {
    _file: File,
    path: PathBuf,
}

/// Why the lock couldn't be taken.
#[derive(Debug)]
pub(crate) enum LockError {
    /// Another process holds it. Its pid, if it wrote one.
    Held(Option<u32>),
    Io(io::Error),
}

impl InstanceLock {
    /// Takes the lock without waiting and records our pid in the file.
    pub(crate) fn acquire(path: &Path) -> Result<Self, LockError> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(LockError::Io)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let mut contents = String::new();
                let pid = file
                    .read_to_string(&mut contents)
                    .ok()
                    .and_then(|_| contents.trim().parse().ok());
                return Err(LockError::Held(pid));
            }
            Err(TryLockError::Error(e)) => return Err(LockError::Io(e)),
        }
        // Best effort: the pid is informational (error messages).
        let _ = file
            .set_len(0)
            .and_then(|()| file.seek(SeekFrom::Start(0)))
            .and_then(|_| writeln!(file, "{}", std::process::id()))
            .and_then(|()| file.sync_data());
        Ok(Self {
            _file: file,
            path: path.to_owned(),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// Whether some process holds the lock at `path`, and which (if it wrote
/// its pid). Checked by briefly taking a shared lock, which never creates
/// the file or disturbs a holder.
pub(crate) fn holder(path: &Path) -> Option<Option<u32>> {
    let mut file = File::open(path).ok()?;
    match file.try_lock_shared() {
        Ok(()) => None,
        Err(TryLockError::WouldBlock) => {
            let mut contents = String::new();
            Some(
                file.read_to_string(&mut contents)
                    .ok()
                    .and_then(|_| contents.trim().parse().ok()),
            )
        }
        Err(TryLockError::Error(_)) => None,
    }
}
