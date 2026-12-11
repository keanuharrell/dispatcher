//! `dispatch containers` and `dispatch images` against a wiremock'd Docker
//! Engine API, configured as the only engine through a temp
//! `containers.toml` (`DISPATCHER_CONTAINERS_CONFIG`, `discover = false`),
//! with `--no-daemon` and a temp `HOME`: no real engine is ever touched.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::time::Duration;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::{Value, json};
use wiremock::matchers::{method, path_regex, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Harness {
    dir: tempfile::TempDir,
    server: MockServer,
    runtime: tokio::runtime::Runtime,
}

impl Harness {
    fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let server = runtime.block_on(MockServer::start());
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("containers.toml"),
            format!(
                "default = \"mock\"\ndiscover = false\n[engines.mock]\nhost = \"{}\"\n",
                server.uri()
            ),
        )
        .unwrap();
        Self {
            dir,
            server,
            runtime,
        }
    }

    fn mock(&self, mock: Mock) {
        self.runtime.block_on(mock.mount(&self.server));
    }

    fn dispatch(&self, args: &[&str]) -> Command {
        dispatch_in(self.dir.path(), args)
    }
}

fn dispatch_in(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::cargo_bin("dispatch").unwrap();
    cmd.current_dir(dir)
        .env_remove("DISPATCHER_SOCKET")
        .env_remove("RUST_LOG")
        .env_remove("DOCKER_HOST")
        .env_remove("DOCKER_CONTEXT")
        .env("HOME", dir)
        .env("NO_COLOR", "1")
        .env("DISPATCHER_SECRETS", "env")
        .env("DISPATCHER_MCP_CONFIG", dir.join("mcp.toml"))
        .env("DISPATCHER_CONTAINERS_CONFIG", dir.join("containers.toml"))
        .arg("--no-daemon")
        .arg("--socket")
        .arg(dir.join("unused.sock"))
        .args(args)
        .timeout(Duration::from_secs(60));
    cmd
}

fn api(rest: &str) -> wiremock::matchers::PathRegexMatcher {
    path_regex(format!(r"^(/v[0-9.]+)?{rest}$"))
}

fn frame(stream: u8, text: &str) -> Vec<u8> {
    let mut out = vec![stream, 0, 0, 0];
    out.extend_from_slice(&u32::try_from(text.len()).unwrap().to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    out
}

fn inspect_doc(state: &str) -> Value {
    json!({
        "Id": "abc123def4567890", "Name": "/web",
        "State": {"Status": state, "Running": state == "running"},
        "Config": {"Image": "nginx", "Env": ["PATH=/bin", "DB_PASSWORD=hunter2"], "Tty": false}
    })
}

fn web(h: &Harness) {
    h.mock(
        Mock::given(method("GET"))
            .and(api("/containers/web/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(inspect_doc("running"))),
    );
}

#[test]
fn ls_prints_a_table_and_json() {
    let h = Harness::new();
    h.mock(
        Mock::given(method("GET"))
            .and(api("/containers/json"))
            .and(query_param("all", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "Id": "abc123def4567890", "Names": ["/web"], "Image": "nginx:1.27",
                "Command": "nginx", "Created": 1, "State": "running", "Status": "Up 5 minutes",
                "Ports": [{"IP": "0.0.0.0", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"}],
                "Labels": {}
            }]))),
    );
    h.dispatch(&["containers", "ls", "-a"])
        .assert()
        .success()
        .stdout(predicate::str::contains("CONTAINER ID"))
        .stdout(predicate::str::contains("abc123def456  web"))
        .stdout(predicate::str::contains("8080->80/tcp"));
    let out = h
        .dispatch(&["containers", "ls", "-a", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let out: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(out["engine"], "mock");
    assert_eq!(out["containers"][0]["name"], "web");
}

#[test]
fn inspect_masks_and_unknown_is_exit_2() {
    let h = Harness::new();
    web(&h);
    h.mock(
        Mock::given(method("GET"))
            .and(api("/containers/ghost/json"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(json!({"message": "No such container: ghost"})),
            ),
    );
    h.dispatch(&["containers", "inspect", "web"])
        .assert()
        .success()
        .stdout(predicate::str::contains("DB_PASSWORD=••••"))
        .stdout(predicate::str::contains("hunter2").not());
    h.dispatch(&["containers", "inspect", "ghost"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("No such container: ghost"));
    h.dispatch(&["containers", "ls", "--engine", "nope"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("known engines: mock"));
}

#[test]
fn stop_and_rm_with_conflict() {
    let h = Harness::new();
    web(&h);
    h.mock(
        Mock::given(method("POST"))
            .and(api("/containers/abc123def4567890/stop"))
            .and(query_param("t", "2"))
            .respond_with(ResponseTemplate::new(204)),
    );
    h.mock(
        Mock::given(method("DELETE"))
            .and(api("/containers/abc123def4567890"))
            .and(query_param("force", "false"))
            .respond_with(ResponseTemplate::new(409).set_body_json(
                json!({"message": "cannot remove container \"/web\": container is running"}),
            )),
    );
    h.mock(
        Mock::given(method("DELETE"))
            .and(api("/containers/abc123def4567890"))
            .and(query_param("force", "true"))
            .respond_with(ResponseTemplate::new(204)),
    );
    // After the stop, the action re-inspects by full id.
    h.mock(
        Mock::given(method("GET"))
            .and(api("/containers/abc123def4567890/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(inspect_doc("exited"))),
    );
    h.dispatch(&["containers", "stop", "-t", "2", "web"])
        .assert()
        .success()
        .stdout("web  exited\n");
    h.dispatch(&["containers", "rm", "web"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("force"));
    h.dispatch(&["containers", "rm", "-f", "web"])
        .assert()
        .success()
        .stdout("web\n");
}

#[test]
fn logs_snapshot_and_follow() {
    let h = Harness::new();
    web(&h);
    let mut body = frame(1, "hello\n");
    body.extend(frame(2, "oops\n"));
    h.mock(
        Mock::given(method("GET"))
            .and(api("/containers/web/logs"))
            .and(query_param("tail", "5"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/vnd.docker.multiplexed-stream")
                    .set_body_bytes(body.clone()),
            ),
    );
    h.dispatch(&["containers", "logs", "-n", "5", "web"])
        .assert()
        .success()
        .stdout("hello\n")
        .stderr("oops\n");

    // A follow whose stream ends (the container stopped) ends the command.
    h.mock(
        Mock::given(method("GET"))
            .and(api("/containers/web/logs"))
            .and(query_param("follow", "true"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/vnd.docker.multiplexed-stream")
                    .set_body_bytes(body),
            ),
    );
    h.dispatch(&["containers", "logs", "-f", "--json", "web"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            r#"{"stream":"stdout","text":"hello"}"#,
        ))
        .stdout(predicate::str::contains(
            r#"{"stream":"stderr","text":"oops"}"#,
        ));
}

#[test]
fn engines_and_images() {
    let h = Harness::new();
    h.mock(
        Mock::given(method("GET"))
            .and(api("/version"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Version": "28.1.0", "ApiVersion": "1.49", "Os": "linux", "Arch": "arm64",
                "Components": [{"Name": "Engine", "Version": "28.1.0"}]
            }))),
    );
    h.dispatch(&["containers", "engines"])
        .assert()
        .success()
        .stdout(predicate::str::contains("mock *"))
        .stdout(predicate::str::contains("up 28.1.0"));

    h.mock(
        Mock::given(method("GET"))
            .and(api("/images/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "Id": "sha256:0123456789abcdef", "ParentId": "", "RepoTags": ["redis:7"],
                "RepoDigests": [], "Created": 1, "Size": 1500000, "SharedSize": -1,
                "Labels": {}, "Containers": 0
            }]))),
    );
    h.dispatch(&["images", "ls"])
        .assert()
        .success()
        .stdout(predicate::str::contains("redis:7  0123456789ab  1.5 MB"));

    let progress = [
        json!({"status": "Downloading", "id": "aaaaaaaaaaaa", "progressDetail": {"current": 5, "total": 10}}),
        json!({"status": "Pull complete", "id": "aaaaaaaaaaaa"}),
        json!({"status": "Status: Downloaded newer image for redis:latest"}),
    ]
    .iter()
    .map(|v| format!("{v}\r\n"))
    .collect::<String>();
    h.mock(
        Mock::given(method("POST"))
            .and(api("/images/create"))
            .and(query_param("fromImage", "redis:latest"))
            .respond_with(ResponseTemplate::new(200).set_body_string(progress)),
    );
    h.dispatch(&["images", "pull", "redis"])
        .assert()
        .success()
        .stdout("redis:latest\n")
        .stderr(predicate::str::contains("Downloaded newer image"));
}

#[test]
fn no_engine_is_exit_1_with_a_hint() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("containers.toml"), "discover = false\n").unwrap();
    dispatch_in(dir.path(), &["containers", "ls"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no container engine found"))
        .stderr(predicate::str::contains("dispatch containers engines"));
    dispatch_in(dir.path(), &["containers", "engines"])
        .assert()
        .success()
        .stderr(predicate::str::contains("no container engines found"));
}
