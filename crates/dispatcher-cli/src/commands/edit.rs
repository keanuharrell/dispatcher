//! Editing other programs' config files without disturbing them, for
//! `mcp config --apply` and `skill install`: the kernel's
//! ([`windlass_cli::edit`]).

pub use windlass_cli::edit::*;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::path::Path;

    use serde_json::{Value, json};

    use super::*;

    fn changed(edit: JsonEdit) -> String {
        match edit {
            JsonEdit::Changed(s) => s,
            JsonEdit::Unchanged => panic!("unchanged"),
        }
    }

    #[test]
    fn json_insert_into_empty_and_missing() {
        let entry = json!({ "command": "/bin/dispatch", "args": ["mcp"] });
        let out = changed(json_upsert("", "mcpServers", "dispatcher", &entry, &[]).unwrap());
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["mcpServers"]["dispatcher"], entry);

        let out = changed(json_upsert("{}", "mcpServers", "dispatcher", &entry, &[]).unwrap());
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["mcpServers"]["dispatcher"], entry);
    }

    #[test]
    fn json_insert_keeps_everything_else() {
        let text = "{\n    \"zeta\": 1,\n    \"alpha\": {\"x\": [1, 2]},\n    \"mcpServers\": {\n        \"other\": {\"command\": \"o\"}\n    }\n}\n";
        let entry = json!({ "command": "d" });
        let out = changed(json_upsert(text, "mcpServers", "dispatcher", &entry, &[]).unwrap());
        assert_eq!(
            out,
            "{\n    \"zeta\": 1,\n    \"alpha\": {\"x\": [1, 2]},\n    \"mcpServers\": {\n        \"other\": {\"command\": \"o\"},\n        \"dispatcher\": {\n            \"command\": \"d\"\n        }\n    }\n}\n"
        );
        // Again: nothing to do.
        assert_eq!(
            json_upsert(&out, "mcpServers", "dispatcher", &entry, &[]).unwrap(),
            JsonEdit::Unchanged
        );
    }

    #[test]
    fn json_adds_the_outer_object_after_the_last_member() {
        let text = "{\n  \"b\": true,\n  \"a\": \"x\"\n}";
        let out = changed(
            json_upsert(
                text,
                "servers",
                "dispatcher",
                &json!({"type": "stdio"}),
                &[],
            )
            .unwrap(),
        );
        assert_eq!(
            out,
            "{\n  \"b\": true,\n  \"a\": \"x\",\n  \"servers\": {\n    \"dispatcher\": {\n      \"type\": \"stdio\"\n    }\n  }\n}"
        );
    }

    #[test]
    fn json_replaces_and_merges_an_existing_entry() {
        let text = r#"{"mcpServers": {"dispatcher": {"command": "/old", "args": ["mcp"], "env": {"A": "1"}, "url": "u"}}, "z": 0}"#;
        let entry = json!({ "command": "/new", "args": ["mcp"] });
        let out = changed(json_upsert(text, "mcpServers", "dispatcher", &entry, &["url"]).unwrap());
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["mcpServers"]["dispatcher"],
            json!({ "command": "/new", "args": ["mcp"], "env": {"A": "1"} })
        );
        assert!(out.ends_with(r#", "z": 0}"#), "{out}");
    }

    #[test]
    fn jsonc_comments_and_trailing_commas_survive() {
        let text = "{\n  // my servers\n  \"servers\": {\n    /* keep */ \"x\": {\"url\": \"http://a/b\"},\n  },\n}\n";
        let out = changed(
            json_upsert(
                text,
                "servers",
                "dispatcher",
                &json!({"type": "stdio"}),
                &[],
            )
            .unwrap(),
        );
        assert!(out.contains("// my servers"), "{out}");
        assert!(out.contains("/* keep */"), "{out}");
        assert!(
            out.contains("\"x\": {\"url\": \"http://a/b\"},\n    \"dispatcher\""),
            "{out}"
        );
    }

    #[test]
    fn json_errors_are_reported() {
        assert!(json_upsert("[]", "a", "b", &json!(1), &[]).is_err());
        assert!(json_upsert("{\"a\": 3}", "a", "b", &json!(1), &[]).is_err());
        assert!(json_upsert("{\"a\": {", "a", "b", &json!(1), &[]).is_err());
    }

    #[test]
    fn toml_upsert_keeps_comments_and_other_keys() {
        let text = "# my config\nmodel = \"o3\"\n\n[mcp_servers.other]\ncommand = \"o\"\n\n[mcp_servers.dispatcher]\ncommand = \"/old\"\ntool_timeout_sec = 120 # mine\nurl = \"x\"\n";
        let entry = [
            ("command", toml_edit::Value::from("/new")),
            (
                "args",
                toml_edit::Value::Array(["mcp"].into_iter().collect()),
            ),
        ];
        let out = toml_upsert(text, "mcp_servers", "dispatcher", &entry, &["url"]).unwrap();
        assert!(
            out.starts_with(
                "# my config\nmodel = \"o3\"\n\n[mcp_servers.other]\ncommand = \"o\"\n"
            ),
            "{out}"
        );
        assert!(out.contains("command = \"/new\""), "{out}");
        assert!(out.contains("args = [\"mcp\"]"), "{out}");
        assert!(out.contains("tool_timeout_sec = 120 # mine"), "{out}");
        assert!(!out.contains("url"), "{out}");
        // Idempotent.
        assert_eq!(
            toml_upsert(&out, "mcp_servers", "dispatcher", &entry, &["url"]).unwrap(),
            out
        );
    }

    #[test]
    fn toml_upsert_into_an_empty_file() {
        let entry = [("command", toml_edit::Value::from("/d"))];
        let out = toml_upsert("", "mcp_servers", "dispatcher", &entry, &[]).unwrap();
        assert_eq!(out.trim(), "[mcp_servers.dispatcher]\ncommand = \"/d\"");
    }

    #[test]
    fn diffs_name_the_file() {
        let d = diff(Path::new("/x/a.json"), Some("a\n"), "b\n");
        assert!(
            d.contains("--- /x/a.json") && d.contains("+++ /x/a.json"),
            "{d}"
        );
        assert!(d.contains("-a\n+b\n"), "{d}");
        let d = diff(Path::new("/x/new"), None, "b\n");
        assert!(d.contains("--- /dev/null"), "{d}");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_writes_keep_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep/conf.json");
        write_file(&path, "1", false).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_file(&path, "2", false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "2");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn json_only_the_top_level_servers_change() {
        // Claude Code keeps per-project servers under projects.<path>.
        let text = r#"{
  "projects": {
    "/Users/me/app": {
      "mcpServers": {
        "dispatcher": { "command": "/project/one", "args": ["mcp"] }
      }
    }
  },
  "mcpServers": {}
}
"#;
        let entry = json!({ "command": "/new", "args": ["mcp"] });
        let out = changed(json_upsert(text, "mcpServers", "dispatcher", &entry, &[]).unwrap());
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["mcpServers"]["dispatcher"], entry);
        assert_eq!(
            v["projects"]["/Users/me/app"]["mcpServers"]["dispatcher"]["command"],
            "/project/one"
        );
        assert!(out.starts_with(&text[..text.find("\n  \"mcpServers\": {}").unwrap()]));
    }

    #[test]
    fn json_strings_with_brackets_quotes_and_slashes() {
        let text = r#"{"a": "{ } [ ] \" // /* not a comment */", "mcpServers": {"x": {"url": "http://h/p?q={x}"}}, "z": "\\"}"#;
        let entry = json!({ "command": "d" });
        let out = changed(json_upsert(text, "mcpServers", "dispatcher", &entry, &[]).unwrap());
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["a"], "{ } [ ] \" // /* not a comment */");
        assert_eq!(v["z"], "\\");
        assert_eq!(v["mcpServers"]["x"]["url"], "http://h/p?q={x}");
        assert_eq!(v["mcpServers"]["dispatcher"], entry);
    }

    #[test]
    fn json_keeps_a_bom_and_crlf() {
        let text = "\u{feff}{\r\n  \"a\": 1\r\n}\r\n";
        let out = changed(
            json_upsert(
                text,
                "mcpServers",
                "dispatcher",
                &json!({"command": "d"}),
                &[],
            )
            .unwrap(),
        );
        assert!(
            out.starts_with("\u{feff}{\r\n  \"a\": 1,\r\n  \"mcpServers\": {\r\n"),
            "{out:?}"
        );
        assert!(!out.replace("\r\n", "").contains('\n'), "{out:?}");
        assert_eq!(
            json_get(&out, "mcpServers", "dispatcher"),
            Some(json!({"command": "d"}))
        );
        assert_eq!(
            json_upsert(
                &out,
                "mcpServers",
                "dispatcher",
                &json!({"command": "d"}),
                &[]
            )
            .unwrap(),
            JsonEdit::Unchanged
        );
    }

    #[test]
    fn json_empty_object_with_a_comment_keeps_it() {
        let text = "{\n  \"servers\": { // add servers here\n  }\n}\n";
        let out = changed(
            json_upsert(
                text,
                "servers",
                "dispatcher",
                &json!({"type": "stdio"}),
                &[],
            )
            .unwrap(),
        );
        assert!(out.contains("// add servers here"), "{out}");
        assert!(out.contains("\"dispatcher\""), "{out}");
        assert_eq!(
            json_get(&out, "servers", "dispatcher"),
            Some(json!({"type": "stdio"}))
        );
    }

    #[test]
    fn jsonc_entries_keep_their_keys() {
        let text = "{\n  \"servers\": {\n    \"dispatcher\": {\n      // my key\n      \"env\": { \"API_KEY\": \"k\", },\n      \"command\": \"/old\",\n    }\n  }\n}\n";
        let out = changed(
            json_upsert(
                text,
                "servers",
                "dispatcher",
                &json!({"command": "/new"}),
                &[],
            )
            .unwrap(),
        );
        assert_eq!(
            json_get(&out, "servers", "dispatcher"),
            Some(json!({"command": "/new", "env": {"API_KEY": "k"}}))
        );
        // An entry we can't read is refused, not replaced.
        let broken = "{\"servers\": {\"dispatcher\": {\"command\": nope}}}";
        let err = json_upsert(
            broken,
            "servers",
            "dispatcher",
            &json!({"command": "/new"}),
            &[],
        )
        .unwrap_err();
        assert!(err.contains("existing `dispatcher` entry"), "{err}");
    }

    #[test]
    fn toml_keeps_trailing_comments_and_crlf() {
        let text = "[mcp_servers.dispatcher]\r\ncommand = \"/old\" # pinned\r\nargs = [ \"mcp\" ] # spaced\r\n";
        let entry = [
            ("command", toml_edit::Value::from("/new")),
            (
                "args",
                toml_edit::Value::Array(["mcp"].into_iter().collect()),
            ),
        ];
        let out = toml_upsert(text, "mcp_servers", "dispatcher", &entry, &[]).unwrap();
        assert!(out.contains("command = \"/new\" # pinned\r\n"), "{out:?}");
        // Same value, other spacing: untouched.
        assert!(out.contains("args = [ \"mcp\" ] # spaced\r\n"), "{out:?}");
        assert!(!out.replace("\r\n", "").contains('\n'), "{out:?}");
    }

    fn json_plan(path: &Path) -> Plan {
        let mut plan = Plan::default();
        plan.write(
            path.to_path_buf(),
            false,
            "up to date",
            Box::new(|before: Option<&str>| {
                let text = before.unwrap_or("");
                Ok(
                    match json_upsert(
                        text,
                        "mcpServers",
                        "dispatcher",
                        &json!({"command": "d"}),
                        &[],
                    )
                    .map_err(|e| anyhow::anyhow!(e))?
                    {
                        JsonEdit::Unchanged => text.to_owned(),
                        JsonEdit::Changed(out) => out,
                    },
                )
            }),
        )
        .unwrap();
        plan
    }

    #[test]
    fn a_file_changed_after_planning_is_replanned_not_reverted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude.json");
        std::fs::write(&path, "{\n  \"numStartups\": 1\n}\n").unwrap();
        let plan = json_plan(&path);
        // Claude Code writes the file while we wait for an answer.
        std::fs::write(&path, "{\n  \"numStartups\": 2,\n  \"tips\": true\n}\n").unwrap();
        execute(&plan, Confirm::Yes).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["numStartups"], 2);
        assert_eq!(v["tips"], true);
        assert_eq!(v["mcpServers"]["dispatcher"]["command"], "d");
    }

    #[test]
    fn a_deleted_file_that_changed_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SKILL.md");
        std::fs::write(&path, "ours").unwrap();
        let plan = Plan {
            changes: vec![Change::Delete {
                path: path.clone(),
                before: "ours".into(),
            }],
            ..Plan::default()
        };
        std::fs::write(&path, "edited").unwrap();
        assert!(execute(&plan, Confirm::Yes).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "edited");
    }

    #[cfg(unix)]
    #[test]
    fn writes_go_through_symlinks_and_keep_hard_links() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let dotfiles = dir.path().join("dotfiles");
        std::fs::create_dir_all(&dotfiles).unwrap();
        let real = dotfiles.join("mcp.json");
        std::fs::write(&real, "{}").unwrap();
        let link = dir.path().join("mcp.json");
        symlink(&real, &link).unwrap();
        write_file(&link, "{\"a\": 1}", false).unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "{\"a\": 1}");
        // No temp files left next to either.
        assert_eq!(std::fs::read_dir(&dotfiles).unwrap().count(), 1);

        // A target we can't write: an error, and the link stays.
        std::fs::set_permissions(&dotfiles, std::fs::Permissions::from_mode(0o555)).unwrap();
        let err = write_file(&link, "x", false).unwrap_err();
        std::fs::set_permissions(&dotfiles, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            format!("{err:#}").contains("the link was left as is"),
            "{err:#}"
        );
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // A dangling link is not replaced.
        let dangling = dir.path().join("dangling.json");
        symlink(dir.path().join("nowhere.json"), &dangling).unwrap();
        assert!(write_file(&dangling, "x", false).is_err());
        assert!(
            std::fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // Hard links keep sharing the file.
        let a = dir.path().join("a.toml");
        let b = dir.path().join("b.toml");
        std::fs::write(&a, "1").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        write_file(&a, "2", false).unwrap();
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "2");
    }

    #[cfg(unix)]
    #[test]
    fn new_private_files_are_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        write_file(&path, "{}", true).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
