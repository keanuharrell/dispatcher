//! Where a product's daemon socket lives.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::identity::AppIdentity;

/// `sockaddr_un.sun_path` is 104 bytes on macOS and the BSDs and 108 on
/// Linux, including the trailing NUL. We stay under the smaller one
/// everywhere.
pub const MAX_SOCKET_PATH_BYTES: usize = 103;

impl AppIdentity {
    /// The per-user socket path, with `<dir>` the
    /// [`config_dir`](Self::config_dir) and `<socket>` the
    /// [`socket_file`](Self::socket_file):
    ///
    /// 1. [`socket_env`](Self::socket_env) (`$<PREFIX>_SOCKET`), if set;
    /// 2. macOS: `~/Library/Application Support/<dir>/<socket>`;
    ///    other Unix: `$XDG_RUNTIME_DIR/<dir>/<socket>`;
    /// 3. if that is unavailable or longer than [`MAX_SOCKET_PATH_BYTES`]:
    ///    `<temp dir>/<dir>-<uid>/<socket>` (`$TMPDIR` is already per-user on
    ///    macOS; elsewhere it's usually `/tmp`).
    ///
    /// This only computes the path. The daemon calls [`prepare_socket_dir`]
    /// before binding.
    pub fn default_socket_path(&self) -> io::Result<PathBuf> {
        self.socket_path_from(
            env::var_os(self.socket_env()),
            env::var_os("XDG_RUNTIME_DIR"),
            env::home_dir(),
            env::temp_dir(),
        )
    }

    /// [`default_socket_path`](Self::default_socket_path) from the given
    /// values instead of the process environment: `explicit` (the
    /// [`socket_env`](Self::socket_env) variable), `$XDG_RUNTIME_DIR`, the
    /// home directory and the temp directory. Lets a product pin its paths
    /// in tests.
    pub fn socket_path_from(
        &self,
        explicit: Option<OsString>,
        runtime_dir: Option<OsString>,
        home: Option<PathBuf>,
        temp: PathBuf,
    ) -> io::Result<PathBuf> {
        socket_path_from(self, explicit, runtime_dir, home, temp)
    }
}

fn socket_path_from(
    identity: &AppIdentity,
    explicit: Option<OsString>,
    runtime_dir: Option<OsString>,
    home: Option<PathBuf>,
    temp: PathBuf,
) -> io::Result<PathBuf> {
    if let Some(path) = explicit.filter(|p| !p.is_empty()) {
        return checked(PathBuf::from(path));
    }
    let preferred = if cfg!(target_os = "macos") {
        home.as_ref().map(|h| {
            h.join("Library/Application Support")
                .join(identity.config_dir)
        })
    } else {
        runtime_dir
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .map(|p| p.join(identity.config_dir))
    };
    if let Some(dir) = preferred {
        let path = dir.join(identity.socket_file);
        if fits(&path) {
            return Ok(path);
        }
    }
    let uid = home
        .as_deref()
        .and_then(|h| fs::metadata(h).ok())
        .map_or_else(user_name, |m| m.uid().to_string());
    checked(
        temp.join(format!("{}-{uid}", identity.config_dir))
            .join(identity.socket_file),
    )
}

fn user_name() -> String {
    env::var("USER")
        .ok()
        .filter(|u| !u.is_empty() && !u.contains('/'))
        .unwrap_or_else(|| "user".into())
}

fn fits(path: &Path) -> bool {
    path.as_os_str().len() <= MAX_SOCKET_PATH_BYTES
}

fn checked(path: PathBuf) -> io::Result<PathBuf> {
    if fits(&path) {
        Ok(path)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "socket path {} is longer than {MAX_SOCKET_PATH_BYTES} bytes",
                path.display()
            ),
        ))
    }
}

/// Creates the socket's directory (and missing parents) with mode 0700 and
/// makes sure it is a directory we own with exactly that mode, so only the
/// same user can reach the socket.
pub fn prepare_socket_dir(socket: &Path) -> io::Result<()> {
    let dir = socket.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("socket path {} has no parent directory", socket.display()),
        )
    })?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a directory", dir.display()),
        ));
    }
    // chmod succeeds only for the owner, so this also rejects a directory
    // someone else created (e.g. in a shared /tmp).
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::SOCKET_FILE;

    const APP: AppIdentity = AppIdentity::new("app", "App", "APP", "1.0.0");

    #[test]
    fn explicit_path_wins() {
        let path =
            socket_path_from(&APP, Some("/x/d.sock".into()), None, None, "/tmp".into()).unwrap();
        assert_eq!(path, PathBuf::from("/x/d.sock"));
    }

    #[test]
    fn platform_default() {
        let path = socket_path_from(
            &APP,
            None,
            Some("/run/user/1000".into()),
            Some("/Users/me".into()),
            "/tmp".into(),
        )
        .unwrap();
        let expected = if cfg!(target_os = "macos") {
            "/Users/me/Library/Application Support/app/daemon.sock"
        } else {
            "/run/user/1000/app/daemon.sock"
        };
        assert_eq!(path, PathBuf::from(expected));
    }

    #[test]
    fn long_paths_fall_back_to_temp() {
        let long = format!("/{}", "a".repeat(120));
        let path = socket_path_from(
            &APP,
            None,
            Some(long.clone().into()),
            Some(long.into()),
            "/tmp".into(),
        )
        .unwrap();
        assert!(path.starts_with("/tmp"), "{}", path.display());
        assert!(path.ends_with(SOCKET_FILE));
        assert!(fits(&path));
    }

    #[test]
    fn rejects_overlong_explicit_path() {
        let long = format!("/{}", "a".repeat(200));
        assert!(socket_path_from(&APP, Some(long.into()), None, None, "/tmp".into()).is_err());
    }

    #[test]
    fn prepares_private_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("a/b/daemon.sock");
        prepare_socket_dir(&socket).unwrap();
        let mode = fs::metadata(tmp.path().join("a/b")).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o700);
        // Loosened permissions are tightened again.
        fs::set_permissions(tmp.path().join("a/b"), fs::Permissions::from_mode(0o755)).unwrap();
        prepare_socket_dir(&socket).unwrap();
        let mode = fs::metadata(tmp.path().join("a/b")).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn paths_follow_the_identity() {
        let other = AppIdentity::new("other", "Other", "OTHER", "1.0.0")
            .with_config_dir("other-app")
            .with_socket_file("o.sock");
        let path = socket_path_from(
            &other,
            None,
            Some("/run/user/1000".into()),
            Some("/Users/me".into()),
            "/tmp".into(),
        )
        .unwrap();
        let expected = if cfg!(target_os = "macos") {
            "/Users/me/Library/Application Support/other-app/o.sock"
        } else {
            "/run/user/1000/other-app/o.sock"
        };
        assert_eq!(path, PathBuf::from(expected));
        let long = format!("/nonexistent/{}", "a".repeat(120));
        let fallback = socket_path_from(
            &other,
            None,
            Some(long.clone().into()),
            Some(long.into()),
            "/tmp".into(),
        )
        .unwrap();
        assert!(
            fallback.to_string_lossy().starts_with("/tmp/other-app-"),
            "{}",
            fallback.display()
        );
        assert!(fallback.ends_with("o.sock"));
    }
}
