//! The embedded demo workspace (`dispatcher_host::example`) against
//! `examples/demo-workspace/`: same files, and creating it through actions
//! writes exactly those files back.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use dispatcher_core::Workspace;
use dispatcher_core::action::{Caller, ErrorCode};
use dispatcher_host::Host;
use dispatcher_host::example::{DEMO_FILES, create_demo_workspace, demo_workspace};

fn example_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/demo-workspace")
}

/// Every file under `root`, by `/`-separated relative path.
fn files(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path.strip_prefix(root).unwrap();
                let rel = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.insert(rel, std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn caller() -> Caller {
    Caller::Cli {
        client: "example-test".into(),
    }
}

#[test]
fn embedded_files_match_the_example_directory() {
    let embedded: BTreeMap<String, String> = DEMO_FILES
        .iter()
        .map(|(path, content)| ((*path).to_owned(), (*content).to_owned()))
        .collect();
    assert_eq!(
        embedded.len(),
        DEMO_FILES.len(),
        "DEMO_FILES lists a file twice"
    );
    let on_disk = files(&example_dir());
    assert_eq!(
        embedded.keys().collect::<Vec<_>>(),
        on_disk.keys().collect::<Vec<_>>(),
        "add or remove the file in DEMO_FILES (crates/dispatcher-host/src/example.rs)"
    );
    assert_eq!(embedded, on_disk);
}

#[test]
fn the_example_directory_is_a_valid_workspace() {
    let ws = Workspace::open(&example_dir()).unwrap();
    assert_eq!(
        ws.diagnostics(),
        [],
        "every file parses, with no unknown keys"
    );
    let demo = demo_workspace().unwrap();
    assert_eq!(ws.requests().count(), demo.requests.len());
    assert_eq!(ws.manifest().default_environment.as_deref(), Some("demo"));
    let urls: Vec<_> = ws
        .environments()
        .map(|(key, env)| (key.to_owned(), env.vars["base_url"].clone()))
        .collect();
    assert_eq!(
        urls,
        [
            (
                "demo".to_owned(),
                "https://dispatche.rs/demo/api".to_owned()
            ),
            (
                "local".to_owned(),
                "http://localhost:8787/demo/api".to_owned()
            ),
        ]
    );
    // Request ids are what request.create derives from the names.
    for (id, request) in &demo.requests {
        let stem = id.as_str().rsplit('/').next().unwrap();
        assert_eq!(
            stem,
            dispatcher_core::RequestId::slugify(&request.name),
            "{id}"
        );
    }
}

#[test]
fn creating_it_through_actions_round_trips() {
    let host = Host::builder().memory_secrets().build().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("demo");
    let out =
        futures::executor::block_on(create_demo_workspace(&host, caller(), &target, None)).unwrap();
    assert_eq!(out.workspace.name, "Dispatcher demo API");
    assert_eq!(out.workspace.diagnostics, []);

    let created = files(&target);
    let mut expected = files(&example_dir());
    // The workspace id is new; everything else is byte for byte the example.
    let example_id = demo_workspace().unwrap().manifest.id;
    assert_ne!(out.workspace.id, example_id);
    let manifest = expected.get_mut("dispatcher.toml").unwrap();
    *manifest = manifest.replace(&example_id, &out.workspace.id);
    for (path, content) in &expected {
        assert_eq!(
            created.get(path),
            Some(content),
            "{path} differs from examples/demo-workspace (update the example to what the actions write)"
        );
    }
    assert_eq!(
        created.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>()
    );

    // Every request loads back to the same model.
    let ws = Workspace::open(&target).unwrap();
    let demo = demo_workspace().unwrap();
    for (id, request) in &demo.requests {
        assert_eq!(ws.request(id).map(|(r, _)| r), Some(request), "{id}");
    }

    // A second time is a conflict and changes nothing.
    let again = futures::executor::block_on(create_demo_workspace(&host, caller(), &target, None))
        .unwrap_err();
    assert_eq!(again.code, ErrorCode::Conflict);
    assert_eq!(files(&target), created);
}

#[test]
fn the_name_can_be_overridden() {
    let host = Host::builder().memory_secrets().build().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let out = futures::executor::block_on(create_demo_workspace(
        &host,
        caller(),
        &dir.path().join("x"),
        Some("My Demo"),
    ))
    .unwrap();
    assert_eq!(out.workspace.name, "My Demo");
}
