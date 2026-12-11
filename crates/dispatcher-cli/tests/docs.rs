//! `dispatch docs export` writes valid, deterministic JSON.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use assert_cmd::Command;
use serde_json::Value;

fn export(out: &Path) {
    Command::cargo_bin("dispatch")
        .unwrap()
        .args(["--no-daemon", "docs", "export", "--out"])
        .arg(out)
        .env("DISPATCHER_SECRETS", "env")
        .assert()
        .success();
}

fn read(path: &Path) -> (String, Value) {
    let text = std::fs::read_to_string(path).unwrap();
    let value = serde_json::from_str(&text).unwrap();
    (text, value)
}

#[test]
fn export_writes_valid_deterministic_json() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    export(first.path());
    export(second.path());

    let files = [
        "actions.json",
        "cli.json",
        "schemas/manifest.json",
        "schemas/request.json",
        "schemas/environment.json",
        "schemas/local.json",
    ];
    for file in files {
        let (a, _) = read(&first.path().join(file));
        let (b, _) = read(&second.path().join(file));
        assert_eq!(a, b, "{file} differs between runs");
    }

    let (_, actions) = read(&first.path().join("actions.json"));
    let ids: Vec<&str> = actions
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"request.send"));
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(ids, sorted, "actions are sorted by id");

    let (_, cli) = read(&first.path().join("cli.json"));
    assert_eq!(cli["name"], "dispatch");

    let (_, request) = read(&first.path().join("schemas/request.json"));
    assert_eq!(request["$id"], "https://dispatche.rs/schema/request.json");
    assert_eq!(request["type"], "object");
}
