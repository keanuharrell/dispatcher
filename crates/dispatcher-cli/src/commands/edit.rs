//! Editing other programs' config files without disturbing them, for
//! `mcp config --apply` and `skill install`: a change is shown as a diff,
//! confirmed (or `--yes`), then written atomically.
//!
//! - JSON (and JSONC: comments, trailing commas) is edited as text: only the
//!   one member we own is replaced or inserted, so key order, formatting and
//!   comments elsewhere stay byte-for-byte. (Re-serializing through
//!   `serde_json::Value` would sort every key of, say, `~/.claude.json`.)
//! - TOML goes through `toml_edit`, which keeps comments and order.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context;
use serde_json::Value;

use crate::exit::{Code, Exit};

// ---------------------------------------------------------------------------
// JSON(C) splicing
// ---------------------------------------------------------------------------

/// A member of a JSON object: the key and the byte span of its value.
#[derive(Debug)]
struct Member {
    key: String,
    key_start: usize,
    value: (usize, usize),
}

struct Scanner<'a> {
    s: &'a [u8],
}

type ScanResult<T> = Result<T, String>;

impl Scanner<'_> {
    /// Skips whitespace and `//` / `/* */` comments.
    fn ws(&self, mut i: usize) -> usize {
        loop {
            while i < self.s.len() && self.s[i].is_ascii_whitespace() {
                i += 1;
            }
            if self.s[i..].starts_with(b"//") {
                while i < self.s.len() && self.s[i] != b'\n' {
                    i += 1;
                }
            } else if self.s[i..].starts_with(b"/*") {
                i += 2;
                while i < self.s.len() && !self.s[i..].starts_with(b"*/") {
                    i += 1;
                }
                i = (i + 2).min(self.s.len());
            } else {
                return i;
            }
        }
    }

    /// The end of the string starting at `i` (a `"`).
    fn string_end(&self, mut i: usize) -> ScanResult<usize> {
        i += 1;
        while i < self.s.len() {
            match self.s[i] {
                b'\\' => i += 2,
                b'"' => return Ok(i + 1),
                _ => i += 1,
            }
        }
        Err("unterminated string".into())
    }

    /// The end of the value starting at `i`.
    fn value_end(&self, i: usize) -> ScanResult<usize> {
        match self.s.get(i) {
            Some(b'"') => self.string_end(i),
            Some(b'{' | b'[') => {
                let mut depth = 0usize;
                let mut j = i;
                while j < self.s.len() {
                    match self.s[j] {
                        b'"' => {
                            j = self.string_end(j)?;
                            continue;
                        }
                        b'/' if matches!(self.s.get(j + 1), Some(b'/' | b'*')) => {
                            j = self.ws(j);
                            continue;
                        }
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                return Ok(j + 1);
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }
                Err("unbalanced brackets".into())
            }
            Some(_) => {
                let mut j = i;
                while j < self.s.len() && !b",}]\r\n\t /".contains(&self.s[j]) {
                    j += 1;
                }
                if j == i {
                    Err(format!("unexpected character at byte {i}"))
                } else {
                    Ok(j)
                }
            }
            None => Err("unexpected end of input".into()),
        }
    }

    /// The members of the object whose `{` is at `open`, and its `}`.
    fn members(&self, open: usize) -> ScanResult<(Vec<Member>, usize)> {
        let mut members = Vec::new();
        let mut i = self.ws(open + 1);
        loop {
            match self.s.get(i) {
                Some(b'}') => return Ok((members, i)),
                Some(b'"') => {
                    let key_end = self.string_end(i)?;
                    let key: String = serde_json::from_slice(&self.s[i..key_end])
                        .map_err(|e| format!("bad key: {e}"))?;
                    let colon = self.ws(key_end);
                    if self.s.get(colon) != Some(&b':') {
                        return Err(format!("expected `:` at byte {colon}"));
                    }
                    let start = self.ws(colon + 1);
                    let end = self.value_end(start)?;
                    members.push(Member {
                        key,
                        key_start: i,
                        value: (start, end),
                    });
                    i = self.ws(end);
                    if self.s.get(i) == Some(&b',') {
                        i = self.ws(i + 1);
                    }
                }
                _ => return Err(format!("expected a key or `}}` at byte {i}")),
            }
        }
    }

    /// The whitespace before byte `i` on its line, if only whitespace is.
    fn line_indent(&self, i: usize) -> Option<&str> {
        let start = self.s[..i]
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |p| p + 1);
        let indent = &self.s[start..i];
        indent
            .iter()
            .all(|b| *b == b' ' || *b == b'\t')
            .then(|| std::str::from_utf8(indent).unwrap_or(""))
    }
}

/// Pretty JSON with `unit` indentation, every line after the first prefixed
/// with `base`.
fn render(value: &Value, unit: &str, base: &str) -> String {
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(unit.as_bytes());
    let mut ser = serde_json::Serializer::with_formatter(&mut out, formatter);
    // Serializing a `Value` into a Vec can't fail.
    let _ = serde::Serialize::serialize(value, &mut ser);
    let text = String::from_utf8(out).unwrap_or_default();
    text.replace('\n', &format!("\n{base}"))
}

/// What [`json_upsert`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum JsonEdit {
    /// The member already has this value.
    Unchanged,
    /// The new text.
    Changed(String),
}

/// Sets `doc[outer][name] = value` in JSON or JSONC `text`, changing
/// nothing else. An existing object value is merged: keys of `value`
/// replace its keys, keys in `drop` are removed, other keys stay.
pub fn json_upsert(
    text: &str,
    outer: &str,
    name: &str,
    value: &Value,
    drop: &[&str],
) -> Result<JsonEdit, String> {
    if text.trim().is_empty() {
        let doc = serde_json::json!({ outer: { name: value } });
        return Ok(JsonEdit::Changed(render(&doc, "  ", "") + "\n"));
    }
    let sc = Scanner { s: text.as_bytes() };
    let top = sc.ws(0);
    if sc.s.get(top) != Some(&b'{') {
        return Err("the file is not a JSON object".into());
    }
    let (members, top_close) = sc.members(top)?;
    let unit = members
        .first()
        .and_then(|m| sc.line_indent(m.key_start))
        .filter(|s| !s.is_empty())
        .unwrap_or("  ")
        .to_owned();

    let Some(outer_member) = members.iter().rev().find(|m| m.key == outer) else {
        let entry = serde_json::json!({ name: value });
        return Ok(JsonEdit::Changed(insert_member(
            text, &sc, &members, top, top_close, outer, &entry, &unit, "",
        )));
    };
    let (open, _) = outer_member.value;
    if sc.s.get(open) != Some(&b'{') {
        return Err(format!("`{outer}` is not an object"));
    }
    let (inner, inner_close) = sc.members(open)?;
    let outer_indent = sc
        .line_indent(outer_member.key_start)
        .unwrap_or("")
        .to_owned();
    match inner.iter().rev().find(|m| m.key == name) {
        Some(existing) => {
            let (start, end) = existing.value;
            let current: Option<Value> = serde_json::from_str(&text[start..end]).ok();
            let merged = match (&current, value) {
                (Some(Value::Object(old)), Value::Object(new)) => {
                    let mut merged = old.clone();
                    for key in drop {
                        merged.remove(*key);
                    }
                    for (k, v) in new {
                        merged.insert(k.clone(), v.clone());
                    }
                    Value::Object(merged)
                }
                _ => value.clone(),
            };
            if current.as_ref() == Some(&merged) {
                return Ok(JsonEdit::Unchanged);
            }
            let base = sc
                .line_indent(existing.key_start)
                .map_or_else(|| format!("{outer_indent}{unit}"), str::to_owned);
            let mut out = text.to_owned();
            out.replace_range(start..end, &render(&merged, &unit, &base));
            Ok(JsonEdit::Changed(out))
        }
        None => Ok(JsonEdit::Changed(insert_member(
            text,
            &sc,
            &inner,
            open,
            inner_close,
            name,
            value,
            &unit,
            &outer_indent,
        ))),
    }
}

/// Inserts `"key": value` as the last member of the object at
/// `open..=close`, whose own line is indented by `indent`.
#[allow(clippy::too_many_arguments)]
fn insert_member(
    text: &str,
    sc: &Scanner<'_>,
    members: &[Member],
    open: usize,
    close: usize,
    key: &str,
    value: &Value,
    unit: &str,
    indent: &str,
) -> String {
    let member_indent = members
        .first()
        .and_then(|m| sc.line_indent(m.key_start))
        .map_or_else(|| format!("{indent}{unit}"), str::to_owned);
    let key = serde_json::to_string(key).unwrap_or_default();
    let rendered = render(value, unit, &member_indent);
    let mut out = text.to_owned();
    match members.last() {
        Some(last) => {
            let at = last.value.1;
            out.insert_str(at, &format!(",\n{member_indent}{key}: {rendered}"));
        }
        None => {
            out.replace_range(
                open + 1..close,
                &format!("\n{member_indent}{key}: {rendered}\n{indent}"),
            );
        }
    }
    out
}

/// `doc[outer][name]`, if the text parses as plain JSON.
pub fn json_get(text: &str, outer: &str, name: &str) -> Option<Value> {
    let doc: Value = serde_json::from_str(text).ok()?;
    doc.get(outer)?.get(name).cloned()
}

// ---------------------------------------------------------------------------
// TOML
// ---------------------------------------------------------------------------

/// Sets the keys of `entry` in `[<outer>.<name>]` of TOML `text`, removing
/// the keys in `drop`; other keys of that table and the rest of the file
/// stay as they are. Returns the new text (equal to `text` if nothing
/// changed).
pub fn toml_upsert(
    text: &str,
    outer: &str,
    name: &str,
    entry: &[(&str, toml_edit::Value)],
    drop: &[&str],
) -> anyhow::Result<String> {
    use toml_edit::{DocumentMut, Item, Table};
    let mut doc: DocumentMut = text.parse().context("the file is not valid TOML")?;
    let servers = doc.entry(outer).or_insert_with(|| {
        let mut t = Table::new();
        t.set_implicit(true);
        Item::Table(t)
    });
    let servers = servers
        .as_table_like_mut()
        .ok_or_else(|| anyhow::anyhow!("`{outer}` is not a table"))?;
    if servers.get(name).is_none() {
        servers.insert(name, Item::Table(Table::new()));
    }
    let table = servers
        .get_mut(name)
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| anyhow::anyhow!("`{outer}.{name}` is not a table"))?;
    for key in drop {
        table.remove(key);
    }
    for (key, value) in entry {
        let same = table
            .get(key)
            .and_then(Item::as_value)
            .is_some_and(|old| old.to_string().trim() == value.to_string().trim());
        if !same {
            table.insert(key, Item::Value(value.clone()));
        }
    }
    let out = doc.to_string();
    // A no-op keeps the text exactly (toml_edit may normalize whitespace).
    let unchanged = text
        .parse::<DocumentMut>()
        .is_ok_and(|before| before.to_string() == out);
    Ok(if unchanged { text.to_owned() } else { out })
}

// ---------------------------------------------------------------------------
// Plans: show, confirm, apply
// ---------------------------------------------------------------------------

/// One step of a plan.
#[derive(Debug)]
pub enum Change {
    /// Write `after` to `path` (`before`: its current content, if any).
    Write {
        path: PathBuf,
        before: Option<String>,
        after: String,
    },
    /// Delete `path` (and its directory, if that leaves it empty).
    Delete { path: PathBuf, before: String },
    /// Run a program (`claude mcp add ...`), in `cwd` if given.
    Run {
        program: PathBuf,
        args: Vec<String>,
        cwd: Option<PathBuf>,
    },
}

/// What a command would do. Empty `changes` means up to date.
#[derive(Debug, Default)]
pub struct Plan {
    pub changes: Vec<Change>,
    /// Shown on stderr before the changes.
    pub notes: Vec<String>,
    /// Printed when there is nothing to do.
    pub up_to_date: Vec<String>,
    /// Shown on stderr after the changes are applied.
    pub after: Vec<String>,
}

impl Plan {
    /// Adds writing `after` to `path`, unless the file already holds it.
    pub fn write(&mut self, path: PathBuf, before: Option<String>, after: String) {
        if before.as_deref() == Some(after.as_str()) {
            self.up_to_date
                .push(format!("{} is up to date", path.display()));
        } else {
            self.changes.push(Change::Write {
                path,
                before,
                after,
            });
        }
    }
}

/// The file's content, or `None` if it doesn't exist.
pub fn read_optional(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// A unified diff of `before` (absent: a new file) to `after`.
pub fn diff(path: &Path, before: Option<&str>, after: &str) -> String {
    let name = path.display().to_string();
    let old_header = if before.is_some() {
        name.clone()
    } else {
        "/dev/null".to_owned()
    };
    similar::TextDiff::from_lines(before.unwrap_or(""), after)
        .unified_diff()
        .context_radius(3)
        .header(&old_header, &name)
        .to_string()
}

/// A unified diff of deleting `path`.
fn diff_delete(path: &Path, before: &str) -> String {
    let name = path.display().to_string();
    similar::TextDiff::from_lines(before, "")
        .unified_diff()
        .context_radius(3)
        .header(&name, "/dev/null")
        .to_string()
}

/// Shell-quotes `s` for display when it needs it.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+:=@,".contains(&b))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// New files up to this many lines are shown whole.
const NEW_FILE_LINES: usize = 20;

/// How [`execute`] confirms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    /// `--yes`: apply without asking.
    Yes,
    /// Ask on a terminal; without one, only print.
    Ask,
}

/// Prints the plan (diffs and commands on stdout, notes on stderr), asks
/// unless `--yes`, and applies it. Without `--yes` and without a terminal
/// it prints only and says how to apply (exit 0).
pub fn execute(plan: &Plan, confirm: Confirm) -> anyhow::Result<Code> {
    for note in &plan.notes {
        eprintln!("{note}");
    }
    if plan.changes.is_empty() {
        for line in &plan.up_to_date {
            println!("{line}");
        }
        if plan.up_to_date.is_empty() {
            println!("nothing to change");
        }
        return Ok(Code::OK);
    }
    for change in &plan.changes {
        match change {
            Change::Write {
                path,
                before,
                after,
            } => match before {
                // A long new file (a skill) is named, not dumped.
                None if after.lines().count() > NEW_FILE_LINES => println!(
                    "new file {} ({} lines)",
                    path.display(),
                    after.lines().count()
                ),
                _ => print!("{}", diff(path, before.as_deref(), after)),
            },
            Change::Delete { path, before } => print!("{}", diff_delete(path, before)),
            Change::Run { program, args, .. } => {
                let line: Vec<String> = std::iter::once(program.display().to_string())
                    .chain(args.iter().cloned())
                    .map(|a| shell_quote(&a))
                    .collect();
                println!("$ {}", line.join(" "));
            }
        }
    }
    std::io::stdout().flush()?;
    if confirm == Confirm::Ask {
        let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        if !interactive {
            eprintln!("not applied (no terminal to confirm): re-run with --yes to apply");
            return Ok(Code::OK);
        }
        eprint!("Apply? [y/N] ");
        std::io::stderr().flush()?;
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            eprintln!("not applied");
            return Ok(Code::OK);
        }
    }
    for change in &plan.changes {
        apply(change)?;
    }
    for line in &plan.after {
        eprintln!("{line}");
    }
    Ok(Code::OK)
}

fn apply(change: &Change) -> anyhow::Result<()> {
    match change {
        Change::Write { path, after, .. } => {
            write_atomic(path, after)?;
            eprintln!("wrote {}", path.display());
        }
        Change::Delete { path, .. } => {
            std::fs::remove_file(path)
                .with_context(|| format!("cannot remove {}", path.display()))?;
            if let Some(dir) = path.parent() {
                // Only succeeds when empty.
                let _ = std::fs::remove_dir(dir);
            }
            eprintln!("removed {}", path.display());
        }
        Change::Run { program, args, cwd } => {
            let mut command = Command::new(program);
            command.args(args);
            if let Some(cwd) = cwd {
                command.current_dir(cwd);
            }
            let status = command
                .status()
                .with_context(|| format!("cannot run {}", program.display()))?;
            if !status.success() {
                return Err(Exit::new(
                    Code::FAILED,
                    format!(
                        "`{} {}` failed ({status})",
                        program.display(),
                        args.join(" ")
                    ),
                )
                .into());
            }
        }
    }
    Ok(())
}

/// Writes through a temp file in the same directory and renames it over
/// `path`, keeping an existing file's permissions.
pub fn write_atomic(path: &Path, content: &str) -> anyhow::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{file_name}.dispatch-{}", std::process::id()));
    std::fs::write(&tmp, content).with_context(|| format!("cannot write {}", tmp.display()))?;
    if let Ok(meta) = std::fs::metadata(path) {
        let _ = std::fs::set_permissions(&tmp, meta.permissions());
    }
    std::fs::rename(&tmp, path).with_context(|| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot write {}", path.display())
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use serde_json::json;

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
        write_atomic(&path, "1").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_atomic(&path, "2").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "2");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
