//! `DockerEngine` against a wiremock'd Docker Engine API over plain HTTP:
//! request shapes (paths, query parameters) and how answers and errors are
//! mapped. `exec` needs an HTTP upgrade wiremock can't serve; it is covered
//! by the fake engine and `real_engine` below.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use dispatcher_containers::{
    ContainerEngine, DockerEngine, EngineErrorKind, ExecSpec, ListFilter, LogOptions, LogStream,
};
use futures::StreamExt;
use serde_json::json;
use wiremock::matchers::{method, path_regex, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Matches `/vX.Y<rest>` or `<rest>`.
fn api(rest: &str) -> wiremock::matchers::PathRegexMatcher {
    path_regex(format!(r"^(/v[0-9.]+)?{}$", regex_escape(rest)))
}

fn regex_escape(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '/' || c == '_' || c == '-' {
                c.to_string()
            } else {
                format!("\\{c}")
            }
        })
        .collect()
}

async fn engine() -> (MockServer, DockerEngine) {
    let server = MockServer::start().await;
    let engine = DockerEngine::connect(&server.uri()).unwrap();
    (server, engine)
}

/// One frame of Docker's multiplexed stream format.
fn frame(stream: u8, text: &str) -> Vec<u8> {
    let mut out = vec![stream, 0, 0, 0];
    out.extend_from_slice(&u32::try_from(text.len()).unwrap().to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    out
}

#[tokio::test]
async fn version_and_podman_detection() {
    let (server, engine) = engine().await;
    Mock::given(method("GET"))
        .and(api("/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Platform": {"Name": ""},
            "Components": [{"Name": "Podman Engine", "Version": "5.6.1"}],
            "Version": "5.6.1", "ApiVersion": "1.41", "Os": "linux", "Arch": "arm64"
        })))
        .mount(&server)
        .await;
    let v = engine.version().await.unwrap();
    assert!(v.podman);
    assert_eq!(v.version.as_deref(), Some("5.6.1"));
    assert_eq!(v.platform, None);
}

#[tokio::test]
async fn lists_containers_with_filters() {
    let (server, engine) = engine().await;
    Mock::given(method("GET"))
        .and(api("/containers/json"))
        .and(query_param("all", "true"))
        .and(query_param(
            "filters",
            r#"{"label":["com.docker.compose.project=shop"]}"#,
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "Id": "abc123", "Names": ["/shop-db-1"], "Image": "postgres:17",
            "Command": "docker-entrypoint.sh postgres", "Created": 1735689600,
            "State": "running", "Status": "Up 2 hours",
            "Ports": [
                {"IP": "0.0.0.0", "PrivatePort": 5432, "PublicPort": 5432, "Type": "tcp"},
                {"IP": "::", "PrivatePort": 5432, "PublicPort": 5432, "Type": "tcp"}
            ],
            "Labels": {"com.docker.compose.project": "shop", "com.docker.compose.service": "db"}
        }])))
        .mount(&server)
        .await;
    let list = engine
        .list_containers(ListFilter {
            all: true,
            labels: vec!["com.docker.compose.project=shop".into()],
            ..ListFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    let c = &list[0];
    assert_eq!(c.name, "shop-db-1");
    assert_eq!(c.state, "running");
    assert_eq!(c.ports.len(), 1, "{:?}", c.ports);
    assert_eq!(c.ports[0].public, Some(5432));
    assert_eq!(c.ports[0].protocol, "tcp");
    assert_eq!(c.compose_project.as_deref(), Some("shop"));
    assert_eq!(c.compose_service.as_deref(), Some("db"));
}

#[tokio::test]
async fn maps_engine_errors() {
    let (server, engine) = engine().await;
    Mock::given(method("GET"))
        .and(api("/containers/ghost/json"))
        .respond_with(
            ResponseTemplate::new(404)
                .set_body_json(json!({"message": "No such container: ghost"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(api("/containers/web"))
        .and(query_param("force", "false"))
        .respond_with(ResponseTemplate::new(409).set_body_json(
            json!({"message": "cannot remove container \"/web\": container is running"}),
        ))
        .mount(&server)
        .await;
    let err = engine.inspect_container("ghost").await.unwrap_err();
    assert_eq!(err.kind, EngineErrorKind::NotFound);
    assert!(err.message.contains("ghost"), "{}", err.message);
    let err = engine.remove("web", false, false).await.unwrap_err();
    assert_eq!(err.kind, EngineErrorKind::Conflict);
    assert!(err.message.contains("is running"), "{}", err.message);
}

#[tokio::test]
async fn start_and_stop_report_changes() {
    let (server, engine) = engine().await;
    Mock::given(method("POST"))
        .and(api("/containers/web/start"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(api("/containers/web/stop"))
        .and(query_param("t", "5"))
        .respond_with(ResponseTemplate::new(304))
        .mount(&server)
        .await;
    assert!(engine.start("web").await.unwrap());
    assert!(!engine.stop("web", Some(5)).await.unwrap());
}

#[tokio::test]
async fn logs_demultiplex_stdout_and_stderr() {
    let (server, engine) = engine().await;
    let mut body = frame(1, "hello\n");
    body.extend(frame(2, "oops\n"));
    Mock::given(method("GET"))
        .and(api("/containers/web/logs"))
        .and(query_param("tail", "10"))
        .and(query_param("stdout", "true"))
        .and(query_param("stderr", "true"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.docker.multiplexed-stream")
                .set_body_bytes(body),
        )
        .mount(&server)
        .await;
    let chunks: Vec<_> = engine
        .logs(
            "web",
            LogOptions {
                tail: Some(10),
                ..LogOptions::default()
            },
        )
        .collect()
        .await;
    let chunks: Vec<_> = chunks.into_iter().map(Result::unwrap).collect();
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].stream, LogStream::Stdout);
    assert_eq!(chunks[0].bytes, b"hello\n");
    assert_eq!(chunks[1].stream, LogStream::Stderr);
}

#[tokio::test]
async fn stats_one_sample() {
    let (server, engine) = engine().await;
    Mock::given(method("GET"))
        .and(api("/containers/web/stats"))
        .and(query_param("stream", "false"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "abc", "name": "/web",
            "cpu_stats": {"cpu_usage": {"total_usage": 300}, "system_cpu_usage": 2000, "online_cpus": 1},
            "precpu_stats": {"cpu_usage": {"total_usage": 100}, "system_cpu_usage": 1000},
            "memory_stats": {"usage": 100, "limit": 1000},
            "pids_stats": {"current": 2}
        })))
        .mount(&server)
        .await;
    let s = engine.stats("web").await.unwrap();
    assert_eq!(s.name, "web");
    assert!((s.cpu_percent - 20.0).abs() < 1e-9);
    assert_eq!(s.pids, 2);
}

#[tokio::test]
async fn images_and_pull_progress() {
    let (server, engine) = engine().await;
    Mock::given(method("GET"))
        .and(api("/images/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "Id": "sha256:1", "ParentId": "", "RepoTags": ["redis:7", "<none>:<none>"],
            "RepoDigests": [], "Created": 1, "Size": 100, "SharedSize": -1,
            "Labels": {}, "Containers": 2
        }])))
        .mount(&server)
        .await;
    let body = [
        json!({"status": "Pulling from library/redis", "id": "latest"}),
        json!({"status": "Downloading", "id": "aaaaaaaaaaaa", "progressDetail": {"current": 5, "total": 10}}),
        json!({"status": "Pull complete", "id": "aaaaaaaaaaaa"}),
        json!({"status": "Status: Downloaded newer image for redis:latest"}),
    ]
    .iter()
    .map(|v| format!("{v}\r\n"))
    .collect::<String>();
    Mock::given(method("POST"))
        .and(api("/images/create"))
        .and(query_param("fromImage", "redis:latest"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(api("/images/create"))
        .and(query_param("fromImage", "private/thing:latest"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            json!({"errorDetail": {"message": "pull access denied"}, "error": "pull access denied"})
                .to_string(),
        ))
        .mount(&server)
        .await;

    let images = engine.list_images().await.unwrap();
    assert_eq!(images[0].tags, ["redis:7"]);
    assert_eq!(images[0].containers, 2);

    let progress: Vec<_> = engine.pull_image("redis", None).collect().await;
    let progress: Vec<_> = progress.into_iter().map(Result::unwrap).collect();
    assert_eq!(progress.len(), 4);
    assert_eq!(progress[1].current, Some(5));
    assert_eq!(progress[1].layer.as_deref(), Some("aaaaaaaaaaaa"));

    let results: Vec<_> = engine.pull_image("private/thing", None).collect().await;
    let err = results.into_iter().find_map(Result::err).unwrap();
    assert!(
        err.message.contains("pull access denied"),
        "{}",
        err.message
    );
}

#[tokio::test]
async fn unreachable_engine() {
    // Nothing listens on port 9 (discard) on test machines.
    let engine = DockerEngine::connect("tcp://127.0.0.1:9").unwrap();
    let err = engine.version().await.unwrap_err();
    assert_eq!(err.kind, EngineErrorKind::Unreachable, "{err:?}");
}

/// Against a real engine: `DISPATCHER_TEST_DOCKER=1 cargo test -p
/// dispatcher-containers -- --ignored`. Uses `DOCKER_HOST`, else the
/// default socket, and needs the `alpine` image (it pulls it).
#[tokio::test]
#[ignore = "needs a real Docker or Podman engine"]
async fn real_engine() {
    if std::env::var_os("DISPATCHER_TEST_DOCKER").is_none() {
        eprintln!("DISPATCHER_TEST_DOCKER not set; skipping");
        return;
    }
    let host =
        std::env::var("DOCKER_HOST").unwrap_or_else(|_| "unix:///var/run/docker.sock".into());
    let engine = DockerEngine::connect(&host).unwrap();
    engine.version().await.unwrap();
    let pulled: Vec<_> = engine.pull_image("alpine:3", None).collect().await;
    assert!(pulled.iter().all(Result::is_ok));
    let (id, _) = engine
        .run(dispatcher_containers::RunSpec {
            image: "alpine:3".into(),
            name: Some(format!("dispatcher-test-{}", std::process::id())),
            command: Some(vec!["sleep".into(), "30".into()]),
            ..Default::default()
        })
        .await
        .unwrap();
    let out = engine
        .exec(
            &id,
            ExecSpec {
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    "echo out; echo err >&2; exit 3".into(),
                ],
                max_output_bytes: 1024,
                ..ExecSpec::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(3));
    assert_eq!(out.stdout, b"out\n");
    assert_eq!(out.stderr, b"err\n");
    engine.remove(&id, true, true).await.unwrap();
}
