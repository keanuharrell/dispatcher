//! The `container.*` and `image.*` actions through the registry, against
//! `FakeEngine`: inputs, outputs, errors, events, jobs and the approval
//! policy.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use dispatcher_containers::fake::FakeEngine;
use dispatcher_containers::{ContainerEngine, ContainersOptions, LogStream};
use dispatcher_core::action::{
    ActionError, Caller, ErrorCode, InteractivePolicy, Invocation, JobId, JobState, Registry,
    Spawner,
};
use dispatcher_core::events::Event;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::broadcast;

struct TokioSpawner;

impl Spawner for TokioSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        drop(tokio::spawn(future));
    }
}

fn registry(engines: Vec<(&str, FakeEngine)>) -> Arc<Registry> {
    let mut builder = Registry::builder().policy(InteractivePolicy::new());
    let engines = engines
        .into_iter()
        .map(|(name, e)| (name.to_owned(), Arc::new(e) as Arc<dyn ContainerEngine>))
        .collect();
    dispatcher_containers::register(&mut builder, ContainersOptions::fixed(engines)).unwrap();
    builder.build()
}

fn cli() -> Caller {
    Caller::Cli {
        client: "test".into(),
    }
}

async fn call(reg: &Registry, action: &str, input: Value) -> Result<Value, ActionError> {
    reg.invoke(Invocation::new(action, input, cli())).await
}

async fn call_as(
    reg: &Registry,
    caller: Caller,
    action: &str,
    input: Value,
) -> Result<Value, ActionError> {
    reg.invoke(Invocation::new(action, input, caller)).await
}

/// Waits for an event matching `pred`, up to 5 s.
async fn wait_for(rx: &mut broadcast::Receiver<Event>, pred: impl Fn(&Event) -> bool) -> Event {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let e = rx.recv().await.unwrap();
            if pred(&e) {
                return e;
            }
        }
    })
    .await
    .expect("event not seen in time")
}

fn demo() -> FakeEngine {
    let e = FakeEngine::new();
    e.add_container(
        "web",
        "nginx:1.27",
        "running",
        &[
            "PATH=/usr/bin",
            "DB_PASSWORD=hunter2",
            "DATABASE_URL=postgres://app:s3cret@db/app",
        ],
    );
    e.add_container("worker", "app:dev", "exited", &[]);
    e.add_image("nginx:1.27");
    e
}

#[tokio::test]
async fn every_action_is_registered_with_its_side_effect() {
    let reg = registry(vec![("fake", demo())]);
    let effects: Vec<(String, String)> = reg
        .specs()
        .into_iter()
        .map(|s| {
            (
                s.id.to_string(),
                serde_json::to_value(s.side_effect)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned(),
            )
        })
        .collect();
    let expect = [
        ("container.engines", "read"),
        ("container.exec", "external"),
        ("container.inspect", "read"),
        ("container.list", "read"),
        ("container.logs", "read"),
        ("container.remove", "write"),
        ("container.restart", "write"),
        ("container.run", "external"),
        ("container.start", "write"),
        ("container.stats", "read"),
        ("container.stop", "write"),
        ("image.list", "read"),
        ("image.pull", "external"),
        ("image.remove", "write"),
    ];
    for (id, effect) in expect {
        assert!(
            effects.iter().any(|(i, e)| i == id && e == effect),
            "{id} {effect}: {effects:?}"
        );
    }
    assert!(reg.spec("container.logs").unwrap().long_running);
    assert!(reg.spec("image.pull").unwrap().long_running);
}

#[tokio::test]
async fn engines_lists_and_pings() {
    let reg = registry(vec![
        ("fake", demo()),
        ("pod", FakeEngine::new().podman()),
        ("down", FakeEngine::unreachable()),
    ]);
    let out = call(&reg, "container.engines", json!({})).await.unwrap();
    assert_eq!(out["default"], "fake");
    let engines = out["engines"].as_array().unwrap();
    assert_eq!(engines.len(), 3);
    assert_eq!(engines[0]["is_default"], true);
    assert_eq!(engines[0]["reachable"], true);
    assert_eq!(engines[0]["kind"], "docker");
    assert_eq!(engines[0]["version"]["version"], "28.0.0");
    assert_eq!(engines[1]["kind"], "podman");
    assert_eq!(engines[2]["reachable"], false);
    assert!(
        engines[2]["error"]
            .as_str()
            .unwrap()
            .contains("fake engine is down")
    );
}

#[tokio::test]
async fn list_filters_and_picks_engines() {
    let other = FakeEngine::new();
    other.add_container("db", "postgres:17", "running", &[]);
    let reg = registry(vec![("fake", demo()), ("other", other)]);

    let out = call(&reg, "container.list", json!({})).await.unwrap();
    assert_eq!(out["engine"], "fake");
    let names: Vec<&str> = out["containers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["web"]);

    let out = call(&reg, "container.list", json!({"all": true}))
        .await
        .unwrap();
    assert_eq!(out["containers"].as_array().unwrap().len(), 2);
    assert_eq!(out["containers"][0]["compose_project"], "demo");

    let out = call(
        &reg,
        "container.list",
        json!({"all": true, "status": "exited"}),
    )
    .await
    .unwrap();
    assert_eq!(out["containers"][0]["name"], "worker");

    let out = call(&reg, "container.list", json!({"engine": "other"}))
        .await
        .unwrap();
    assert_eq!(out["engine"], "other");
    assert_eq!(out["containers"][0]["name"], "db");

    let err = call(&reg, "container.list", json!({"engine": "nope"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    assert_eq!(err.details.unwrap()["available"], json!(["fake", "other"]));

    let reg = registry(vec![("down", FakeEngine::unreachable())]);
    let err = call(&reg, "container.list", json!({})).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Transport);
    assert_eq!(err.details.unwrap()["kind"], "engine_unreachable");
}

#[tokio::test]
async fn inspect_masks_credentials() {
    let reg = registry(vec![("fake", demo())]);
    let out = call(&reg, "container.inspect", json!({"container": "web"}))
        .await
        .unwrap();
    assert_eq!(out["name"], "web");
    assert_eq!(out["state"], "running");
    let env = out["container"]["Config"]["Env"].to_string();
    assert!(env.contains("PATH=/usr/bin"), "{env}");
    assert!(env.contains("DB_PASSWORD=••••"), "{env}");
    assert!(env.contains("postgres://app:••••@db/app"), "{env}");
    assert!(!env.contains("hunter2") && !env.contains("s3cret"), "{env}");

    let err = call(&reg, "container.inspect", json!({"container": "ghost"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    let err = call(&reg, "container.inspect", json!({"container": ""}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
}

#[tokio::test]
async fn start_stop_restart_report_and_emit() {
    let engine = demo();
    let reg = registry(vec![("fake", engine.clone())]);
    let mut rx = reg.events().subscribe();

    let out = call(&reg, "container.start", json!({"container": "worker"}))
        .await
        .unwrap();
    assert_eq!(out["state"], "running");
    assert_eq!(out["changed"], true);
    let id = engine.id_of("worker").unwrap();
    assert_eq!(out["id"], id);
    let e = wait_for(&mut rx, |e| matches!(e, Event::ContainerChanged { .. })).await;
    assert_eq!(
        e,
        Event::ContainerChanged {
            engine: "fake".into(),
            container: Some(id.clone()),
            image: None,
            change: "started".into()
        }
    );

    let out = call(&reg, "container.start", json!({"container": "worker"}))
        .await
        .unwrap();
    assert_eq!(out["changed"], false);

    let out = call(
        &reg,
        "container.stop",
        json!({"container": &id[..6], "timeout_s": 3}),
    )
    .await
    .unwrap();
    assert_eq!(out["state"], "exited");
    assert!(engine.calls().contains(&format!("stop {id} Some(3)")));

    let out = call(&reg, "container.restart", json!({"container": "worker"}))
        .await
        .unwrap();
    assert_eq!(out["state"], "running");
}

#[tokio::test]
async fn remove_needs_confirm_and_force_for_running() {
    let engine = demo();
    let reg = registry(vec![("fake", engine.clone())]);

    let err = call(&reg, "container.remove", json!({"container": "worker"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert!(err.message.contains("confirm"), "{}", err.message);
    assert!(engine.state_of("worker").is_some());

    let err = call(
        &reg,
        "container.remove",
        json!({"container": "web", "confirm": true}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert!(err.message.contains("force"), "{}", err.message);

    let out = call(
        &reg,
        "container.remove",
        json!({"container": "web", "confirm": true, "force": true, "volumes": true}),
    )
    .await
    .unwrap();
    assert_eq!(out["removed"], true);
    assert_eq!(out["name"], "web");
    assert!(engine.state_of("web").is_none());
}

#[tokio::test]
async fn agents_read_freely_but_need_approval_to_change() {
    let engine = demo();
    let reg = registry(vec![("fake", engine.clone())]);
    let agent = Caller::Agent {
        session: "s1".into(),
    };
    call_as(&reg, agent.clone(), "container.list", json!({}))
        .await
        .unwrap();
    call_as(
        &reg,
        agent.clone(),
        "container.logs",
        json!({"container": "web"}),
    )
    .await
    .unwrap();
    for (action, input) in [
        ("container.stop", json!({"container": "web"})),
        (
            "container.remove",
            json!({"container": "web", "confirm": true, "force": true}),
        ),
        (
            "container.exec",
            json!({"container": "web", "command": ["ls"]}),
        ),
        ("image.pull", json!({"image": "redis"})),
    ] {
        let err = call_as(&reg, agent.clone(), action, input)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ApprovalRequired, "{action}");
    }
    assert_eq!(engine.state_of("web").as_deref(), Some("running"));
}

#[tokio::test]
async fn logs_snapshot_with_tail() {
    let engine = demo();
    for i in 0..5 {
        engine.add_log("web", LogStream::Stdout, &format!("line {i}"));
    }
    engine.add_log("web", LogStream::Stderr, "oops");
    let reg = registry(vec![("fake", engine)]);

    let out = call(
        &reg,
        "container.logs",
        json!({"container": "web", "tail": 3}),
    )
    .await
    .unwrap();
    let texts: Vec<&str> = out["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["line 3", "line 4", "oops"]);
    assert_eq!(out["lines"][2]["stream"], "stderr");
    assert_eq!(out["ended"], "eof");
    assert_eq!(out["truncated"], false);

    let out = call(
        &reg,
        "container.logs",
        json!({"container": "web", "max_lines": 2}),
    )
    .await
    .unwrap();
    assert_eq!(out["line_count"], 6);
    assert_eq!(out["truncated"], true);
    assert_eq!(out["lines"].as_array().unwrap().len(), 2);

    let err = call(
        &reg,
        "container.logs",
        json!({"container": "web", "since": "soon"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
}

async fn wait_job(reg: &Registry, id: &JobId) -> JobState {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let job = reg.job_manager().job(id).unwrap();
            if job.state.is_finished() {
                return job.state;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("job did not finish")
}

async fn wait_followers(engine: &FakeEngine, n: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine.followers() < n {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("follow did not start");
}

#[tokio::test]
async fn follow_streams_events_until_the_container_stops() {
    let engine = demo();
    engine.add_log("web", LogStream::Stdout, "booted");
    let reg = registry(vec![("fake", engine.clone())]);
    let mut rx = reg.events().subscribe();
    let job = reg.spawn_job(
        Invocation::new(
            "container.logs",
            json!({"container": "web", "follow": true}),
            cli(),
        ),
        &TokioSpawner,
    );
    let first = wait_for(&mut rx, |e| matches!(e, Event::ContainerLog { .. })).await;
    let Event::ContainerLog {
        job_id,
        engine: name,
        container,
        lines,
    } = first
    else {
        unreachable!()
    };
    assert_eq!(job_id.as_ref(), Some(&job));
    assert_eq!((name.as_str(), container.as_str()), ("fake", "web"));
    assert_eq!(lines[0].text, "booted");

    wait_followers(&engine, 1).await;
    engine.push_log("web", LogStream::Stderr, "live!");
    let Event::ContainerLog { lines, .. } =
        wait_for(&mut rx, |e| matches!(e, Event::ContainerLog { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(lines[0].text, "live!");
    assert_eq!(lines[0].stream, "stderr");

    // Stopping the container ends the follow.
    call(&reg, "container.stop", json!({"container": "web"}))
        .await
        .unwrap();
    let JobState::Succeeded(out) = wait_job(&reg, &job).await else {
        panic!("job failed")
    };
    assert_eq!(out["line_count"], 2);
    assert_eq!(out["ended"], "eof");
}

#[tokio::test]
async fn follow_is_cancellable_and_times_out() {
    let engine = demo();
    let reg = registry(vec![("fake", engine.clone())]);
    let job = reg.spawn_job(
        Invocation::new(
            "container.logs",
            json!({"container": "web", "follow": true}),
            cli(),
        ),
        &TokioSpawner,
    );
    wait_followers(&engine, 1).await;
    assert!(reg.job_manager().cancel(&job));
    assert!(matches!(wait_job(&reg, &job).await, JobState::Cancelled));
    // The engine stream was dropped with the job.
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine.followers() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("stream not dropped");

    let out = call(
        &reg,
        "container.logs",
        json!({"container": "web", "follow": true, "timeout_ms": 50}),
    )
    .await
    .unwrap();
    assert_eq!(out["ended"], "timeout");
}

#[tokio::test]
async fn stats_for_one_or_all_running() {
    let engine = demo();
    engine.add_container("api", "app:dev", "running", &[]);
    let reg = registry(vec![("fake", engine)]);
    let out = call(&reg, "container.stats", json!({})).await.unwrap();
    let names: Vec<&str> = out["stats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["api", "web"]);
    assert_eq!(out["stats"][0]["pids"], 4);

    let out = call(&reg, "container.stats", json!({"container": "web"}))
        .await
        .unwrap();
    assert_eq!(out["stats"].as_array().unwrap().len(), 1);
    let err = call(&reg, "container.stats", json!({"container": "worker"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
}

#[tokio::test]
async fn exec_captures_output_and_exit_codes() {
    let engine = demo();
    let reg = registry(vec![("fake", engine.clone())]);
    let out = call(
        &reg,
        "container.exec",
        json!({"container": "web", "command": ["echo", "hi"], "env": {"A": "1"}}),
    )
    .await
    .unwrap();
    assert_eq!(out["exit_code"], 0);
    assert_eq!(out["stdout"], "echo hi A=1\n");
    assert_eq!(out["truncated"], false);

    let out = call(
        &reg,
        "container.exec",
        json!({"container": "web", "command": ["false"]}),
    )
    .await
    .unwrap();
    assert_eq!(out["exit_code"], 1);
    assert_eq!(out["stderr"], "failed\n");

    let out = call(
        &reg,
        "container.exec",
        json!({"container": "web", "command": ["echo", "long"], "max_output_bytes": 4}),
    )
    .await
    .unwrap();
    assert_eq!(out["stdout"], "echo");
    assert_eq!(out["truncated"], true);

    let err = call(
        &reg,
        "container.exec",
        json!({"container": "web", "command": ["sleep"], "timeout_ms": 50}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Failed);
    assert_eq!(err.details.unwrap()["kind"], "timeout");

    let err = call(
        &reg,
        "container.exec",
        json!({"container": "web", "command": []}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    let err = call(
        &reg,
        "container.exec",
        json!({"container": "worker", "command": ["ls"]}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
}

#[tokio::test]
async fn images_list_pull_remove() {
    let engine = demo();
    let reg = registry(vec![("fake", engine.clone())]);
    let mut rx = reg.events().subscribe();

    let job = reg.spawn_job(
        Invocation::new("image.pull", json!({"image": "redis"}), cli()),
        &TokioSpawner,
    );
    let JobState::Succeeded(out) = wait_job(&reg, &job).await else {
        panic!("pull failed")
    };
    assert_eq!(out["image"], "redis:latest");
    assert_eq!(out["layers"], 2);
    assert!(out["status"].as_str().unwrap().starts_with("Status:"));
    let mut fractions = Vec::new();
    while let Ok(e) = rx.try_recv() {
        if let Event::JobProgress {
            job_id,
            fraction: Some(f),
            ..
        } = e
            && job_id == job
        {
            fractions.push(f);
        }
    }
    assert!(fractions.windows(2).all(|w| w[0] <= w[1]), "{fractions:?}");
    assert_eq!(fractions.last(), Some(&1.0));

    let out = call(&reg, "image.list", json!({})).await.unwrap();
    let tags: Vec<String> = out["images"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|i| i["tags"].as_array().unwrap().clone())
        .map(|t| t.as_str().unwrap().to_owned())
        .collect();
    assert!(tags.contains(&"redis:latest".to_owned()), "{tags:?}");

    let err = call(&reg, "image.pull", json!({"image": "missing/thing"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);

    let err = call(&reg, "image.remove", json!({"image": "redis:latest"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    call(
        &reg,
        "image.remove",
        json!({"image": "redis:latest", "confirm": true}),
    )
    .await
    .unwrap();
    assert!(
        !engine
            .images()
            .iter()
            .any(|i| i.tags.contains(&"redis:latest".to_owned()))
    );
}

#[tokio::test]
async fn run_pulls_when_missing_and_labels() {
    let engine = demo();
    let reg = registry(vec![("fake", engine.clone())]);
    let out = call(
        &reg,
        "container.run",
        json!({"image": "postgres:17", "name": "pg", "env": {"POSTGRES_PASSWORD": "x"}, "ports": ["5432:5432"]}),
    )
    .await
    .unwrap();
    assert_eq!(out["name"], "pg");
    assert_eq!(out["pulled"], true);
    let listed = call(
        &reg,
        "container.list",
        json!({"label": ["dev.dispatcher.created-by=dispatcher"]}),
    )
    .await
    .unwrap();
    assert_eq!(listed["containers"][0]["name"], "pg");

    // Present now: no second pull.
    let out = call(
        &reg,
        "container.run",
        json!({"image": "postgres:17", "name": "pg2"}),
    )
    .await
    .unwrap();
    assert_eq!(out["pulled"], false);

    let err = call(
        &reg,
        "container.run",
        json!({"image": "x", "ports": ["nope"]}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert_eq!(err.details.unwrap()[0]["path"], "/ports/0");
}

#[tokio::test]
async fn engines_without_sockets_are_named_in_the_error() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("containers.toml");
    std::fs::write(
        &config,
        format!(
            "discover = false\n[engines.gone]\nhost = \"unix://{}\"\n",
            tmp.path().join("missing.sock").display()
        ),
    )
    .unwrap();
    let mut builder = Registry::builder().policy(InteractivePolicy::new());
    dispatcher_containers::register(
        &mut builder,
        ContainersOptions {
            config_path: Some(config),
            env: Some(dispatcher_containers::DiscoveryEnv::default()),
            ..ContainersOptions::default()
        },
    )
    .unwrap();
    let reg = builder.build();
    let err = call(&reg, "container.list", json!({})).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Transport);
    assert!(
        err.message.contains("no socket for: gone"),
        "{}",
        err.message
    );
    let out = call(&reg, "container.engines", json!({})).await.unwrap();
    assert_eq!(out["default"], Value::Null);
    assert_eq!(out["engines"][0]["reachable"], false);
    assert!(
        out["engines"][0]["error"]
            .as_str()
            .unwrap()
            .starts_with("no socket at")
    );
}
