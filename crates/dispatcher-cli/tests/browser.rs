//! `dispatch browser`: install/uninstall into a temp HOME, consent in a
//! temp browser.toml, and the native host speaking native messaging on
//! stdio. No browser, no daemon, no keychain.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;

use assert_cmd::Command;
use dispatcher_browser::wire::{builtin_extension_ids, extension_origin};
use predicates::prelude::*;
use serde_json::Value;

const EXTENSION_ID: &str = "iomjdcjlfinnfpgcgbhglkopkcahgiok";

fn env(cmd: &mut std::process::Command, dir: &Path) {
    cmd.current_dir(dir)
        .env_remove("DISPATCHER_SOCKET")
        .env_remove("RUST_LOG")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("DISPATCHER_EXTENSION_IDS")
        .env_remove("DISPATCHER_AGENT_BROWSING")
        .env("HOME", dir.join("home"))
        .env("NO_COLOR", "1")
        .env("DISPATCHER_SECRETS", "memory")
        .env("DISPATCHER_BROWSER_CONFIG", dir.join("browser.toml"))
        .env("DISPATCHER_MCP_CONFIG", dir.join("mcp.toml"));
}

fn dispatch(dir: &Path, args: &[&str]) -> Command {
    let mut std_cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("dispatch"));
    // Run as the user, whatever harness runs the tests.
    for var in dispatcher_cli::agent_caller::DETECTION_VARS {
        std_cmd.env_remove(var);
    }
    env(&mut std_cmd, dir);
    std_cmd
        .arg("--no-daemon")
        .arg("--socket")
        .arg(dir.join("d.sock"))
        .args(args);
    let mut cmd = Command::from_std(std_cmd);
    cmd.timeout(Duration::from_secs(60));
    cmd
}

fn chrome_manifest(home: &Path) -> std::path::PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Google/Chrome/NativeMessagingHosts/rs.dispatche.dispatcher.json")
    } else {
        home.join(".config/google-chrome/NativeMessagingHosts/rs.dispatche.dispatcher.json")
    }
}

#[test]
fn install_writes_the_host_manifest_and_uninstall_removes_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let extra = "abcdefghijklmnopabcdefghijklmnop";
    dispatch(
        dir.path(),
        &[
            "browser",
            "install",
            "--browser",
            "chrome",
            "--extension-id",
            extra,
        ],
    )
    .assert()
    .success()
    .stdout(predicate::str::contains("chrome"))
    .stderr(predicate::str::contains("Load unpacked"));

    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(chrome_manifest(&home)).unwrap()).unwrap();
    assert_eq!(manifest["name"], "rs.dispatche.dispatcher");
    assert_eq!(manifest["type"], "stdio");
    let mut expected: Vec<String> = builtin_extension_ids().map(extension_origin).collect();
    expected.push(format!("chrome-extension://{extra}/"));
    assert_eq!(manifest["allowed_origins"], serde_json::json!(expected));
    assert_eq!(
        manifest["allowed_origins"][0],
        format!("chrome-extension://{EXTENSION_ID}/")
    );
    let wrapper = Path::new(manifest["path"].as_str().unwrap());
    let script = std::fs::read_to_string(wrapper).unwrap();
    assert!(script.contains("browser native-host"), "{script}");
    assert!(
        script.contains(&dir.path().join("d.sock").display().to_string()),
        "{script}"
    );
    // The extra id is trusted by the daemon too.
    let config = std::fs::read_to_string(dir.path().join("browser.toml")).unwrap();
    assert!(config.contains(extra), "{config}");

    dispatch(dir.path(), &["browser", "install", "--print"])
        .assert()
        .success()
        .stdout(predicate::str::contains("exec '"));

    dispatch(dir.path(), &["browser", "uninstall"])
        .assert()
        .success()
        .stdout(predicate::str::contains("removed"));
    assert!(!chrome_manifest(&home).exists());
    assert!(!wrapper.exists());

    dispatch(
        dir.path(),
        &["browser", "install", "--extension-id", "nope"],
    )
    .assert()
    .code(2);
}

#[test]
fn install_reads_extra_extension_ids_from_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let (a, b) = (
        "abcdefghijklmnopabcdefghijklmnop",
        "ponmlkjihgfedcbaponmlkjihgfedcba",
    );
    dispatch(dir.path(), &["browser", "install", "--browser", "chrome"])
        .env("DISPATCHER_EXTENSION_IDS", format!("{a}, {b}"))
        .assert()
        .success()
        .stdout(predicate::str::contains(format!("{a} (now trusted")))
        .stdout(predicate::str::contains(format!("{b} (now trusted")));
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(chrome_manifest(&home)).unwrap()).unwrap();
    let origins = manifest["allowed_origins"].as_array().unwrap();
    assert_eq!(origins[0], format!("chrome-extension://{EXTENSION_ID}/"));
    for id in [a, b] {
        assert!(
            origins.contains(&Value::from(format!("chrome-extension://{id}/"))),
            "{origins:?}"
        );
    }
    let config = std::fs::read_to_string(dir.path().join("browser.toml")).unwrap();
    assert!(config.contains(a) && config.contains(b), "{config}");
}

#[test]
fn consent_is_written_to_browser_toml() {
    let dir = tempfile::tempdir().unwrap();
    dispatch(
        dir.path(),
        &["browser", "cookies", "allow", "https://Example.com/x"],
    )
    .assert()
    .success()
    .stdout(predicate::str::contains("example.com: cookie sync"));
    dispatch(dir.path(), &["browser", "in-page", "allow", "example.com"])
        .assert()
        .success()
        .stdout(predicate::str::contains("cookie sync, in-page requests"));
    let out = dispatch(dir.path(), &["browser", "domains", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let domains: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(domains["domains"][0]["domain"], "example.com");
    assert_eq!(domains["domains"][0]["in_page"], true);

    dispatch(dir.path(), &["browser", "cookies", "revoke", "example.com"])
        .assert()
        .success()
        .stdout(predicate::str::contains("deleted the stored cookies"));
    dispatch(dir.path(), &["browser", "cookies", "allow", "not a domain"])
        .assert()
        .code(2);
}

#[test]
fn status_and_capture_without_a_daemon_explain_what_to_do() {
    let dir = tempfile::tempdir().unwrap();
    dispatch(dir.path(), &["browser", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("extension  not connected"))
        .stderr(predicate::str::contains("dispatch daemon start"));
    dispatch(dir.path(), &["browser", "capture", "start"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("not connected"))
        .stderr(predicate::str::contains("dispatch daemon start"));
    dispatch(dir.path(), &["browser", "native-host"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("dispatch browser install"));
}

#[test]
fn native_host_speaks_native_messaging_and_waits_for_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("dispatch"));
    // Run as the user, whatever harness runs the tests.
    for var in dispatcher_cli::agent_caller::DETECTION_VARS {
        cmd.env_remove(var);
    }
    env(&mut cmd, dir.path());
    let mut child = cmd
        .arg("--socket")
        .arg(dir.path().join("d.sock"))
        .args([
            "browser",
            "native-host",
            &format!("chrome-extension://{EXTENSION_ID}/"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut len = [0u8; 4];
        stdout.read_exact(&mut len).unwrap();
        let mut body = vec![0u8; u32::from_ne_bytes(len) as usize];
        stdout.read_exact(&mut body).unwrap();
        tx.send(body).unwrap();
    });
    let frame = rx.recv_timeout(Duration::from_secs(30)).expect("a frame");
    let message: Value = serde_json::from_slice(&frame).unwrap();
    assert_eq!(message["type"], "bridge");
    assert_eq!(message["state"], "waiting");
    assert!(message["detail"].as_str().unwrap().contains("not running"));

    // A frame from "Chrome", then Chrome closes the port: the host exits.
    let mut stdin = child.stdin.take().unwrap();
    let body = br#"{"type":"hello","protocol":1}"#;
    stdin.write_all(&(body.len() as u32).to_ne_bytes()).unwrap();
    stdin.write_all(body).unwrap();
    drop(stdin);
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || done_tx.send(child.wait()).unwrap());
    let status = done_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the native host exits when Chrome closes stdin")
        .unwrap();
    assert!(status.success(), "{status:?}");
}

/// `dispatch` with agent browsing (parked, off by default) turned on.
fn dispatch_browsing(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = dispatch(dir, args);
    cmd.env("DISPATCHER_AGENT_BROWSING", "1");
    cmd
}

#[test]
fn agent_browsing_is_parked_by_default() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        &["browser", "session", "list"][..],
        &["browser", "snapshot"],
        &["browser", "session", "start", "--headless"],
    ] {
        dispatch(dir.path(), args)
            .assert()
            .code(2)
            .stderr(predicate::str::contains("agent_browsing = true"));
    }
    // Neither in `browser --help` nor in `browser status`.
    let help = dispatch(dir.path(), &["browser", "--help"])
        .assert()
        .success();
    let help = String::from_utf8_lossy(&help.get_output().stdout).into_owned();
    for hidden in ["session", "navigate", "eval", "screenshot", "page-auth"] {
        assert!(!help.contains(hidden), "{hidden} in:\n{help}");
    }
    dispatch(dir.path(), &["browser", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("sessions").not());
    let actions = dispatch(dir.path(), &["actions", "list"])
        .assert()
        .success();
    let actions = String::from_utf8_lossy(&actions.get_output().stdout).into_owned();
    assert!(!actions.contains("browser.eval"), "{actions}");
}

#[test]
fn browser_sessions_explain_what_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    dispatch_browsing(dir.path(), &["browser", "session", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("no browser session"));
    dispatch_browsing(dir.path(), &["browser", "snapshot"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("browser.session.start"));
    dispatch_browsing(dir.path(), &["browser", "session", "start", "--headless"])
        .env("DISPATCHER_CHROME", dir.path().join("no-such-chrome"))
        .env("DISPATCHER_BROWSER_DATA", dir.path().join("data"))
        .assert()
        .code(1)
        .stderr(predicate::str::contains("DISPATCHER_CHROME"));
    dispatch_browsing(dir.path(), &["browser", "navigate", "file:///etc/passwd"])
        .assert()
        .failure();
}

#[test]
fn page_auth_consent_is_written_to_browser_toml() {
    let dir = tempfile::tempdir().unwrap();
    dispatch_browsing(
        dir.path(),
        &["browser", "page-auth", "allow", "youtube.com"],
    )
    .assert()
    .success()
    .stdout(predicate::str::contains("youtube.com: page auth borrowing"));
    let text = std::fs::read_to_string(dir.path().join("browser.toml")).unwrap();
    assert!(text.contains("page_auth = true"), "{text}");
    dispatch(
        dir.path(),
        &["browser", "page-auth", "revoke", "youtube.com"],
    )
    .assert()
    .success()
    .stdout(predicate::str::contains("nothing allowed"));
}

#[test]
fn consents_list_and_answering_is_for_the_user() {
    let dir = tempfile::tempdir().unwrap();
    // Embedded: the popup's consents live in the daemon.
    dispatch(dir.path(), &["browser", "consents"])
        .assert()
        .success()
        .stdout(predicate::str::contains("no consent changes here"));
    let out = dispatch(dir.path(), &["browser", "consents", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let out: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(out["consents"], serde_json::json!([]));
    // An unknown id: nothing pending.
    dispatch(dir.path(), &["browser", "consents", "allow", "nope"])
        .assert()
        .code(2);
    // A coding agent can't confirm a consent (approval.* is the user's).
    dispatch(dir.path(), &["browser", "consents", "allow", "nope"])
        .env("DISPATCHER_CALLER", "agent")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("only you can answer approvals"));
}
