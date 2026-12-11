//! Launching a dedicated Chrome with `--remote-debugging-pipe`
//! (ARCHITECTURE.md §8d, "Decision").
//!
//! Chrome reads CDP commands on fd 3 and writes on fd 4. The workspace
//! forbids `unsafe`, so instead of `dup2` in `pre_exec` the browser is
//! started through `/bin/sh`, which moves the child's stdin/stdout pipes to
//! fds 3 and 4 and `exec`s Chrome (same pid).

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::{Child, Command};

/// Overrides the Chrome executable.
pub const CHROME_ENV: &str = "DISPATCHER_CHROME";

/// What to launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchSpec {
    /// The profile directory (created, mode 0700).
    pub profile_dir: PathBuf,
    pub headless: bool,
}

/// A started browser: the CDP byte streams, and the process if there is
/// one (fakes have none).
pub struct BrowserProcess {
    /// Chrome's fd 4: what it writes.
    pub reader: Pin<Box<dyn AsyncRead + Send>>,
    /// Chrome's fd 3: what it reads.
    pub writer: Pin<Box<dyn AsyncWrite + Send>>,
    pub child: Option<Child>,
}

impl fmt::Debug for BrowserProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserProcess")
            .field("pid", &self.child.as_ref().and_then(Child::id))
            .finish_non_exhaustive()
    }
}

/// Starts browsers. [`ChromeLauncher`] in production; tests inject fakes.
pub trait Launcher: Send + Sync {
    fn launch(&self, spec: &LaunchSpec) -> io::Result<BrowserProcess>;
}

/// Launches the Chrome found by [`find_chrome`].
#[derive(Debug, Clone, Default)]
pub struct ChromeLauncher;

impl Launcher for ChromeLauncher {
    fn launch(&self, spec: &LaunchSpec) -> io::Result<BrowserProcess> {
        let executable = find_chrome().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "no Chrome or Chromium found; install one, or point {CHROME_ENV} at its executable"
                ),
            )
        })?;
        if !executable.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{} is not a file; point {CHROME_ENV} at a Chrome or Chromium executable",
                    executable.display()
                ),
            ));
        }
        launch_chrome(&executable, spec)
    }
}

/// Well-known Chrome-family executables, in order of preference.
fn candidates() -> Vec<PathBuf> {
    let mut list: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "macos") {
        let apps = [
            "Google Chrome.app/Contents/MacOS/Google Chrome",
            "Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "Chromium.app/Contents/MacOS/Chromium",
            "Brave Browser.app/Contents/MacOS/Brave Browser",
            "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ];
        let mut roots = vec![PathBuf::from("/Applications")];
        if let Some(home) = dirs::home_dir() {
            roots.push(home.join("Applications"));
        }
        for app in apps {
            for root in &roots {
                list.push(root.join(app));
            }
        }
    } else {
        for name in [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "brave-browser",
            "microsoft-edge",
        ] {
            for dir in [
                "/usr/bin",
                "/usr/local/bin",
                "/snap/bin",
                "/opt/google/chrome",
            ] {
                list.push(Path::new(dir).join(name));
            }
        }
    }
    list
}

/// `$DISPATCHER_CHROME`, else the first well-known Chrome, Chrome for
/// Testing, Chromium, Brave or Edge that exists. Never from action input.
pub fn find_chrome() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(CHROME_ENV).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    candidates().into_iter().find(|p| p.is_file())
}

/// The command-line flags, after the executable.
pub fn chrome_args(spec: &LaunchSpec) -> Vec<String> {
    let mut args = vec![
        "--remote-debugging-pipe".to_owned(),
        format!("--user-data-dir={}", spec.profile_dir.display()),
        "--no-first-run".to_owned(),
        "--no-default-browser-check".to_owned(),
        "--disable-sync".to_owned(),
        "--disable-features=Translate,MediaRouter".to_owned(),
        "--window-size=1280,900".to_owned(),
    ];
    if spec.headless {
        args.push("--headless=new".to_owned());
    }
    args.push("about:blank".to_owned());
    args
}

/// Moves stdin/stdout to fds 3/4, silences the originals, and becomes
/// `$0 "$@"`.
const SHIM: &str = r#"exec "$0" "$@" 3<&0 4>&1 </dev/null >/dev/null"#;

/// Starts `executable` with [`chrome_args`] and the pipe on fds 3/4. The
/// child is killed if its handle is dropped.
pub fn launch_chrome(executable: &Path, spec: &LaunchSpec) -> io::Result<BrowserProcess> {
    create_private_dir(&spec.profile_dir)?;
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(SHIM)
        .arg(executable)
        .args(chrome_args(spec))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let writer = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("no pipe to the browser"))?;
    let reader = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no pipe from the browser"))?;
    Ok(BrowserProcess {
        reader: Box::pin(reader),
        writer: Box::pin(writer),
        child: Some(child),
    })
}

/// Creates `dir` (and its parents) and makes it mode 0700.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_use_the_pipe_and_the_profile() {
        let spec = LaunchSpec {
            profile_dir: PathBuf::from("/tmp/p"),
            headless: true,
        };
        let args = chrome_args(&spec);
        assert!(args.contains(&"--remote-debugging-pipe".to_owned()));
        assert!(args.contains(&"--user-data-dir=/tmp/p".to_owned()));
        assert!(args.contains(&"--headless=new".to_owned()));
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("--remote-debugging-port"))
        );
        let headed = chrome_args(&LaunchSpec {
            headless: false,
            ..spec
        });
        assert!(!headed.iter().any(|a| a.starts_with("--headless")));
    }

    /// The shim really puts the pipes on fds 3 and 4: a stand-in "browser"
    /// echoes fd 3 to fd 4.
    #[tokio::test]
    async fn the_shim_maps_the_pipe_to_fds_3_and_4() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-chrome");
        std::fs::write(&script, "#!/bin/sh\nhead -c 6 <&3 >&4\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let spec = LaunchSpec {
            profile_dir: dir.path().join("profile"),
            headless: true,
        };
        let mut process = launch_chrome(&script, &spec).unwrap();
        process.writer.write_all(b"hello\0").await.unwrap();
        process.writer.flush().await.unwrap();
        let mut got = Vec::new();
        process.reader.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"hello\0");
        let status = process.child.unwrap().wait().await.unwrap();
        assert!(status.success());
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join("profile"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
