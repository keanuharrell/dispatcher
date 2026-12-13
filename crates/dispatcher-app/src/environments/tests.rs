//! Environment editor tests against an embedded host (memory secrets, no
//! HTTP) on a temp copy of `tests/fixtures/basic` (environments `dev`, with
//! `base_url` and the secrets `token` and `password`, and `prod`).

use std::{path::Path, sync::Arc, time::Duration};

use dispatcher_core::action::{Caller, Invocation};
use dispatcher_host::Host;
use gpui::{TestAppContext, VisualTestContext};

use super::*;

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Runs the executor until `done` holds; host work runs on its own threads.
fn wait_until(cx: &mut VisualTestContext, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for the backend");
}

struct Harness<'a> {
    host: Host,
    editor: Entity<EnvEditor>,
    cx: &'a mut VisualTestContext,
    dir: tempfile::TempDir,
}

fn open(cx: &mut TestAppContext) -> Harness<'_> {
    cx.executor().allow_parking();
    cx.update(crate::app::init);
    let host = Host::builder()
        .memory_secrets()
        .http(false)
        .build()
        .unwrap();
    let api = Api::embedded(Arc::new(host.clone()), "test");
    let dir = tempfile::tempdir().unwrap();
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic"),
        dir.path(),
    );
    let root = dir.path().to_owned();
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let view_slot = slot.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let editor = cx.new(|cx| EnvEditor::new(api, root, Some("dev".into()), window, cx));
        let focus = editor.read(cx).focus_handle.clone();
        focus.focus(window, cx);
        *view_slot.borrow_mut() = Some(editor.clone());
        ui::Root::new(editor, window, cx)
    });
    let editor: Entity<EnvEditor> = slot.borrow_mut().take().unwrap();
    let mut h = Harness {
        host,
        editor,
        cx,
        dir,
    };
    h.wait(|e, _| e.env.ready().is_some() && e.secrets.ready().is_some());
    h
}

impl Harness<'_> {
    fn read<R>(&mut self, f: impl FnOnce(&EnvEditor, &App) -> R) -> R {
        self.editor.read_with(self.cx, |e, cx| f(e, cx))
    }

    fn update(&mut self, f: impl FnOnce(&mut EnvEditor, &mut Window, &mut Context<EnvEditor>)) {
        self.editor.update_in(self.cx, f);
    }

    fn wait(&mut self, mut done: impl FnMut(&EnvEditor, &App) -> bool) {
        let editor = self.editor.clone();
        wait_until(self.cx, |cx| editor.read_with(cx, |e, cx| done(e, cx)));
    }

    fn file(&self, env: &str) -> String {
        std::fs::read_to_string(env_file(self.dir.path(), env)).unwrap()
    }

    fn source(&mut self, name: &str) -> Option<String> {
        self.read(|e, _| {
            e.secrets
                .ready()
                .and_then(|s| s.iter().find(|s| s.name == name).cloned())
                .and_then(|s| s.source)
        })
    }

    fn call(&self, action: &str, input: serde_json::Value) -> serde_json::Value {
        let caller = Caller::Ui {
            client: "other-window".into(),
        };
        futures::executor::block_on(self.host.invoke(Invocation::new(action, input, caller)))
            .unwrap()
    }
}

#[gpui::test]
fn opens_on_the_environment_with_base_url_first(cx: &mut TestAppContext) {
    let mut h = open(cx);
    let (selected, draft, envs) = h.read(|e, cx| (e.selected.clone(), e.draft(cx), e.env_keys()));
    assert_eq!(selected.as_deref(), Some("dev"));
    assert_eq!(envs, ["dev", "prod"]);
    assert_eq!(
        draft,
        [("base_url".to_owned(), "http://localhost:8080".to_owned())]
    );
    // Declared, nothing stored yet.
    assert_eq!(h.source("token"), None);
    assert!(!h.read(|e, _| e.dirty));

    h.update(|e, window, cx| e.select("prod".into(), window, cx));
    h.wait(|e, _| e.env.ready().is_some_and(|env| env.env == "prod"));
}

#[gpui::test]
fn editing_a_variable_saves_through_the_action(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.update(|e, window, cx| e.set_row(0, "base_url", "http://localhost:9090", window, cx));
    h.update(|e, window, cx| e.add_var(window, cx));
    h.update(|e, window, cx| e.set_row(1, "tenant", "acme", window, cx));
    assert!(h.read(|e, _| e.dirty));
    // ⌘S, as the user presses it.
    h.cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-s"
    } else {
        "ctrl-s"
    });
    h.wait(|e, _| !e.dirty && !e.saving);
    let file = h.file("dev");
    assert!(
        file.contains("base_url = \"http://localhost:9090\""),
        "{file}"
    );
    assert!(file.contains("tenant = \"acme\""), "{file}");
    // Comments survive (toml_edit through the action).
    assert!(file.contains("# Names only."), "{file}");

    // Removing a row removes the var.
    let id = h.read(|e, _| e.rows[1].id);
    h.update(|e, _, cx| e.remove_var(id, cx));
    h.update(|e, window, cx| e.save(window, cx));
    h.wait(|e, _| !e.dirty && !e.saving);
    assert!(!h.file("dev").contains("tenant"));
}

#[gpui::test]
fn invalid_names_are_shown_inline_and_not_saved(cx: &mut TestAppContext) {
    let mut h = open(cx);
    let before = h.file("dev");
    h.update(|e, window, cx| e.add_var(window, cx));
    h.update(|e, window, cx| e.set_row(1, "bad name", "x", window, cx));
    let errors = h.read(|e, _| e.row_errors.clone());
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].row, 1);
    h.update(|e, window, cx| e.save(window, cx));
    h.cx.run_until_parked();
    assert_eq!(h.file("dev"), before, "nothing is sent");

    // Fixed: the error goes away and the save goes through.
    h.update(|e, window, cx| e.set_row(1, "good_name", "x", window, cx));
    assert!(h.read(|e, _| e.row_errors.is_empty()));
    h.update(|e, window, cx| e.save(window, cx));
    h.wait(|e, _| !e.dirty);
    assert!(h.file("dev").contains("good_name = \"x\""));

    // A secret name with a pasted value is refused without echoing it.
    h.update(|e, window, cx| {
        e.set_new_secret("api_key=sk-live-123", "", window, cx);
        e.declare_secret(window, cx);
    });
    let error = h.read(|e, _| e.secret_error.clone()).unwrap();
    assert!(!error.contains("sk-live-123"), "{error}");
}

#[gpui::test]
fn a_secret_value_goes_from_the_masked_field_to_the_store(cx: &mut TestAppContext) {
    const VALUE: &str = "s3cret-value-never-shown";
    let mut h = open(cx);
    h.update(|e, window, cx| e.prompt_secret("token".into(), window, cx));
    h.cx.run_until_parked();
    let input = h.read(|e, _| e.secret_input()).expect("the dialog's input");
    assert!(
        input.read_with(h.cx, |s, _| s.presentation().is_masked()),
        "masked"
    );
    // Typed into the focused field, then Enter.
    h.cx.simulate_input(VALUE);
    assert_eq!(input.read_with(h.cx, |s, _| s.value().to_string()), VALUE);
    h.cx.simulate_keystrokes("enter");
    h.wait(|e, _| {
        e.secrets
            .ready()
            .is_some_and(|s| s.iter().any(|s| s.name == "token" && s.source.is_some()))
    });
    assert_eq!(h.source("token").as_deref(), Some("memory"));
    // The field was cleared and dropped; the value is nowhere in the view.
    assert_eq!(input.read_with(h.cx, |s, _| s.value().to_string()), "");
    assert!(h.read(|e, _| e.secret_input().is_none()));
    let shown = h.read(|e, cx| {
        let mut text = format!("{:?} {:?}", e.notices, e.draft(cx));
        text.push_str(&serde_json::to_string(&e.secrets.ready()).unwrap());
        text.push_str(&serde_json::to_string(&e.env.ready()).unwrap());
        text
    });
    assert!(!shown.contains(VALUE), "{shown}");
    assert!(!h.file("dev").contains(VALUE));
    // It is in the store, where requests read it.
    let stored = h
        .host
        .secrets()
        .get(&dispatcher_core::secrets::SecretKey::new(
            "6f1c2d7e-3b4a-4c5d-8e9f-0a1b2c3d4e5f",
            "dev",
            "token",
        ))
        .unwrap()
        .unwrap();
    assert_eq!(stored.expose(), VALUE);
}

#[gpui::test]
fn removing_a_secret_asks_first(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.call(
        "secret.set",
        json!({
            "workspace_id": "6f1c2d7e-3b4a-4c5d-8e9f-0a1b2c3d4e5f",
            "environment": "dev", "name": "password", "value": "pw"
        }),
    );
    h.update(|e, window, cx| e.load_secrets(window, cx));
    h.wait(|e, _| {
        e.secrets
            .ready()
            .is_some_and(|s| s.iter().any(|s| s.name == "password" && s.source.is_some()))
    });
    // The first step only opens the confirmation.
    h.update(|e, window, cx| e.request_remove_secret("password".into(), window, cx));
    h.cx.run_until_parked();
    assert_eq!(h.source("password").as_deref(), Some("memory"));
    // Confirmed.
    h.update(|e, window, cx| {
        ui::close_dialog(window, cx);
        e.remove_secret("password".into(), window, cx)
    });
    h.wait(|e, _| {
        e.secrets
            .ready()
            .is_some_and(|s| s.iter().any(|s| s.name == "password" && s.source.is_none()))
    });
    // Declared still.
    assert!(h.file("dev").contains("password"));
}

#[gpui::test]
fn declaring_a_secret_writes_the_name_only(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.update(|e, window, cx| {
        e.set_new_secret("client_secret", "OAuth client secret", window, cx);
        e.declare_secret(window, cx);
    });
    h.wait(|e, _| {
        e.env
            .ready()
            .is_some_and(|env| env.environment.secrets.contains_key("client_secret"))
    });
    let file = h.file("dev");
    assert!(file.contains("OAuth client secret"), "{file}");
    // Then it asks for the value.
    h.cx.run_until_parked();
    assert!(h.read(|e, _| e.secret_input().is_some()));

    h.update(|e, window, cx| {
        ui::close_dialog(window, cx);
        e.undeclare_secret("client_secret".into(), window, cx);
    });
    h.wait(|e, _| {
        e.env
            .ready()
            .is_some_and(|env| !env.environment.secrets.contains_key("client_secret"))
    });
}

#[gpui::test]
fn a_new_environment_copies_vars_and_secret_names(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.update(|e, window, cx| e.show_new(window, cx));
    assert_eq!(h.read(|e, _| e.mode), Mode::New);
    // An existing key and an invalid one are refused inline.
    h.update(|e, window, cx| {
        e.set_new_form("prod", "", None, window, cx);
        e.create_environment(window, cx);
    });
    assert!(
        h.read(|e, _| e.new_error.clone())
            .unwrap()
            .contains("already exists")
    );
    h.update(|e, window, cx| {
        e.set_new_form("../etc", "", None, window, cx);
        e.create_environment(window, cx);
    });
    assert!(h.read(|e, _| e.new_error.is_some()));

    h.update(|e, window, cx| {
        e.set_new_form("staging", "Staging", Some("dev"), window, cx);
        e.create_environment(window, cx);
    });
    h.wait(|e, _| {
        e.mode == Mode::Edit
            && e.selected.as_deref() == Some("staging")
            && e.env_keys().contains(&"staging".to_owned())
    });
    let file = h.file("staging");
    assert!(file.contains("name = \"Staging\""), "{file}");
    assert!(
        file.contains("base_url = \"http://localhost:8080\""),
        "{file}"
    );
    assert!(file.contains("token"), "{file}");
    // Values are not copied.
    h.wait(|e, _| e.secrets.ready().is_some_and(|s| !s.is_empty()));
    assert_eq!(h.source("token"), None);
}

#[gpui::test]
fn changes_from_elsewhere_show_up(cx: &mut TestAppContext) {
    let mut h = open(cx);
    // Another client (the CLI, an agent) edits the file.
    h.call(
        "environment.update",
        json!({ "workspace": h.dir.path(), "env": "dev", "vars": { "region": "eu" } }),
    );
    h.wait(|e, cx| e.draft(cx).iter().any(|(k, v)| k == "region" && v == "eu"));

    // With unsaved edits, the edits stay and the file is marked as changed.
    h.update(|e, window, cx| e.set_row(0, "base_url", "http://mine", window, cx));
    h.call(
        "environment.update",
        json!({ "workspace": h.dir.path(), "env": "dev", "vars": { "region": "us" } }),
    );
    h.wait(|e, _| e.stale);
    assert!(h.read(|e, cx| e.draft(cx)[0].1 == "http://mine"));
    // Saving sends only the edited var: the other change survives.
    h.update(|e, window, cx| e.save(window, cx));
    h.wait(|e, _| !e.dirty && !e.saving);
    let file = h.file("dev");
    assert!(
        file.contains("http://mine") && file.contains("region = \"us\""),
        "{file}"
    );
}

#[gpui::test]
fn escape_with_unsaved_edits_warns_first(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.update(|e, window, cx| e.set_row(0, "base_url", "http://changed", window, cx));
    h.cx.simulate_keystrokes("escape");
    assert!(h.read(|e, _| e.discard_armed), "warned, not closed");
    assert!(h.read(|e, _| e.notices.iter().any(|n| n.starts_with("Unsaved changes"))));
}
