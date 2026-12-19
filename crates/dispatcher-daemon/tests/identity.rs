//! Dispatcher's daemon names and paths, pinned: the socket, lock, log and
//! token paths, and the environment variables that steer them. Each case
//! runs in a child copy of this test binary with a controlled environment
//! (tests can't change their own environment safely).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

use dispatcher_daemon::DaemonConfig;
use dispatcher_protocol::build_info::{TEST_BUILD_ID_ENV, TEST_VERSION_ENV};
use dispatcher_protocol::{
    BuildInfo, DISPATCHER, SOCKET_FILE, SOCKET_PATH_ENV, ServerConfig, default_socket_path,
};

/// Set in the child: which case to run.
const CASE_ENV: &str = "IDENTITY_TEST_CASE";

fn run_child(test: &str, case: &str, configure: impl FnOnce(&mut Command)) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CASE_ENV, case)
        .env_remove("DISPATCHER_SOCKET")
        .env_remove("DISPATCHER_TEST_BUILD_ID")
        .env_remove("DISPATCHER_TEST_VERSION")
        .env_remove("XDG_RUNTIME_DIR");
    configure(&mut command);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "case {case} failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn case() -> Option<String> {
    std::env::var(CASE_ENV).ok()
}

fn env_path(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).unwrap())
}

fn assert_siblings(socket: &Path) {
    let dir = socket.parent().unwrap();
    assert_eq!(
        dispatcher_daemon::lock_path(socket),
        dir.join("daemon.lock")
    );
    assert_eq!(dispatcher_daemon::log_path(socket), dir.join("daemon.log"));
    assert_eq!(
        dispatcher_daemon::mcp_token_path(socket),
        dir.join("mcp-token")
    );
    assert_eq!(
        dispatcher_browser::bridge_socket_path(socket),
        dir.join("daemon.browser.sock")
    );
}

#[test]
fn env_var_names() {
    assert_eq!(SOCKET_PATH_ENV, "DISPATCHER_SOCKET");
    assert_eq!(TEST_BUILD_ID_ENV, "DISPATCHER_TEST_BUILD_ID");
    assert_eq!(TEST_VERSION_ENV, "DISPATCHER_TEST_VERSION");
    assert_eq!(SOCKET_FILE, "daemon.sock");
    // Dispatcher's identity derives exactly these.
    assert_eq!(DISPATCHER.socket_env(), "DISPATCHER_SOCKET");
    assert_eq!(DISPATCHER.test_build_id_env(), "DISPATCHER_TEST_BUILD_ID");
    assert_eq!(DISPATCHER.test_version_env(), "DISPATCHER_TEST_VERSION");
    assert_eq!(DISPATCHER.socket_file, "daemon.sock");
    assert_eq!(DISPATCHER.daemon_thread_name(), "dispatcher-daemon");
    assert_eq!(DaemonConfig::new("/x/daemon.sock").identity, DISPATCHER);
}

#[test]
fn default_socket_and_siblings() {
    if case().as_deref() == Some("default") {
        let socket = default_socket_path().unwrap();
        let expected = if cfg!(target_os = "macos") {
            env_path("HOME").join("Library/Application Support/dispatcher/daemon.sock")
        } else {
            env_path("XDG_RUNTIME_DIR").join("dispatcher/daemon.sock")
        };
        assert_eq!(socket, expected);
        assert_siblings(&socket);
        assert_eq!(DISPATCHER.default_socket_path().unwrap(), expected);
        let config = DaemonConfig::from_env_for(DISPATCHER).unwrap();
        assert_eq!(config.socket, expected);
        assert_eq!(config.lock_path(), expected.with_file_name("daemon.lock"));
        assert_eq!(config.log_path(), expected.with_file_name("daemon.log"));
        return;
    }
    // Short enough that the preferred path fits a socket address.
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let run = tempfile::tempdir_in("/tmp").unwrap();
    run_child("default_socket_and_siblings", "default", |c| {
        c.env("HOME", home.path())
            .env("XDG_RUNTIME_DIR", run.path());
    });
}

#[test]
fn explicit_socket() {
    if case().as_deref() == Some("explicit") {
        assert_eq!(
            default_socket_path().unwrap(),
            PathBuf::from("/x/custom/d.sock")
        );
        assert_eq!(
            DISPATCHER.default_socket_path().unwrap(),
            PathBuf::from("/x/custom/d.sock")
        );
        return;
    }
    run_child("explicit_socket", "explicit", |c| {
        c.env("DISPATCHER_SOCKET", "/x/custom/d.sock");
    });
}

#[test]
fn temp_fallback() {
    if case().as_deref() == Some("fallback") {
        let socket = default_socket_path().unwrap();
        assert_eq!(
            socket,
            env_path("TMPDIR").join("dispatcher-tester/daemon.sock")
        );
        assert_siblings(&socket);
        assert_eq!(DISPATCHER.default_socket_path().unwrap(), socket);
        return;
    }
    let long = format!("/nonexistent/{}", "a".repeat(120));
    let tmp = tempfile::tempdir().unwrap();
    run_child("temp_fallback", "fallback", |c| {
        c.env("HOME", &long)
            .env("XDG_RUNTIME_DIR", &long)
            .env("USER", "tester")
            .env("TMPDIR", tmp.path());
    });
}

#[test]
fn test_build_overrides_and_server_name() {
    if case().as_deref() == Some("build") {
        let build = BuildInfo::current_for(&DISPATCHER);
        if cfg!(debug_assertions) {
            assert_eq!(build.build_id, "pinned-build");
            assert_eq!(build.version, "9.8.7");
        }
        let config = ServerConfig::new(&DISPATCHER);
        assert_eq!(config.server_name, "dispatcher");
        let explicit = ServerConfig::new(&DISPATCHER);
        assert_eq!(explicit.server_name, "dispatcher");
        assert_eq!(explicit.build_id, config.build_id);
        assert_eq!(explicit.server_version, config.server_version);
        assert_eq!(BuildInfo::current_for(&DISPATCHER), build);
        assert_eq!(config.build_id.as_deref(), Some(build.build_id.as_str()));
        assert_eq!(config.server_version, build.version);
        return;
    }
    run_child("test_build_overrides_and_server_name", "build", |c| {
        c.env("DISPATCHER_TEST_BUILD_ID", "pinned-build")
            .env("DISPATCHER_TEST_VERSION", "9.8.7");
    });
}
