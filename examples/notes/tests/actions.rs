//! The actions, called the way every surface calls them: through the
//! registry, as the user and as agents.

#![allow(clippy::unwrap_used)]

mod common;

use common::{App, agent_cli, id, mcp, user};
use serde_json::json;
use windlass_core::action::ErrorCode;

#[tokio::test]
async fn the_user_writes_reads_and_publishes_notes() {
    let app = App::new();
    let note = app
        .call(
            user(),
            "note.create",
            json!({ "title": "To Do", "body": "a\nb", "tags": ["work"] }),
        )
        .await
        .unwrap();
    assert_eq!(note["id"], "to-do");
    assert!(app.ws.root().join("notes/to-do.md").is_file());

    let got = app.call(user(), "note.get", id("to-do")).await.unwrap();
    assert_eq!(got["body"], "a\nb");
    assert_eq!(got["tags"], json!(["work"]));

    let updated = app
        .call(
            user(),
            "note.update",
            json!({ "id": "to-do", "body": "done" }),
        )
        .await
        .unwrap();
    assert_eq!(updated["body"], "done");
    assert_eq!(updated["title"], "To Do", "what isn't given stays");

    let list = app
        .call(user(), "note.list", json!({ "tag": "work" }))
        .await
        .unwrap();
    assert_eq!(list["notes"].as_array().unwrap().len(), 1);

    let found = app
        .call(user(), "note.search", json!({ "query": "EGGS" }))
        .await
        .unwrap();
    let ids: Vec<&str> = found["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["diary", "groceries"], "the user sees private notes");

    let published = app.call(user(), "note.publish", id("to-do")).await.unwrap();
    assert!(
        app.ws.root().join("outbox/to-do.md").is_file(),
        "{published}"
    );

    app.call(user(), "note.delete", id("to-do")).await.unwrap();
    let gone = app.call(user(), "note.get", id("to-do")).await.unwrap_err();
    assert_eq!(gone.code, ErrorCode::NotFound);
    let bad = app
        .call(user(), "note.get", id("../etc"))
        .await
        .unwrap_err();
    assert_eq!(bad.code, ErrorCode::InvalidInput);
}

#[tokio::test]
async fn init_approves_a_workspace_for_agents_only_when_the_user_runs_it() {
    let app = App::new();
    let other = app.dir.path().join("other");
    let path = other.display().to_string();
    // An agent can't create (or approve) a workspace.
    let denied = app
        .call(mcp(), "workspace.init", json!({ "path": path }))
        .await
        .unwrap_err();
    assert_eq!(denied.code, ErrorCode::Denied);
    assert!(!other.exists());

    let out = app
        .call(
            user(),
            "workspace.init",
            json!({ "path": path, "name": "Other" }),
        )
        .await
        .unwrap();
    assert_eq!(out["name"], "Other");
    let ws = json!({ "workspace": out["root"] });
    assert_eq!(app.outcome(mcp(), "note.list", ws).await, "allow");
}

/// A note tagged `private` is never readable by agents: not by id, not in
/// a listing, not through a search, and an agent can't edit, delete or
/// publish it either. The user sees it everywhere.
#[tokio::test]
async fn private_notes_are_invisible_to_agents() {
    let app = App::new();
    for caller in [mcp(), agent_cli()] {
        let list = app
            .call(caller.clone(), "note.list", json!({}))
            .await
            .unwrap();
        assert_eq!(list["notes"].as_array().unwrap().len(), 1, "{list}");
        assert_eq!(list["notes"][0]["id"], "groceries");

        let found = app
            .call(caller.clone(), "note.search", json!({ "query": "eggs" }))
            .await
            .unwrap();
        assert_eq!(found["matches"].as_array().unwrap().len(), 1, "{found}");
        assert_eq!(found["matches"][0]["id"], "groceries");
        // Not even a search for its own words.
        let found = app
            .call(
                caller.clone(),
                "note.search",
                json!({ "query": "thoughts" }),
            )
            .await
            .unwrap();
        assert_eq!(found["matches"], json!([]));

        for action in ["note.get", "note.update", "note.delete", "note.publish"] {
            let err = app
                .call(caller.clone(), action, id("diary"))
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Denied, "{action}");
            assert!(err.message.contains("private"), "{action}: {}", err.message);
        }
        // Creating one would only hand the agent a note it can't see.
        let err = app
            .call(
                caller,
                "note.create",
                json!({ "title": "x", "tags": ["Private"] }),
            )
            .await
            .unwrap_err();
        assert!(err.message.contains("private"), "{}", err.message);
    }
    let list = app.call(user(), "note.list", json!({})).await.unwrap();
    assert_eq!(list["notes"].as_array().unwrap().len(), 2);
    assert!(app.ws.root().join("notes/diary.md").is_file());
}

/// A copy of an approved workspace elsewhere (same id) is refused.
#[tokio::test]
async fn agents_only_use_approved_workspaces() {
    let app = App::new();
    let copy = app.dir.path().join("copy");
    std::fs::create_dir_all(copy.join("notes")).unwrap();
    std::fs::copy(app.ws.root().join("notes.toml"), copy.join("notes.toml")).unwrap();
    let at = json!({ "workspace": copy.canonicalize().unwrap() });
    let err = app.call(mcp(), "note.list", at.clone()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    assert!(err.message.contains("notes init"), "{}", err.message);
    // The user may use it.
    app.call(user(), "note.list", at).await.unwrap();
}
