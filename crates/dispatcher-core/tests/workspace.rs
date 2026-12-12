//! Workspace loading, saving and the file format, against the shared fixture.

// clippy.toml allows unwrap in #[test] fns; this covers the helpers too.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dispatcher_core::toml_merge::render;
use dispatcher_core::{
    Body, Environment, Folder, FsStore, KeyValue, LocalConfig, Manifest, Method, Request,
    RequestId, Revision, Severity, TreeNode, Workspace, WorkspaceError, find_root, run_order,
};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic")
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A writable copy of the fixture.
fn scratch() -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixture(), dir.path());
    let ws = Workspace::load(Arc::new(FsStore::new(dir.path()))).unwrap();
    (dir, ws)
}

fn id(s: &str) -> RequestId {
    RequestId::new(s).unwrap()
}

fn read(dir: &Path, rel: &str) -> String {
    fs::read_to_string(dir.join(rel)).unwrap()
}

fn all_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            all_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[test]
fn loads_fixture() {
    let ws = Workspace::load(Arc::new(FsStore::new(fixture()))).unwrap();
    assert!(ws.diagnostics().is_empty(), "{:?}", ws.diagnostics());
    assert_eq!(ws.manifest().name, "Basic API");
    assert_eq!(ws.manifest().default_environment.as_deref(), Some("dev"));
    assert_eq!(ws.manifest().vars["user_agent"], "dispatcher-tests");

    let envs: Vec<&str> = ws.environments().map(|(k, _)| k).collect();
    assert_eq!(envs, ["dev", "prod"]);
    let dev = ws.environment("dev").unwrap();
    assert_eq!(dev.vars["base_url"], "http://localhost:8080");
    assert_eq!(
        dev.secrets["token"].description.as_deref(),
        Some("API token for dev")
    );
    assert!(ws.environment("prod").unwrap().secrets.is_empty());
    assert!(ws.local().is_none());

    let ids: Vec<&str> = ws.requests().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "forms/login",
            "health",
            "users/create-user",
            "users/list-users"
        ]
    );

    let (create, _) = ws.request(&id("users/create-user")).unwrap();
    assert_eq!(create.method, Method::post());
    assert_eq!(create.settings.timeout_ms, Some(30000));
    let Body::Json { content } = &create.body else {
        panic!("expected a json body, got {:?}", create.body);
    };
    assert!(content.starts_with("{\n  \"name\": \"Ada\""));
    assert!(content.contains("null"));

    let (list, _) = ws.request(&id("users/list-users")).unwrap();
    assert_eq!(list.query.len(), 2);
    assert!(list.headers[0].enabled);
    assert!(!list.headers[1].enabled);

    let (login, _) = ws.request(&id("forms/login")).unwrap();
    let Body::Form { fields } = &login.body else {
        panic!("expected a form body");
    };
    assert_eq!(fields.len(), 3);
    assert!(!fields[2].enabled);
}

#[test]
fn tree_shape() {
    let ws = Workspace::load(Arc::new(FsStore::new(fixture()))).unwrap();
    let request = |id_: &str, name: &str, method: Method| TreeNode::Request {
        id: id(id_),
        name: name.into(),
        method,
    };
    assert_eq!(
        ws.tree(),
        vec![
            TreeNode::Folder {
                name: "forms".into(),
                path: "forms".into(),
                order: Vec::new(),
                children: vec![request("forms/login", "Log in", Method::post())],
            },
            TreeNode::Folder {
                name: "users".into(),
                path: "users".into(),
                order: Vec::new(),
                children: vec![
                    request("users/create-user", "Create user", Method::post()),
                    request("users/list-users", "List users", Method::get()),
                ],
            },
            request("health", "Health", Method::get()),
        ]
    );
}

#[test]
fn tree_sorts_case_insensitively_and_nests() {
    let (_dir, mut ws) = scratch();
    let r = |name: &str| Request::new(name, Method::get(), "/");
    ws.save_request(&id("users/admin/b"), &r("beta"), None)
        .unwrap();
    ws.save_request(&id("users/zeta"), &r("Zeta"), None)
        .unwrap();
    ws.save_request(&id("users/alpha"), &r("alpha"), None)
        .unwrap();
    let tree = ws.tree();
    let TreeNode::Folder { children, .. } = &tree[1] else {
        panic!("expected users folder");
    };
    let names: Vec<String> = children
        .iter()
        .map(|n| match n {
            TreeNode::Folder { path, .. } => format!("dir:{path}"),
            TreeNode::Request { name, .. } => name.clone(),
        })
        .collect();
    assert_eq!(
        names,
        [
            "dir:users/admin",
            "alpha",
            "Create user",
            "List users",
            "Zeta"
        ]
    );
}

/// Display names and slugs of a tree level, folders as `dir:<name>`.
fn level(nodes: &[TreeNode]) -> Vec<String> {
    nodes
        .iter()
        .map(|n| match n {
            TreeNode::Folder { name, .. } => format!("dir:{name}"),
            TreeNode::Request { id, .. } => id.to_string(),
        })
        .collect()
}

#[test]
fn folder_toml_names_and_orders_the_tree() {
    let (dir, mut ws) = scratch();
    ws.save_request(
        &id("users/admin/ban"),
        &Request::new("Ban", Method::post(), "/"),
        None,
    )
    .unwrap();
    fs::write(
        dir.path().join("requests/folder.toml"),
        "order = [\"users\", \"nope\"]\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("requests/users/folder.toml"),
        "# People first\nname = \"People\"\norder = [\"list-users\", \"admin\"]\ncolor = \"blue\"\n",
    )
    .unwrap();
    let ws = Workspace::load(Arc::new(FsStore::new(dir.path()))).unwrap();

    let tree = ws.tree();
    // Listed first, in order (unknown slugs ignored); the rest as before.
    assert_eq!(level(&tree), ["dir:People", "dir:forms", "health"]);
    let TreeNode::Folder {
        path,
        order,
        children,
        ..
    } = &tree[0]
    else {
        panic!("expected the users folder");
    };
    assert_eq!(path, "users", "the path keeps the directory name");
    assert_eq!(order, &["list-users", "admin"]);
    assert_eq!(
        level(children),
        ["users/list-users", "dir:admin", "users/create-user"]
    );
    assert_eq!(ws.root_order(), ["users", "nope"]);

    // Runs follow the same order: listed first, then path order.
    let ids: Vec<String> = run_order(&tree, ws.root_order())
        .into_iter()
        .map(|(id, _)| id.to_string())
        .collect();
    assert_eq!(
        ids,
        [
            "users/list-users",
            "users/admin/ban",
            "users/create-user",
            "forms/login",
            "health"
        ]
    );

    // Unknown keys are kept and reported, like other files.
    let warnings: Vec<_> = ws
        .diagnostics()
        .iter()
        .filter(|d| d.severity == Severity::Warning)
        .map(|d| (d.path.to_str().unwrap().to_owned(), d.message.clone()))
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].0, "requests/users/folder.toml");
    assert!(warnings[0].1.contains("color"), "{warnings:?}");
}

#[test]
fn run_order_without_folder_toml_is_path_order() {
    let ws = Workspace::load(Arc::new(FsStore::new(fixture()))).unwrap();
    let ids: Vec<String> = run_order(&ws.tree(), ws.root_order())
        .into_iter()
        .map(|(id, _)| id.to_string())
        .collect();
    assert_eq!(
        ids,
        [
            "forms/login",
            "health",
            "users/create-user",
            "users/list-users"
        ]
    );
}

#[test]
fn folder_toml_reloads() {
    let (dir, mut ws) = scratch();
    let file = dir.path().join("requests/users/folder.toml");
    let rel = Path::new("requests/users/folder.toml");
    fs::write(&file, "name = \"People\"\n").unwrap();
    ws.reload_file(rel).unwrap();
    assert_eq!(level(&ws.tree())[1], "dir:People");

    fs::write(&file, "name = [\n").unwrap();
    ws.reload_file(rel).unwrap();
    assert_eq!(
        level(&ws.tree())[1],
        "dir:users",
        "broken: back to defaults"
    );
    assert!(ws.diagnostics().iter().any(|d| d.path == rel));

    fs::remove_file(&file).unwrap();
    ws.reload_file(rel).unwrap();
    assert!(ws.folder("users").is_none());
    assert!(ws.diagnostics().iter().all(|d| d.path != rel));
}

#[test]
fn save_folder_keeps_comments_and_unknown_keys() {
    let (dir, mut ws) = scratch();
    let rel = "requests/users/folder.toml";
    let original =
        "# Shown first\nname = \"People\" # display\norder = [\"list-users\"]\ncolor = \"blue\"\n";
    fs::write(dir.path().join(rel), original).unwrap();
    assert_round_trips::<Folder>(&dir.path().join(rel));

    let folder = Folder {
        name: Some("People".into()),
        order: vec!["create-user".into(), "list-users".into()],
    };
    ws.save_folder("users", &folder).unwrap();
    let text = read(dir.path(), rel);
    assert!(
        text.starts_with("# Shown first\nname = \"People\" # display\n"),
        "{text}"
    );
    let saved: Folder = toml::from_str(&text).unwrap();
    assert_eq!(saved, folder, "{text}");
    assert!(
        text.contains(r#"color = "blue""#),
        "unknown keys survive: {text}"
    );
    assert_eq!(ws.folder("users"), Some(&folder));

    // The top level, created from nothing.
    ws.save_folder(
        "",
        &Folder {
            name: None,
            order: vec!["users".into()],
        },
    )
    .unwrap();
    assert_eq!(
        read(dir.path(), "requests/folder.toml"),
        "order = [\"users\"]\n"
    );
    assert_eq!(ws.root_order(), ["users"]);
    assert!(ws.save_folder("../x", &Folder::default()).is_err());
}

#[test]
fn find_root_walks_up() {
    let nested = fixture().join("requests/users");
    let root = find_root(&nested).unwrap();
    assert!(root.join("dispatcher.toml").is_file());
    assert_eq!(find_root(&nested.join("create-user.toml")).unwrap(), root);
    let empty = tempfile::tempdir().unwrap();
    assert!(find_root(empty.path()).is_none());
}

#[test]
fn rejects_unknown_manifest_format() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("dispatcher.toml"),
        "format = 2\nname = \"x\"\nsomething_new = { a = 1 }\n",
    )
    .unwrap();
    let err = Workspace::load(Arc::new(FsStore::new(dir.path()))).unwrap_err();
    assert!(
        matches!(
            err,
            WorkspaceError::UnsupportedFormat {
                found: 2,
                supported: 1
            }
        ),
        "{err:?}"
    );
    assert!(err.to_string().contains("format = 2"));
}

#[test]
fn missing_or_broken_manifest_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FsStore::new(dir.path()));
    assert!(matches!(
        Workspace::load(store.clone()),
        Err(WorkspaceError::ManifestMissing)
    ));

    fs::write(dir.path().join("dispatcher.toml"), "format = 1\nname = \n").unwrap();
    let Err(WorkspaceError::InvalidManifest(diag)) = Workspace::load(store.clone()) else {
        panic!("expected InvalidManifest");
    };
    assert_eq!(diag.line, Some(2));

    fs::write(
        dir.path().join("dispatcher.toml"),
        "format = 1\nname = \"x\"\nid = \"not-a-uuid\"\n",
    )
    .unwrap();
    assert!(matches!(
        Workspace::load(store),
        Err(WorkspaceError::InvalidManifest(_))
    ));
}

#[test]
fn broken_files_become_diagnostics() {
    let (dir, _) = scratch();
    fs::write(
        dir.path().join("requests/users/broken.toml"),
        "name = \"Broken\"\nmethod = \"GET\"\nurl = \"x\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("requests/wrong-type.toml"),
        "name = \"x\"\nmethod = \"GET\"\nurl = 42\n",
    )
    .unwrap();
    fs::write(dir.path().join("requests/bad name.toml"), "").unwrap();
    fs::write(
        dir.path().join("environments/staging.toml"),
        "[vars]\nx = 1\n",
    )
    .unwrap();
    // A broken folder.toml is a diagnostic too; the folder keeps its
    // defaults. Non-TOML files are ignored.
    fs::write(dir.path().join("requests/users/folder.toml"), "name = 1\n").unwrap();
    fs::write(dir.path().join("requests/README.md"), "hi").unwrap();

    let ws = Workspace::load(Arc::new(FsStore::new(dir.path()))).unwrap();
    assert_eq!(ws.requests().count(), 4);
    assert_eq!(ws.environments().count(), 2);

    let mut diags = ws.diagnostics().to_vec();
    diags.sort_by(|a, b| a.path.cmp(&b.path));
    let paths: Vec<_> = diags.iter().map(|d| d.path.to_str().unwrap()).collect();
    assert_eq!(
        paths,
        [
            "environments/staging.toml",
            "requests/bad name.toml",
            "requests/users/broken.toml",
            "requests/users/folder.toml",
            "requests/wrong-type.toml",
        ]
    );
    assert!(ws.folder("users").is_none());
    assert_eq!((diags[0].line, diags[0].column), (Some(2), Some(5)));
    assert_eq!(diags[2].line, Some(3));
    assert_eq!((diags[4].line, diags[4].column), (Some(3), Some(7)));
    assert!(
        diags[4]
            .to_string()
            .starts_with("requests/wrong-type.toml:3:7: ")
    );
}

#[test]
fn local_config_is_loaded() {
    let (dir, _) = scratch();
    fs::create_dir_all(dir.path().join(".dispatcher")).unwrap();
    fs::write(
        dir.path().join(".dispatcher/local.toml"),
        "[vars]\nbase_url = \"http://127.0.0.1:9999\"\n",
    )
    .unwrap();
    let ws = Workspace::load(Arc::new(FsStore::new(dir.path()))).unwrap();
    assert_eq!(
        ws.local().unwrap().vars["base_url"],
        "http://127.0.0.1:9999"
    );
}

fn assert_round_trips<T>(path: &Path)
where
    T: serde::de::DeserializeOwned + serde::Serialize + schemars::JsonSchema,
{
    let original = fs::read_to_string(path).unwrap();
    let value: T = toml::from_str(&original).unwrap();
    let rendered = render(Some(&original), &value).unwrap();
    assert_eq!(rendered, original, "{} changed on save", path.display());
}

#[test]
fn every_fixture_file_round_trips_byte_for_byte() {
    let root = fixture();
    assert_round_trips::<Manifest>(&root.join("dispatcher.toml"));
    for env in ["dev", "prod"] {
        assert_round_trips::<Environment>(&root.join(format!("environments/{env}.toml")));
    }
    let ws = Workspace::load(Arc::new(FsStore::new(&root))).unwrap();
    for (id, _) in ws.requests() {
        assert_round_trips::<Request>(&root.join("requests").join(id.to_path()));
    }
    // LocalConfig too, on an ad-hoc file.
    let local = "# mine\n[vars]\nx = \"1\" # note\n";
    let value: LocalConfig = toml::from_str(local).unwrap();
    assert_eq!(render(Some(local), &value).unwrap(), local);
}

#[test]
fn saving_unchanged_requests_is_byte_identical() {
    let (dir, mut ws) = scratch();
    let ids: Vec<RequestId> = ws.requests().map(|(id, _)| id.clone()).collect();
    for id in ids {
        let rel = format!("requests/{}", id.to_path().display());
        let before = read(dir.path(), &rel);
        let (request, revision) = ws.request(&id).map(|(r, rev)| (r.clone(), rev)).unwrap();
        let new_revision = ws.save_request(&id, &request, Some(revision)).unwrap();
        assert_eq!(read(dir.path(), &rel), before, "{id}");
        assert_eq!(new_revision, revision);
    }
}

#[test]
fn editing_url_keeps_comments() {
    let (dir, mut ws) = scratch();
    let id = id("users/create-user");
    let before = read(dir.path(), "requests/users/create-user.toml");
    let mut request = ws.request(&id).unwrap().0.clone();
    request.url = "{{base_url}}/v2/users".into();
    ws.save_request(&id, &request, None).unwrap();

    let after = read(dir.path(), "requests/users/create-user.toml");
    let expected = before.replace(
        "url = \"{{base_url}}/users\" # trailing comment",
        "url = \"{{base_url}}/v2/users\" # trailing comment",
    );
    assert_ne!(expected, before);
    assert_eq!(after, expected);
    assert!(after.contains("# The users endpoint.\nurl = "));
}

#[test]
fn trace_setting_round_trips() {
    let (dir, mut ws) = scratch();
    let id = id("health");
    let before = read(dir.path(), "requests/health.toml");
    let mut request = ws.request(&id).unwrap().0.clone();
    request.settings.trace = Some(true);
    ws.save_request(&id, &request, None).unwrap();

    let after = read(dir.path(), "requests/health.toml");
    assert_eq!(after, format!("{before}\n[settings]\ntrace = true\n"));
    let reloaded = Workspace::load(Arc::new(FsStore::new(dir.path()))).unwrap();
    assert_eq!(reloaded.request(&id).unwrap().0.settings.trace, Some(true));

    // Unset again: the table goes away and the file is as it was.
    request.settings.trace = None;
    ws.save_request(&id, &request, None).unwrap();
    assert_eq!(read(dir.path(), "requests/health.toml"), before);
}

#[test]
fn adding_and_removing_headers() {
    let (dir, mut ws) = scratch();
    let id = id("users/create-user");
    let mut request = ws.request(&id).unwrap().0.clone();

    request.headers.push(KeyValue::new("X-Trace", "abc"));
    ws.save_request(&id, &request, None).unwrap();
    let after_add = read(dir.path(), "requests/users/create-user.toml");
    assert!(after_add.starts_with("# Creates a user. Hand-edited"));
    assert!(
        after_add
            .contains("# The users endpoint.\nurl = \"{{base_url}}/users\" # trailing comment\n")
    );
    assert!(after_add.contains("[settings] # all optional\n"));
    // The comment above the replaced [[headers]] block stays with it.
    assert!(after_add.contains("| in_page\n\n[[headers]]\nname = \"Authorization\""));
    assert_eq!(toml::from_str::<Request>(&after_add).unwrap(), request);
    let trace = after_add.find("name = \"X-Trace\"").unwrap();
    assert!(trace < after_add.find("[body]").unwrap(), "{after_add}");

    request.headers.retain(|h| h.name != "Authorization");
    ws.save_request(&id, &request, None).unwrap();
    let after_remove = read(dir.path(), "requests/users/create-user.toml");
    assert!(!after_remove.contains("Authorization"));
    assert!(after_remove.contains("# trailing comment"));
    assert_eq!(toml::from_str::<Request>(&after_remove).unwrap(), request);

    // Disabling one header (same count) edits in place.
    let mut request = ws
        .request(&RequestId::new("users/list-users").unwrap())
        .unwrap()
        .0
        .clone();
    request.headers[0].enabled = false;
    request.headers[1].enabled = true;
    ws.save_request(&RequestId::new("users/list-users").unwrap(), &request, None)
        .unwrap();
    let list = read(dir.path(), "requests/users/list-users.toml");
    assert!(list.contains("value = \"Bearer {{token}}\"\nenabled = false\n"));
    assert!(list.ends_with("name = \"X-Debug\"\nvalue = \"1\"\n"));
    assert_eq!(toml::from_str::<Request>(&list).unwrap(), request);
}

#[test]
fn changing_body_type() {
    let (dir, mut ws) = scratch();
    let id = id("users/create-user");
    let mut request = ws.request(&id).unwrap().0.clone();

    request.body = Body::Form {
        fields: vec![KeyValue::new("name", "Ada")],
    };
    ws.save_request(&id, &request, None).unwrap();
    let form = read(dir.path(), "requests/users/create-user.toml");
    assert!(form.contains("[body]\ntype = \"form\"\n"), "{form}");
    assert!(form.contains("[[body.fields]]\nname = \"name\"\nvalue = \"Ada\"\n"));
    assert!(!form.contains("content"));
    assert!(form.contains("# trailing comment"));
    assert!(
        form.find("[[body.fields]]").unwrap() < form.find("[settings]").unwrap(),
        "{form}"
    );
    assert_eq!(toml::from_str::<Request>(&form).unwrap(), request);

    request.body = Body::Text {
        content: "line one\nline two\n".into(),
        content_type: Some("text/csv".into()),
    };
    ws.save_request(&id, &request, None).unwrap();
    let text = read(dir.path(), "requests/users/create-user.toml");
    assert!(
        text.contains("content = '''\nline one\nline two\n'''\n"),
        "{text}"
    );
    assert!(!text.contains("body.fields"));
    assert_eq!(toml::from_str::<Request>(&text).unwrap(), request);

    request.body = Body::None;
    ws.save_request(&id, &request, None).unwrap();
    let none = read(dir.path(), "requests/users/create-user.toml");
    assert!(!none.contains("[body]"));
    assert!(none.contains("[settings] # all optional"));
    assert_eq!(toml::from_str::<Request>(&none).unwrap(), request);
}

#[test]
fn new_request_files_use_pretty_output_and_literal_json() {
    let (dir, mut ws) = scratch();
    let mut request = Request::new(
        "Update user",
        Method::new("patch").unwrap(),
        "{{base_url}}/users/1",
    );
    request
        .headers
        .push(KeyValue::new("Accept", "application/json"));
    request.body = Body::Json {
        content: "{\n  \"name\": \"Grace\",\n  \"bio\": \"line\\nbreak\"\n}\n".into(),
    };
    let id = id("users/update-user");
    let revision = ws.save_request(&id, &request, None).unwrap();
    let text = read(dir.path(), "requests/users/update-user.toml");
    assert_eq!(
        text,
        "name = \"Update user\"\nmethod = \"PATCH\"\nurl = \"{{base_url}}/users/1\"\n\n\
         [[headers]]\nname = \"Accept\"\nvalue = \"application/json\"\n\n\
         [body]\ntype = \"json\"\ncontent = '''\n{\n  \"name\": \"Grace\",\n  \"bio\": \"line\\nbreak\"\n}\n'''\n"
    );
    assert_eq!(revision, Revision::of(&text));
    let reloaded = Workspace::load(ws.store().clone()).unwrap();
    assert_eq!(reloaded.request(&id).unwrap().0, &request);
}

#[test]
fn delete_request() {
    let (dir, mut ws) = scratch();
    let id = id("health");
    ws.delete_request(&id, None).unwrap();
    assert!(!dir.path().join("requests/health.toml").exists());
    assert!(ws.request(&id).is_none());
    assert!(matches!(
        ws.delete_request(&id, None),
        Err(WorkspaceError::RequestNotFound(_))
    ));
}

#[test]
fn init_then_load() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FsStore::new(dir.path()));
    let ws = Workspace::init(store.clone(), "My API").unwrap();
    assert_eq!(ws.manifest().name, "My API");
    assert_eq!(ws.manifest().format, 1);
    assert_eq!(ws.manifest().default_environment.as_deref(), Some("dev"));
    assert!(uuid_like(&ws.manifest().id));
    assert!(ws.environment("dev").is_some());
    assert_eq!(ws.requests().count(), 0);
    assert!(ws.tree().is_empty());
    assert!(dir.path().join("requests").is_dir());
    assert_eq!(read(dir.path(), ".gitignore"), ".dispatcher/\n");
    assert!(read(dir.path(), "dispatcher.toml").starts_with("format = 1\nname = \"My API\"\n"));

    let again = Workspace::load(store.clone()).unwrap();
    assert_eq!(again.manifest(), ws.manifest());
    assert!(matches!(
        Workspace::init(store, "x"),
        Err(WorkspaceError::AlreadyInitialized)
    ));

    // An existing .gitignore is left alone.
    let other = tempfile::tempdir().unwrap();
    fs::write(other.path().join(".gitignore"), "target/\n").unwrap();
    Workspace::init(Arc::new(FsStore::new(other.path())), "Other").unwrap();
    assert_eq!(read(other.path(), ".gitignore"), "target/\n");
    let opened = Workspace::open(&other.path().join("requests")).unwrap();
    assert_eq!(opened.manifest().name, "Other");
}

fn uuid_like(s: &str) -> bool {
    s.len() == 36 && s.chars().filter(|c| *c == '-').count() == 4
}

#[test]
fn atomic_writes_leave_no_temp_files() {
    let (dir, mut ws) = scratch();
    let id = id("users/create-user");
    let mut request = ws.request(&id).unwrap().0.clone();
    for i in 0..5 {
        request.url = format!("{{{{base_url}}}}/users/{i}");
        ws.save_request(&id, &request, None).unwrap();
    }
    ws.save_request(&RequestId::new("new/one").unwrap(), &request, None)
        .unwrap();
    let mut files = Vec::new();
    all_files(dir.path(), &mut files);
    let stray: Vec<_> = files
        .iter()
        .filter(|p| p.file_name().unwrap().to_string_lossy().contains(".tmp-"))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
    assert_eq!(files.len(), 8);
}

#[test]
fn stale_revision_is_a_conflict() {
    let (dir, mut ws) = scratch();
    let id = id("users/create-user");
    let path = dir.path().join("requests/users/create-user.toml");
    let (request, loaded) = ws.request(&id).map(|(r, rev)| (r.clone(), rev)).unwrap();
    assert_eq!(loaded, Revision::of(fs::read(&path).unwrap()));

    // A client saves first...
    let mut first = request.clone();
    first.name = "First".into();
    let after_first = ws.save_request(&id, &first, Some(loaded)).unwrap();
    assert_ne!(after_first, loaded);
    assert_eq!(after_first, Revision::of(fs::read(&path).unwrap()));

    // ...so a second client holding the old revision conflicts.
    let mut second = request.clone();
    second.name = "Second".into();
    let err = ws.save_request(&id, &second, Some(loaded)).unwrap_err();
    let WorkspaceError::Conflict {
        id: conflict_id,
        current,
    } = err
    else {
        panic!("expected Conflict, got {err:?}");
    };
    assert_eq!(conflict_id, id);
    assert_eq!(current, Some(after_first));
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains("name = \"First\"")
    );

    // A hand edit on disk also conflicts, and reload picks it up.
    let edited = fs::read_to_string(&path)
        .unwrap()
        .replace("name = \"First\"", "name = \"Edited\"");
    fs::write(&path, &edited).unwrap();
    assert!(matches!(
        ws.save_request(&id, &second, Some(after_first)),
        Err(WorkspaceError::Conflict { current: Some(rev), .. }) if rev == Revision::of(&edited)
    ));
    assert!(matches!(
        ws.delete_request(&id, Some(after_first)),
        Err(WorkspaceError::Conflict { .. })
    ));
    ws.reload_request(&id).unwrap();
    let (reloaded, rev) = ws.request(&id).unwrap();
    assert_eq!(reloaded.name, "Edited");
    assert_eq!(rev, Revision::of(&edited));
    ws.save_request(&id, &second, Some(rev)).unwrap();

    // Deleted on disk: conflict with no current revision.
    let rev = ws.request(&id).unwrap().1;
    fs::remove_file(&path).unwrap();
    assert!(matches!(
        ws.save_request(&id, &second, Some(rev)),
        Err(WorkspaceError::Conflict { current: None, .. })
    ));
    // `None` writes unconditionally.
    ws.save_request(&id, &second, None).unwrap();
    assert!(path.exists());
}

#[test]
fn reload_file_tracks_external_changes() {
    let (dir, mut ws) = scratch();
    let rel = Path::new("requests/users/create-user.toml");

    fs::write(dir.path().join(rel), "name = ").unwrap();
    ws.reload_file(rel).unwrap();
    assert!(ws.request(&id("users/create-user")).is_none());
    assert_eq!(ws.diagnostics().len(), 1);

    fs::write(
        dir.path().join(rel),
        "name = \"Back\"\nmethod = \"GET\"\nurl = \"/\"\n",
    )
    .unwrap();
    ws.reload_file(rel).unwrap();
    assert_eq!(ws.request(&id("users/create-user")).unwrap().0.name, "Back");
    assert!(ws.diagnostics().is_empty());

    fs::remove_file(dir.path().join(rel)).unwrap();
    ws.reload_file(rel).unwrap();
    assert!(ws.request(&id("users/create-user")).is_none());

    fs::write(dir.path().join("environments/qa.toml"), "name = \"QA\"\n").unwrap();
    ws.reload_file(Path::new("environments/qa.toml")).unwrap();
    assert_eq!(ws.environment("qa").unwrap().name.as_deref(), Some("QA"));

    // Not a workspace file: ignored.
    ws.reload_file(Path::new("notes.txt")).unwrap();
}

const WITH_UNKNOWN_KEYS: &str = r#"name = "Unknown keys"
method = "GET"
url = "https://example.com"
tags = ["a", "b"] # from a newer version

[[headers]]
name = "Accept"
value = "*/*"
note = "hand-written"

[settings]
timeout_ms = 1000
retries = 3

[docs]
summary = "kept"
"#;

#[test]
fn unknown_keys_survive_an_edit_and_are_warned_about() {
    let (dir, _) = scratch();
    let rel = "requests/unknown.toml";
    fs::write(dir.path().join(rel), WITH_UNKNOWN_KEYS).unwrap();
    let mut ws = Workspace::load(Arc::new(FsStore::new(dir.path()))).unwrap();

    let warnings: Vec<String> = ws.diagnostics().iter().map(|d| d.to_string()).collect();
    assert_eq!(
        warnings,
        [
            "requests/unknown.toml:4:1: unknown key `tags` is ignored (it is kept when the file is saved)",
            "requests/unknown.toml:9:1: unknown key `headers[0].note` is ignored (it is kept when the file is saved)",
            "requests/unknown.toml:13:1: unknown key `settings.retries` is ignored (it is kept when the file is saved)",
            "requests/unknown.toml:15:2: unknown key `docs` is ignored (it is kept when the file is saved)",
        ]
    );
    assert!(
        ws.diagnostics()
            .iter()
            .all(|d| d.severity == dispatcher_core::Severity::Warning)
    );

    let id = id("unknown");
    let (request, revision) = ws.request(&id).map(|(r, rev)| (r.clone(), rev)).unwrap();
    // Unchanged: byte-identical, unknown keys included.
    ws.save_request(&id, &request, Some(revision)).unwrap();
    assert_eq!(read(dir.path(), rel), WITH_UNKNOWN_KEYS);

    // Edit known keys, and remove one (timeout_ms).
    let mut edited = request.clone();
    edited.url = "https://example.com/v2".into();
    edited.headers[0].value = "application/json".into();
    edited.settings.timeout_ms = None;
    edited.settings.follow_redirects = Some(false);
    ws.save_request(&id, &edited, None).unwrap();
    assert_eq!(
        read(dir.path(), rel),
        r#"name = "Unknown keys"
method = "GET"
url = "https://example.com/v2"
tags = ["a", "b"] # from a newer version

[[headers]]
name = "Accept"
value = "application/json"
note = "hand-written"

[settings]
retries = 3
follow_redirects = false

[docs]
summary = "kept"
"#
    );
    // The warnings are still there after the save.
    assert_eq!(ws.diagnostics().len(), 4);
}

#[test]
fn unknown_keys_in_manifest_and_environments_survive() {
    let (dir, _) = scratch();
    let env = "name = \"QA\"\ncolor = \"red\"\n\n[secrets]\ntoken = { description = \"t\", rotate = 30 }\n";
    fs::write(dir.path().join("environments/qa.toml"), env).unwrap();
    let ws = Workspace::load(Arc::new(FsStore::new(dir.path()))).unwrap();
    let paths: Vec<String> = ws.diagnostics().iter().map(|d| d.message.clone()).collect();
    assert_eq!(
        paths,
        [
            "unknown key `color` is ignored (it is kept when the file is saved)",
            "unknown key `secrets.token.rotate` is ignored (it is kept when the file is saved)",
        ]
    );
    let mut value = ws.environment("qa").unwrap().clone();
    value.name = Some("Quality".into());
    let rendered = render(Some(env), &value).unwrap();
    assert_eq!(
        rendered,
        "name = \"Quality\"\ncolor = \"red\"\n\n[secrets]\ntoken = { description = \"t\", rotate = 30 }\n"
    );

    let manifest_src = read(dir.path(), "dispatcher.toml") + "\n[plugins]\nfoo = true\n";
    let manifest: Manifest = toml::from_str(&manifest_src).unwrap();
    assert_eq!(
        render(Some(&manifest_src), &manifest).unwrap(),
        manifest_src
    );
}
