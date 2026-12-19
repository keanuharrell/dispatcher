//! Build identity: which build of a product a process is, so a client can
//! tell that the daemon it reached was started by another build (an older
//! CLI before an upgrade) and replace it (ARCHITECTURE.md §2b,
//! "Upgrades").
//!
//! A build id is, in order of preference:
//! - `<commit>`: a release build (see `build.rs` for how the release
//!   workflow marks one) from a clean checkout (12 hex digits);
//! - `<commit>-dirty-<fp>` or `<commit>-dev-<fp>`: any other build from a
//!   checkout. The commit alone can't tell two local builds apart (the dirty
//!   flag can be stale), so the executable's fingerprint is appended;
//! - `exe-<fp>`: a build without git (a source tarball).
//!
//! `<fp>` is a hash of the executable file's size and modification time,
//! computed at run time, so two processes started from the same file agree
//! and a replaced file gets a new one.
//!
//! The version is the [`AppIdentity::version`]. In debug builds only, the
//! identity's [`test_build_id_env`](AppIdentity::test_build_id_env) and
//! [`test_version_env`](AppIdentity::test_version_env) override the id and
//! the version, so tests can run "two builds" from one binary. Release
//! builds ignore them.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub use crate::dispatcher_identity::{TEST_BUILD_ID_ENV, TEST_VERSION_ENV};
use crate::identity::AppIdentity;
use crate::wire::ServerInfo;

/// The commit this crate was built from (`build.rs`); empty without git.
const GIT_COMMIT: &str = env!("BUILD_GIT_COMMIT");
/// `1` if the tree had uncommitted changes when `build.rs` last ran.
const GIT_DIRTY: &str = env!("BUILD_GIT_DIRTY");
/// `1` for builds made by the release workflow.
const RELEASE: &str = env!("BUILD_RELEASE");

/// One build of a product: its version, its build id and the executable it
/// runs from (or would start the daemon from).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BuildInfo {
    pub version: String,
    pub build_id: String,
    /// `None` if it couldn't be determined.
    pub exe: Option<PathBuf>,
    /// [`fingerprint`] of `exe` when this was computed. If the file's
    /// fingerprint differs now, it was replaced since: this build is itself
    /// stale and must not replace any daemon ([`freshness`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_fingerprint: Option<String>,
}

impl BuildInfo {
    /// This process's build of `identity`, for the running executable.
    /// Computed once, on the first call, so a long-running process (an MCP
    /// proxy) keeps the build it started with even after an upgrade
    /// replaces its binary. Call it early. A process has one identity: a
    /// call for another one than the first is computed afresh each time.
    pub fn current_for(identity: &AppIdentity) -> Self {
        static CURRENT: std::sync::OnceLock<(AppIdentity, BuildInfo)> = std::sync::OnceLock::new();
        let (first, build) = CURRENT.get_or_init(|| {
            (
                *identity,
                Self::for_exe_with(identity, std::env::current_exe().ok()),
            )
        });
        if first == identity {
            build.clone()
        } else {
            Self::for_exe_with(identity, std::env::current_exe().ok())
        }
    }

    /// The build of `identity` from this source tree as installed at `exe`
    /// (whose fingerprint goes into a non-release id).
    pub fn for_exe_with(identity: &AppIdentity, exe: Option<PathBuf>) -> Self {
        Self {
            version: version(identity),
            build_id: build_id(identity, exe.as_deref()),
            exe_fingerprint: exe.as_deref().and_then(fingerprint),
            exe,
        }
    }

    /// Whether `exe` was replaced (or removed) since this was computed.
    pub fn is_stale(&self) -> bool {
        match (&self.exe, &self.exe_fingerprint) {
            (Some(exe), Some(then)) => fingerprint(exe).as_ref() != Some(then),
            _ => false,
        }
    }

    /// `<version>+<build id>`, for messages.
    pub fn label(&self) -> String {
        format!("{}+{}", self.version, self.build_id)
    }
}

/// This build's version: the identity's, or its
/// [`test_version_env`](AppIdentity::test_version_env) in a debug build.
pub fn version(identity: &AppIdentity) -> String {
    test_override(&identity.test_version_env()).unwrap_or_else(|| identity.version.to_owned())
}

/// The build id of this source tree as installed at `exe` (see the module
/// docs), or the identity's
/// [`test_build_id_env`](AppIdentity::test_build_id_env) in a debug build.
pub fn build_id(identity: &AppIdentity, exe: Option<&Path>) -> String {
    if let Some(id) = test_override(&identity.test_build_id_env()) {
        return id;
    }
    let fp = || {
        exe.and_then(fingerprint)
            .unwrap_or_else(|| "unknown".into())
    };
    if GIT_COMMIT.is_empty() {
        return format!("exe-{}", fp());
    }
    if GIT_DIRTY == "1" {
        format!("{GIT_COMMIT}-dirty-{}", fp())
    } else if RELEASE != "1" || cfg!(debug_assertions) {
        format!("{GIT_COMMIT}-dev-{}", fp())
    } else {
        GIT_COMMIT.to_owned()
    }
}

#[cfg(debug_assertions)]
fn test_override(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

#[cfg(not(debug_assertions))]
fn test_override(_name: &str) -> Option<String> {
    None
}

/// 12 hex digits of an FNV-1a hash of the file's size and modification
/// time. `None` if the file can't be read.
pub fn fingerprint(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in meta
        .len()
        .to_le_bytes()
        .into_iter()
        .chain(mtime.to_le_bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Some(format!("{:012x}", hash & 0xffff_ffff_ffff))
}

/// How a daemon's build relates to the client's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// The same build.
    Current,
    /// Older than the client: replace it when it is idle.
    Outdated,
    /// A newer version than the client (an old CLI still on `PATH`).
    /// Never replaced.
    Newer,
    /// Another build of the same version that isn't provably older (for
    /// example a second install whose binary is newer than ours). Never
    /// replaced.
    Unordered,
}

/// Compares the daemon in `server` with the local build. The rule
/// (ARCHITECTURE.md §2b, "Upgrades"):
///
/// 1. Same build id: [`Freshness::Current`]. Otherwise, if the local build
///    [is stale](BuildInfo::is_stale) (its binary was replaced since it
///    started, so it is the old one): [`Freshness::Unordered`], never
///    replaced.
/// 2. Different versions: the lower one is older.
/// 3. Same version, different (or missing) build id: the daemon is
///    [`Freshness::Outdated`] if it doesn't report its executable (a daemon
///    from before build ids), if that executable is gone, if it is the same
///    file as ours (so it was replaced since the daemon started), or if it is
///    older than ours. Otherwise [`Freshness::Unordered`].
pub fn freshness(local: &BuildInfo, server: &ServerInfo) -> Freshness {
    if server.build_id.as_deref() == Some(local.build_id.as_str()) {
        return Freshness::Current;
    }
    if local.is_stale() {
        return Freshness::Unordered;
    }
    match compare_versions(&server.version, &local.version) {
        Some(Ordering::Less) => return Freshness::Outdated,
        Some(Ordering::Greater) => return Freshness::Newer,
        // Unparseable versions: fall back to the executables.
        Some(Ordering::Equal) | None => {}
    }
    let Some(theirs) = &server.exe else {
        return Freshness::Outdated;
    };
    let Ok(their_meta) = std::fs::metadata(theirs) else {
        return Freshness::Outdated;
    };
    let Some(ours) = &local.exe else {
        return Freshness::Unordered;
    };
    let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if canonical(theirs) == canonical(ours) {
        return Freshness::Outdated;
    }
    let our_mtime = std::fs::metadata(ours).and_then(|m| m.modified()).ok();
    match (their_meta.modified().ok(), our_mtime) {
        (Some(theirs), Some(ours)) if theirs < ours => Freshness::Outdated,
        _ => Freshness::Unordered,
    }
}

/// Orders `MAJOR.MINOR.PATCH[-pre][+build]` versions by semver precedence:
/// a pre-release sorts before its release, and pre-release identifiers
/// compare numerically when numeric (`rc.9 < rc.10`), numeric before
/// alphanumeric, a shorter list first. `None` if either doesn't parse.
pub fn compare_versions(a: &str, b: &str) -> Option<Ordering> {
    fn parse(v: &str) -> Option<([u64; 3], Option<&str>)> {
        let v = v.split('+').next()?;
        let (core, pre) = match v.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (v, None),
        };
        let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
        let triple = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some((triple, pre))
    }
    fn identifier(a: &str, b: &str) -> Ordering {
        match (a.parse::<u64>(), b.parse::<u64>()) {
            (Ok(a), Ok(b)) => a.cmp(&b),
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => a.cmp(b),
        }
    }
    fn pre_release(a: &str, b: &str) -> Ordering {
        let mut a = a.split('.');
        let mut b = b.split('.');
        loop {
            match (a.next(), b.next()) {
                (None, None) => return Ordering::Equal,
                (None, Some(_)) => return Ordering::Less,
                (Some(_), None) => return Ordering::Greater,
                (Some(x), Some(y)) => match identifier(x, y) {
                    Ordering::Equal => {}
                    other => return other,
                },
            }
        }
    }
    let (a_core, a_pre) = parse(a)?;
    let (b_core, b_pre) = parse(b)?;
    Some(a_core.cmp(&b_core).then_with(|| match (a_pre, b_pre) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => pre_release(a, b),
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::fs;
    use std::time::{Duration, SystemTime};

    use super::*;

    fn server(version: &str, build_id: Option<&str>, exe: Option<&Path>) -> ServerInfo {
        ServerInfo {
            name: "dispatcher".into(),
            version: version.into(),
            pid: 1,
            build_id: build_id.map(str::to_owned),
            exe: exe.map(Path::to_path_buf),
        }
    }

    fn local(version: &str, build_id: &str, exe: Option<&Path>) -> BuildInfo {
        BuildInfo {
            version: version.into(),
            build_id: build_id.into(),
            exe: exe.map(Path::to_path_buf),
            exe_fingerprint: exe.and_then(fingerprint),
        }
    }

    fn file_with_mtime(path: &Path, secs_ago: u64) {
        fs::write(path, b"bin").unwrap();
        let time = SystemTime::now() - Duration::from_secs(secs_ago);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    #[test]
    fn versions_order() {
        assert_eq!(compare_versions("0.1.0", "0.1.0"), Some(Ordering::Equal));
        assert_eq!(compare_versions("0.1.0", "0.1.1"), Some(Ordering::Less));
        assert_eq!(compare_versions("0.10.0", "0.9.9"), Some(Ordering::Greater));
        assert_eq!(
            compare_versions("1.0.0-rc.1", "1.0.0"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0+abc", "1.0.0+def"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_versions("1.0.0-rc.9", "1.0.0-rc.10"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-alpha", "1.0.0-alpha.1"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-alpha.1", "1.0.0-alpha.beta"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-beta.2", "1.0.0-beta.11"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-rc.1", "1.0.0-beta.11"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_versions("1.0.0-rc.1", "1.0.0-rc.1"),
            Some(Ordering::Equal)
        );
        assert_eq!(compare_versions("1.0", "1.0.0"), None);
        assert_eq!(compare_versions("x", "1.0.0"), None);
    }

    #[test]
    fn same_build_is_current() {
        let s = server("0.1.0", Some("abc"), None);
        assert_eq!(
            freshness(&local("0.1.0", "abc", None), &s),
            Freshness::Current
        );
    }

    #[test]
    fn version_decides_first() {
        let l = local("0.2.0", "new", None);
        assert_eq!(
            freshness(&l, &server("0.1.0", Some("old"), None)),
            Freshness::Outdated
        );
        assert_eq!(
            freshness(&l, &server("0.3.0", Some("x"), None)),
            Freshness::Newer
        );
        // A daemon from before build ids, of a newer version, is still newer.
        assert_eq!(
            freshness(&l, &server("0.3.0", None, None)),
            Freshness::Newer
        );
    }

    #[test]
    fn legacy_daemon_of_the_same_version_is_outdated() {
        let l = local("0.1.0", "new", None);
        assert_eq!(
            freshness(&l, &server("0.1.0", None, None)),
            Freshness::Outdated
        );
    }

    #[test]
    fn same_version_falls_back_to_the_executables() {
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join("ours");
        let older = dir.path().join("older");
        let newer = dir.path().join("newer");
        file_with_mtime(&ours, 100);
        file_with_mtime(&older, 1000);
        file_with_mtime(&newer, 10);
        let l = local("0.1.0", "b", Some(&ours));

        // Gone (replaced by an upgrade, or a deleted Cellar version).
        let gone = dir.path().join("gone");
        assert_eq!(
            freshness(&l, &server("0.1.0", Some("a"), Some(&gone))),
            Freshness::Outdated
        );
        // Same file as ours: it was replaced after the daemon started.
        assert_eq!(
            freshness(&l, &server("0.1.0", Some("a"), Some(&ours))),
            Freshness::Outdated
        );
        // Another install, older than ours.
        assert_eq!(
            freshness(&l, &server("0.1.0", Some("a"), Some(&older))),
            Freshness::Outdated
        );
        // Another install, newer than ours: never replaced.
        assert_eq!(
            freshness(&l, &server("0.1.0", Some("a"), Some(&newer))),
            Freshness::Unordered
        );
        // We don't know our own executable: can't tell.
        let blind = local("0.1.0", "b", None);
        assert_eq!(
            freshness(&blind, &server("0.1.0", Some("a"), Some(&older))),
            Freshness::Unordered
        );
    }

    /// A long-running client whose binary was replaced since it started is
    /// the old build: it never replaces a daemon, even one from "its" path.
    #[test]
    fn a_stale_local_build_never_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join("ours");
        file_with_mtime(&ours, 100);
        let l = local("0.1.0", "old", Some(&ours));
        assert!(!l.is_stale());
        let s = server("0.1.0", Some("new"), Some(&ours));
        assert_eq!(freshness(&l, &s), Freshness::Outdated);
        // The upgrade replaces the file under the running client.
        file_with_mtime(&ours, 10);
        assert!(l.is_stale());
        assert_eq!(freshness(&l, &s), Freshness::Unordered);
        // Even a lower version isn't replaced by a stale client.
        assert_eq!(
            freshness(&l, &server("0.0.9", Some("x"), None)),
            Freshness::Unordered
        );
    }

    #[cfg(unix)]
    #[test]
    fn same_file_through_a_link_is_the_same_executable() {
        // A Homebrew `bin/` link, retargeted by `brew upgrade`.
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join("ours");
        file_with_mtime(&ours, 100);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&ours, &link).unwrap();
        let l = local("0.1.0", "b", Some(&ours));
        assert_eq!(
            freshness(&l, &server("0.1.0", Some("a"), Some(&link))),
            Freshness::Outdated
        );
    }

    #[test]
    fn fingerprint_follows_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bin");
        file_with_mtime(&path, 100);
        let first = fingerprint(&path).unwrap();
        assert_eq!(first.len(), 12);
        assert_eq!(fingerprint(&path), Some(first.clone()));
        file_with_mtime(&path, 50);
        assert_ne!(fingerprint(&path).unwrap(), first);
        assert_eq!(fingerprint(&dir.path().join("missing")), None);
    }

    #[test]
    fn labels() {
        assert_eq!(local("0.1.0", "abc", None).label(), "0.1.0+abc");
        assert_eq!(server("0.1.0", None, None).label(), "0.1.0 (unknown build)");
        assert_eq!(server("0.1.0", Some("abc"), None).label(), "0.1.0+abc");
    }
}
