//! App tests against an embedded host (memory secrets, no HTTP) on a temp
//! copy of `tests/fixtures/basic`.

use std::{path::Path, sync::Arc, time::Duration};

use dispatcher_host::Host;
use gpui::{TestAppContext, VisualTestContext};

use super::*;
use crate::request_editor::SAVE_DEBOUNCE;

const WORKSPACE_ID: &str = "6f1c2d7e-3b4a-4c5d-8e9f-0a1b2c3d4e5f";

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

/// A temp copy of the `basic` fixture.
fn fixture() -> tempfile::TempDir {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic");
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&src, dir.path());
    dir
}

/// Runs the GPUI executor until `done` holds. Host work runs on its own
/// tokio threads, so this also waits in real time between checks.
fn wait_until(cx: &mut VisualTestContext, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    for _ in 0..500 {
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
    app: Entity<DispatcherApp>,
    cx: &'a mut VisualTestContext,
    dir: tempfile::TempDir,
}

fn open(cx: &mut TestAppContext) -> Harness<'_> {
    cx.executor().allow_parking();
    cx.update(init);
    let host = Host::builder()
        .memory_secrets()
        .http(false)
        .build()
        .unwrap();
    let api = Api::embedded(Arc::new(host.clone()), "test");
    let dir = fixture();
    let path = dir.path().to_owned();
    // Wrapped in gpui-component's Root, which hosts notifications.
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let app_slot = slot.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let app = cx.new(|cx| {
            let mut app = DispatcherApp::new(api, false, window, cx);
            app.open_workspace(path, window, cx);
            app
        });
        *app_slot.borrow_mut() = Some(app.clone());
        ui::Root::new(app, window, cx)
    });
    let app: Entity<DispatcherApp> = slot.borrow_mut().take().unwrap();
    wait_until(cx, |cx| {
        app.read_with(cx, |app, cx| {
            app.request_editor.read(cx).request_id().is_some()
        })
    });
    Harness { host, app, cx, dir }
}

impl Harness<'_> {
    fn url(&mut self) -> String {
        self.app.read_with(self.cx, |app, cx| {
            app.request_editor
                .read(cx)
                .draft(cx)
                .map(|r| r.url)
                .unwrap_or_default()
        })
    }

    fn selected(&mut self) -> Option<String> {
        self.app
            .read_with(self.cx, |app, cx| app.selected_request(cx))
    }

    fn select(&mut self, id: &str) {
        let sidebar = self.app.read_with(self.cx, |app, _| app.sidebar.clone());
        sidebar.update(self.cx, |s, cx| s.select(id, cx));
        let app = self.app.clone();
        wait_until(self.cx, |cx| {
            app.read_with(cx, |app, cx| app.selected_request(cx))
                .as_deref()
                == Some(id)
        });
    }

    fn file(&self, id: &str) -> std::path::PathBuf {
        self.dir.path().join("requests").join(format!("{id}.toml"))
    }

    /// Types `text` at the end of the URL, as a user would.
    fn type_in_url(&mut self, text: &str) {
        let url = self
            .app
            .read_with(self.cx, |app, cx| app.request_editor.read(cx).url_input());
        self.cx.update(|window, cx| {
            let focus = gpui::Focusable::focus_handle(url.read(cx), cx);
            focus.focus(window, cx);
        });
        self.cx.simulate_keystrokes("cmd-right");
        self.cx.simulate_input(text);
    }

    fn editor<R>(&mut self, f: impl FnOnce(&RequestEditor, &App) -> R) -> R {
        self.app
            .read_with(self.cx, |app, cx| f(app.request_editor.read(cx), cx))
    }

    fn emit_changed(&self, id: &str) {
        self.host.events().emit(Event::RequestChanged {
            workspace_id: WORKSPACE_ID.into(),
            id: id.into(),
        });
    }
}

#[gpui::test]
fn opening_a_workspace_fills_the_tree(cx: &mut TestAppContext) {
    let mut h = open(cx);
    let ids = h
        .app
        .read_with(h.cx, |app, cx| app.sidebar.read(cx).request_ids());
    assert_eq!(
        ids,
        [
            "forms/login",
            "health",
            "users/create-user",
            "users/list-users"
        ]
    );
    let ws = h
        .app
        .read_with(h.cx, |app, _| app.workspace.as_ref().map(|w| w.id.clone()));
    assert_eq!(ws.as_deref(), Some(WORKSPACE_ID));
    // The first request opens at once.
    assert_eq!(h.selected().as_deref(), Some("forms/login"));
    let env = h.app.read_with(h.cx, |app, cx| app.selected_env(cx));
    assert_eq!(env.as_deref(), Some("dev"));
}

#[gpui::test]
fn selecting_a_request_loads_the_editor(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.select("users/list-users");
    let draft = h.editor(|e, cx| e.draft(cx)).unwrap();
    assert_eq!(draft.url, "{{base_url}}/users");
    assert_eq!(draft.method.as_str(), "GET");
    assert_eq!(draft.query.len(), 2);
    assert_eq!(draft.headers.len(), 2);
    assert!(!draft.headers[1].enabled, "X-Debug is disabled in the file");
}

#[gpui::test]
fn url_edits_are_saved_after_the_debounce(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.select("users/list-users");
    let before = h.editor(|e, _| e.revision());
    h.type_in_url("?v=2");
    assert_eq!(h.url(), "{{base_url}}/users?v=2");
    // Nothing is saved before the pause.
    h.cx.run_until_parked();
    assert_eq!(h.editor(|e, _| e.saves), 0);

    h.cx.executor().advance_clock(SAVE_DEBOUNCE);
    let app = h.app.clone();
    wait_until(h.cx, |cx| {
        app.read_with(cx, |app, cx| {
            let e = app.request_editor.read(cx);
            e.saves == 1 && !e.has_pending_edit()
        })
    });
    let text = std::fs::read_to_string(h.file("users/list-users")).unwrap();
    assert!(text.contains(r#"url = "{{base_url}}/users?v=2""#), "{text}");
    assert!(text.contains("X-Debug"), "the rest of the file is kept");
    assert_ne!(
        before,
        h.editor(|e, _| e.revision()),
        "keeps the new revision"
    );
}

#[gpui::test]
fn external_changes_reload_the_editor(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.select("users/list-users");
    let path = h.file("users/list-users");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("/users\"", "/people\"")).unwrap();
    h.emit_changed("users/list-users");
    let app = h.app.clone();
    wait_until(h.cx, |cx| {
        app.read_with(cx, |app, cx| {
            app.request_editor.read(cx).draft(cx).map(|r| r.url)
                == Some("{{base_url}}/people".into())
        })
    });
}

#[gpui::test]
fn pending_typing_survives_an_external_change(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.select("users/list-users");
    h.type_in_url("?mine");
    // Someone else edits the file while our edit is pending.
    let path = h.file("users/list-users");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("per_page", "limit")).unwrap();
    h.emit_changed("users/list-users");
    for _ in 0..5 {
        h.cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(h.url(), "{{base_url}}/users?mine", "the reload waits");

    // The save then conflicts: the editor reloads and says so.
    h.cx.executor().advance_clock(SAVE_DEBOUNCE);
    let app = h.app.clone();
    wait_until(h.cx, |cx| {
        app.read_with(cx, |app, cx| {
            app.notices
                .iter()
                .any(|n| n == "Request changed on disk; reloaded")
                && app
                    .request_editor
                    .read(cx)
                    .draft(cx)
                    .is_some_and(|r| r.query.iter().any(|q| q.name == "limit"))
        })
    });
    assert!(!h.editor(|e, _| e.has_pending_edit()));
}

#[gpui::test]
fn new_request_creates_a_file_and_selects_it(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.select("users/list-users");
    h.app
        .update_in(h.cx, |app, window, cx| app.new_request(window, cx));
    let app = h.app.clone();
    wait_until(h.cx, |cx| {
        app.read_with(cx, |app, cx| app.selected_request(cx))
            .as_deref()
            == Some("users/new-request")
    });
    assert!(h.file("users/new-request").exists());
}

#[gpui::test]
fn collapsed_folders_stay_collapsed_across_refreshes(cx: &mut TestAppContext) {
    let mut h = open(cx);
    let sidebar = h.app.read_with(h.cx, |app, _| app.sidebar.clone());
    h.cx.update(|window, cx| {
        sidebar.update(cx, |s, cx| s.focus_folder("dir:users", window, cx));
    });
    h.cx.simulate_keystrokes("left");
    let expanded =
        |h: &mut Harness, id: &str| sidebar.read_with(h.cx, |s, cx| s.folder_expanded(id, cx));
    assert_eq!(expanded(&mut h, "dir:users"), Some(false));
    assert_eq!(
        sidebar.read_with(h.cx, |s, _| s.collapsed_folders()),
        ["dir:users"]
    );

    h.select("health");
    // Something changed elsewhere: the tree is read again.
    h.app
        .update_in(h.cx, |app, window, cx| app.refresh_tree(window, cx));
    let app = h.app.clone();
    wait_until(h.cx, |cx| app.read_with(cx, |app, _| !app.refreshing));
    assert_eq!(
        expanded(&mut h, "dir:users"),
        Some(false),
        "still collapsed"
    );
    assert_eq!(expanded(&mut h, "dir:forms"), Some(true));
    let selected = sidebar.read_with(h.cx, |s, cx| s.selected_row(cx));
    assert_eq!(selected.as_deref(), Some("health"), "selection is kept");
    assert_eq!(h.selected().as_deref(), Some("health"));
}

#[gpui::test]
fn custom_methods_load_validate_and_save(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.select("health");
    let path = h.file("health");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace(r#""GET""#, r#""PROPFIND""#)).unwrap();
    h.emit_changed("health");
    let app = h.app.clone();
    wait_until(h.cx, |cx| {
        app.read_with(cx, |app, cx| {
            app.request_editor
                .read(cx)
                .draft(cx)
                .is_some_and(|r| r.method.as_str() == "PROPFIND")
        })
    });
    // A loaded custom method shows in the select and isn't "changed".
    assert_eq!(
        h.editor(|e, cx| e.method_select_value(cx)).as_deref(),
        Some("PROPFIND")
    );
    assert_eq!(h.editor(|e, cx| e.unsaved_patch(cx)), None);

    // "Custom…" opens a field; an invalid method is refused, not saved.
    let editor = h.app.read_with(h.cx, |app, _| app.request_editor.clone());
    h.cx.update(|window, cx| {
        editor.update(cx, |e, cx| {
            e.choose_method(present::CUSTOM_METHOD, window, cx)
        });
    });
    let input = h.editor(|e, _| e.custom_method_input()).unwrap();
    assert_eq!(
        input.read_with(h.cx, |s, _| s.value().to_string()),
        "PROPFIND"
    );
    h.cx.simulate_keystrokes("secondary-a");
    h.cx.simulate_input("my method");
    h.cx.simulate_keystrokes("enter");
    assert!(h.editor(|e, _| e.method_error().is_some()));
    assert!(
        h.editor(|e, _| e.custom_method_input().is_some()),
        "stays open"
    );
    assert_eq!(h.editor(|e, cx| e.unsaved_patch(cx)), None);
    // Escape gives up: the select is back, unchanged.
    h.cx.simulate_keystrokes("escape");
    assert!(h.editor(|e, _| e.custom_method_input().is_none()));
    assert_eq!(
        h.editor(|e, cx| e.method_select_value(cx)).as_deref(),
        Some("PROPFIND")
    );

    h.cx.update(|window, cx| {
        editor.update(cx, |e, cx| {
            e.choose_method(present::CUSTOM_METHOD, window, cx)
        });
    });
    h.cx.simulate_keystrokes("secondary-a");
    h.cx.simulate_input("purge");
    h.cx.simulate_keystrokes("enter");
    assert_eq!(h.editor(|e, _| e.method_error().map(str::to_owned)), None);
    assert_eq!(
        h.editor(|e, cx| e.method_select_value(cx)).as_deref(),
        Some("PURGE")
    );
    h.cx.executor().advance_clock(SAVE_DEBOUNCE);
    wait_until(h.cx, |cx| {
        app.read_with(cx, |app, cx| {
            !app.request_editor.read(cx).has_pending_edit()
        })
    });
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(r#"method = "PURGE""#), "{text}");
}

#[gpui::test]
fn url_variables_are_highlighted_and_unknown_ones_flagged(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.select("users/list-users");
    let url = h.editor(|e, _| e.url_input());
    let ranges = |h: &mut Harness| url.read_with(h.cx, |_, cx| ui::highlighted_ranges(&url, cx));
    // `{{base_url}}` is defined by the dev environment.
    assert_eq!(ranges(&mut h), vec![(0..12)]);
    assert_eq!(h.editor(|e, _| e.url_hint().map(str::to_owned)), None);

    h.type_in_url("/{{user_idd}}");
    assert_eq!(ranges(&mut h), [0..12, 19..31]);
    assert_eq!(
        h.editor(|e, _| e.url_hint().map(str::to_owned)).as_deref(),
        Some("{{user_idd}} is not defined in the workspace or the dev environment")
    );

    // An unterminated `{{` is plain text with a hint, never a panic.
    h.type_in_url("/{{oops");
    assert!(ranges(&mut h).is_empty());
    let hint = h.editor(|e, _| e.url_hint().map(str::to_owned));
    assert!(hint.is_some_and(|h| h.starts_with("Invalid template")));
}

/// A JSON response with `body`, as `response.get` returns it.
fn json_response(body: &str) -> ResponseView {
    serde_json::from_value(json!({
        "id": "r1",
        "workspace_id": WORKSPACE_ID,
        "received_at_ms": 0,
        "status": 200,
        "http_version": "HTTP/1.1",
        "url": "http://localhost/users",
        "headers": [{ "name": "content-type", "value": "application/json" }],
        "timing": { "total_ms": 1.0 },
        "redirects": [],
        "body_size": body.len(),
        "body": body,
        "body_truncated": false,
    }))
    .unwrap()
}

#[gpui::test]
fn cmd_f_searches_the_response_body(cx: &mut TestAppContext) {
    let h = open(cx);
    let viewer = h.app.read_with(h.cx, |app, _| app.response_viewer.clone());
    // About 2 MiB of JSON, the most the viewer loads.
    let users: Vec<_> = (0..20_000)
        .map(|i| json!({ "id": i, "name": format!("User {i}"), "email": format!("u{i}@example.com"), "bio": "x".repeat(40) }))
        .collect();
    let body = serde_json::to_string(&json!({ "users": users, "next": "Needle" })).unwrap();
    assert!(body.len() > 1_500_000, "{}", body.len());
    h.cx.update(|window, cx| {
        viewer.update(cx, |v, cx| v.set_response(json_response(&body), window, cx));
    });
    let v = viewer.clone();
    wait_until(h.cx, |cx| {
        v.read_with(cx, |v, cx| v.body_focus(cx).is_some())
    });
    let focus = viewer.read_with(h.cx, |v, cx| v.body_focus(cx)).unwrap();
    h.cx.update(|window, cx| focus.focus(window, cx));

    // Cmd-F on macOS, Ctrl-F elsewhere.
    h.cx.simulate_keystrokes("secondary-f");
    assert!(viewer.read_with(h.cx, |v, _| v.search_is_open()));
    h.cx.simulate_input("needle");
    // Case-insensitive by default.
    assert_eq!(viewer.read_with(h.cx, |v, cx| v.search_label(cx)), "1 of 1");

    h.cx.simulate_keystrokes("secondary-a");
    h.cx.simulate_input("user 1999");
    // "User 1999" and "User 19990".."User 19999"; the first one shown is
    // the one nearest the view (the last search scrolled to the end).
    let label = viewer.read_with(h.cx, |v, cx| v.search_label(cx));
    let (n, total) = label.split_once(" of ").unwrap();
    assert_eq!(total, "11");
    let n: usize = n.parse().unwrap();
    let at = |k: usize| format!("{} of 11", (k + 10) % 11 + 1);
    h.cx.simulate_keystrokes("enter");
    assert_eq!(
        viewer.read_with(h.cx, |v, cx| v.search_label(cx)),
        at(n + 1)
    );
    h.cx.simulate_keystrokes("shift-enter shift-enter");
    assert_eq!(
        viewer.read_with(h.cx, |v, cx| v.search_label(cx)),
        at(n + 10)
    );

    h.cx.simulate_keystrokes("escape");
    assert!(!viewer.read_with(h.cx, |v, _| v.search_is_open()));
    let back = viewer.read_with(h.cx, |v, cx| v.body_focus(cx)).unwrap();
    assert!(
        h.cx.update(|window, _| back.is_focused(window)),
        "focus returns to the body"
    );
}

#[gpui::test]
fn cmd_f_in_the_request_editor_is_not_the_response_search(cx: &mut TestAppContext) {
    let mut h = open(cx);
    let viewer = h.app.read_with(h.cx, |app, _| app.response_viewer.clone());
    h.cx.update(|window, cx| {
        viewer.update(cx, |v, cx| {
            v.set_response(json_response(r#"{"a":1}"#), window, cx)
        });
    });
    h.type_in_url("");
    // Cmd-F on macOS, Ctrl-F elsewhere.
    h.cx.simulate_keystrokes("secondary-f");
    assert!(!viewer.read_with(h.cx, |v, _| v.search_is_open()));
}

#[gpui::test]
fn folder_toml_names_and_orders_the_sidebar(cx: &mut TestAppContext) {
    let h = open(cx);
    let sidebar = h.app.read_with(h.cx, |app, _| app.sidebar.clone());
    std::fs::write(
        h.dir.path().join("requests/folder.toml"),
        "order = [\"users\"]\n",
    )
    .unwrap();
    std::fs::write(
        h.dir.path().join("requests/users/folder.toml"),
        "name = \"People\"\norder = [\"list-users\"]\n",
    )
    .unwrap();
    // What the daemon's watcher does: reload the files, then tell clients.
    let workspaces = h
        .host
        .registry()
        .services()
        .get::<dispatcher_core::state::Workspaces>()
        .unwrap();
    let handle = workspaces.resolve(Some(WORKSPACE_ID)).unwrap();
    for file in ["requests/folder.toml", "requests/users/folder.toml"] {
        handle.write().reload_file(Path::new(file)).unwrap();
        h.host.events().emit(Event::WorkspaceChanged {
            workspace_id: WORKSPACE_ID.into(),
            path: file.into(),
        });
    }
    let expected = [
        "People",
        "List users",
        "Create user",
        "forms",
        "Log in",
        "Health",
    ];
    wait_until(h.cx, |cx| {
        sidebar.read_with(cx, |s, cx| s.row_labels(cx)) == expected
    });
    // Folder ids keep the directory: expansion state and selection hold.
    assert_eq!(
        sidebar.read_with(h.cx, |s, cx| s.folder_expanded("dir:users", cx)),
        Some(true)
    );
}

#[gpui::test]
fn toggle_sidebar_flips_visibility(cx: &mut TestAppContext) {
    let h = open(cx);
    h.app.update_in(h.cx, |app, window, cx| {
        app.toggle_sidebar(&ToggleSidebar, window, cx);
    });
    assert!(!h.app.read_with(h.cx, |app, _| app.sidebar_visible));
}

#[gpui::test]
fn palette_runs_the_chosen_action(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.select("health");
    let app = h.app.clone();
    wait_until(h.cx, |cx| app.read_with(cx, |app, _| app.specs.is_some()));
    h.app.update_in(h.cx, |app, window, cx| {
        app.open_command_palette(&OpenCommandPalette, window, cx);
    });
    h.cx.run_until_parked();
    h.cx.simulate_input("send req");
    h.cx.run_until_parked();
    h.cx.simulate_keystrokes("enter");
    // No HTTP transport in this host, so the send fails readably.
    wait_until(h.cx, |cx| {
        app.read_with(cx, |app, cx| {
            matches!(
                app.response_viewer.read(cx).state(),
                crate::response_viewer::ResponseState::Failed(_)
            )
        })
    });
}

#[gpui::test]
fn cmd_enter_sends_the_selected_request(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.select("health");
    h.type_in_url("");
    // The app binds send to cmd on macOS and ctrl elsewhere (actions.rs).
    let send = if cfg!(target_os = "macos") {
        "cmd-enter"
    } else {
        "ctrl-enter"
    };
    h.cx.simulate_keystrokes(send);
    let app = h.app.clone();
    wait_until(h.cx, |cx| {
        app.read_with(cx, |app, cx| {
            matches!(
                app.response_viewer.read(cx).state(),
                crate::response_viewer::ResponseState::Failed(_)
            )
        })
    });
}

#[gpui::test]
fn follows_a_new_backend(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.select("users/list-users");
    // Settings restarted the daemon: every view now talks to another host.
    let other = Host::builder()
        .memory_secrets()
        .http(false)
        .build()
        .unwrap();
    let panel = h.app.read_with(h.cx, |app, _| app.agent_panel.clone());
    panel.update(h.cx, |p, _| p.fake_run("s-1"));
    let api = h.app.read_with(h.cx, |app, _| app.api.clone());
    api.replace_backend(Arc::new(other.clone()), "restarted");
    // A run in flight died with the old backend: it ends, with a note.
    wait_until(h.cx, |cx| panel.read_with(cx, |p, _| !p.is_running()));
    let last = panel.read_with(h.cx, |p, _| p.transcript.rows.last().cloned());
    assert!(
        matches!(&last, Some(crate::transcript::Row::End(crate::transcript::EndNote::Failed { kind: Some(k), .. })) if k == "interrupted"),
        "{last:?}"
    );
    assert_eq!(api.note(), "restarted");
    // The workspace is reopened there...
    let app = h.app.clone();
    wait_until(h.cx, |_| {
        futures::executor::block_on(other.invoke(dispatcher_core::action::Invocation::new(
            "workspace.list",
            json!({}),
            dispatcher_core::action::Caller::Cli { client: "t".into() },
        )))
        .is_ok_and(|out| out["workspaces"].as_array().is_some_and(|w| w.len() == 1))
    });
    // ...and its events reach the window.
    let path = h.file("users/list-users");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("/users\"", "/people\"")).unwrap();
    let emit = || {
        other.events().emit(Event::RequestChanged {
            workspace_id: WORKSPACE_ID.into(),
            id: "users/list-users".into(),
        })
    };
    emit();
    wait_until(h.cx, |cx| {
        // Re-emit until the new subscription is in place.
        emit();
        app.read_with(cx, |app, cx| {
            app.request_editor.read(cx).draft(cx).map(|r| r.url)
                == Some("{{base_url}}/people".into())
        })
    });
}

mod agent;

#[gpui::test]
fn expect_rows_load_and_checks_show_in_the_viewer(cx: &mut TestAppContext) {
    let mut h = open(cx);
    h.select("health");
    let path = h.file("health");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        format!("{text}\n[expect]\nstatus = 200\njson = {{ \"$.ok\" = true }}\n\n[capture]\ntoken = \"$.token\"\n"),
    )
    .unwrap();
    h.emit_changed("health");
    let app = h.app.clone();
    wait_until(h.cx, |cx| {
        app.read_with(cx, |app, cx| {
            app.request_editor
                .read(cx)
                .draft(cx)
                .is_some_and(|r| !r.capture.is_empty())
        })
    });
    // The rows read back to exactly what the file says: nothing to save.
    let (label, patch, status) = h.editor(|e, cx| {
        let draft = e.draft(cx).unwrap();
        (
            e.tab_label(crate::request_editor::RequestTab::Expect, cx),
            e.unsaved_patch(cx),
            draft.expect.status.map(|s| s.describe()),
        )
    });
    assert_eq!(label.as_ref(), "Expect (3)");
    assert!(patch.is_none(), "{patch:?}");
    assert_eq!(status.as_deref(), Some("200"));

    let report: dispatcher_core::expect::ExpectReport = serde_json::from_value(json!({
        "passed": 1, "failed": 1, "results": [
            { "check": "status", "expected": "200", "ok": true },
            { "check": "json", "target": "$.ok", "expected": "true", "ok": false, "actual": "missing" },
        ]
    }))
    .unwrap();
    let viewer = h.app.read_with(h.cx, |app, _| app.response_viewer.clone());
    viewer.update(h.cx, |v, cx| v.set_checks(Some(report), cx));
    let failed = viewer.read_with(h.cx, |v, _| v.checks().map(|c| c.failed));
    assert_eq!(failed, Some(1));
}

#[gpui::test]
fn the_environment_select_opens_the_editor_and_follows_new_environments(cx: &mut TestAppContext) {
    let h = open(cx);
    // Picking "Edit environments…" keeps the environment and opens the editor.
    let select = h.app.read_with(h.cx, |app, _| app.env.clone());
    select.update_in(h.cx, |_, _, cx| {
        cx.emit(SelectEvent::Confirm(Some(
            crate::environments::EDIT_ENVIRONMENTS.into(),
        )))
    });
    h.cx.run_until_parked();
    let env = h.app.read_with(h.cx, |app, cx| app.selected_env(cx));
    assert_eq!(env.as_deref(), Some("dev"));
    assert_eq!(h.cx.windows().len(), 2, "the editor window opened");

    // An environment created elsewhere joins the select.
    futures::executor::block_on(h.host.invoke(dispatcher_core::action::Invocation::new(
        "environment.update",
        json!({ "workspace": WORKSPACE_ID, "env": "staging", "create": true }),
        dispatcher_core::action::Caller::Ui {
            client: "other".into(),
        },
    )))
    .unwrap();
    let app = h.app.clone();
    wait_until(h.cx, |cx| {
        app.read_with(cx, |app, cx| {
            app.workspace
                .as_ref()
                .is_some_and(|w| w.environments.iter().any(|e| e.key == "staging"))
                && app.env.read(cx).selected_value().map(|v| v.as_ref()) == Some("dev")
        })
    });
    // It is one of the select's entries now.
    select.update_in(h.cx, |s, window, cx| {
        s.set_selected_value(&"staging".into(), window, cx)
    });
    let env = h.app.read_with(h.cx, |app, cx| app.selected_env(cx));
    assert_eq!(env.as_deref(), Some("staging"));
}
