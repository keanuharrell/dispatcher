//! Editing other programs' config files without disturbing them, for
//! `mcp config --apply` and skill installers: a change is shown as a diff,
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

use crate::{Code, Exit};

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

/// `text` without a leading byte-order mark, and the mark.
fn split_bom(text: &str) -> (&'static str, &str) {
    match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    }
}

/// Edits `text` with `edit` on LF line endings and without a BOM, then puts
/// back the BOM and CRLF endings if `text` had them.
pub fn with_original_endings<E>(
    text: &str,
    edit: impl FnOnce(&str) -> Result<Option<String>, E>,
) -> Result<Option<String>, E> {
    let (bom, body) = split_bom(text);
    let crlf = body.contains("\r\n");
    let lf = if crlf {
        body.replace("\r\n", "\n")
    } else {
        body.to_owned()
    };
    Ok(edit(&lf)?.map(|out| {
        let out = if crlf {
            out.replace("\r\n", "\n").replace('\n', "\r\n")
        } else {
            out
        };
        format!("{bom}{out}")
    }))
}

/// Sets `doc[outer][name] = value` in JSON or JSONC `text`, changing
/// nothing else. An existing object value is merged: keys of `value`
/// replace its keys, keys in `drop` are removed, other keys stay. A BOM and
/// CRLF line endings are kept.
pub fn json_upsert(
    text: &str,
    outer: &str,
    name: &str,
    value: &Value,
    drop: &[&str],
) -> Result<JsonEdit, String> {
    let out = with_original_endings(text, |lf| {
        Ok::<_, String>(match json_upsert_lf(lf, outer, name, value, drop)? {
            JsonEdit::Unchanged => None,
            JsonEdit::Changed(out) => Some(out),
        })
    })?;
    Ok(out.map_or(JsonEdit::Unchanged, JsonEdit::Changed))
}

fn json_upsert_lf(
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
            // The entry may hold comments or trailing commas (JSONC); its
            // keys must survive, so an entry we can't read is an error.
            let current: Value =
                serde_json::from_str(&strip_jsonc(&text[start..end])).map_err(|e| {
                    format!("cannot read the existing `{name}` entry ({e}); fix or remove it")
                })?;
            let current = Some(current);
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
        // Empty but for whitespace: lay it out. With comments inside,
        // insert right after `{` so they stay.
        None if text[open + 1..close].trim().is_empty() => {
            out.replace_range(
                open + 1..close,
                &format!("\n{member_indent}{key}: {rendered}\n{indent}"),
            );
        }
        None => {
            out.insert_str(open + 1, &format!("\n{member_indent}{key}: {rendered}"));
        }
    }
    out
}

/// `text` with JSONC comments and trailing commas removed (strings are
/// kept as they are).
fn strip_jsonc(text: &str) -> String {
    let sc = Scanner { s: text.as_bytes() };
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        match sc.s[i] {
            b'"' => {
                let end = sc.string_end(i).unwrap_or(text.len());
                out.push_str(&text[i..end]);
                i = end;
            }
            b'/' if matches!(sc.s.get(i + 1), Some(b'/' | b'*')) => {
                out.push(' ');
                i = sc.ws(i);
            }
            b',' if matches!(sc.s.get(sc.ws(i + 1)), Some(b'}' | b']')) => i += 1,
            _ => {
                // Copy one UTF-8 character.
                let len = text[i..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&text[i..i + len]);
                i += len;
            }
        }
    }
    out
}

/// `doc[outer][name]`, if the text parses as JSON (a BOM, comments and
/// trailing commas are allowed).
pub fn json_get(text: &str, outer: &str, name: &str) -> Option<Value> {
    let doc: Value = serde_json::from_str(&strip_jsonc(split_bom(text).1)).ok()?;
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
    let out = with_original_endings(text, |lf| {
        toml_upsert_lf(lf, outer, name, entry, drop).map(Some)
    })?;
    Ok(out.unwrap_or_default())
}

fn toml_upsert_lf(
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
        let old = table.get(key).and_then(Item::as_value);
        if old.is_some_and(|old| toml_values_equal(old, value)) {
            continue;
        }
        let mut value = value.clone();
        // Keep the old value's surroundings (a trailing `# comment`).
        if let Some(old) = old {
            *value.decor_mut() = old.decor().clone();
        }
        table.insert(key, Item::Value(value));
    }
    let out = doc.to_string();
    // A no-op keeps the text exactly (toml_edit may normalize whitespace).
    let unchanged = text
        .parse::<DocumentMut>()
        .is_ok_and(|before| before.to_string() == out);
    Ok(if unchanged { text.to_owned() } else { out })
}

/// Whether two TOML values are equal, ignoring formatting and comments.
fn toml_values_equal(a: &toml_edit::Value, b: &toml_edit::Value) -> bool {
    use toml_edit::Value as V;
    match (a, b) {
        (V::String(x), V::String(y)) => x.value() == y.value(),
        (V::Integer(x), V::Integer(y)) => x.value() == y.value(),
        (V::Float(x), V::Float(y)) => x.value() == y.value(),
        (V::Boolean(x), V::Boolean(y)) => x.value() == y.value(),
        (V::Datetime(x), V::Datetime(y)) => x.value() == y.value(),
        (V::Array(x), V::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(a, b)| toml_values_equal(a, b))
        }
        (V::InlineTable(x), V::InlineTable(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| toml_values_equal(v, w)))
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Plans: show, confirm, apply
// ---------------------------------------------------------------------------

/// A file's new content from its current content (`None`: no file). Run
/// once to plan and again just before writing if the file changed since,
/// so a concurrent edit (Claude Code rewrites `~/.claude.json` often) is
/// kept, not reverted.
pub type Transform = Box<dyn Fn(Option<&str>) -> anyhow::Result<String>>;

/// One step of a plan.
pub enum Change {
    /// Write `after` (from `transform(before)`) to `path`.
    Write {
        path: PathBuf,
        before: Option<String>,
        after: String,
        transform: Transform,
        /// A new file gets mode 0600 (it holds a token).
        private: bool,
    },
    /// Delete `path` (and its directory, if that leaves it empty), if it
    /// still holds `before`.
    Delete { path: PathBuf, before: String },
    /// Run a program (`claude mcp add ...`), in `cwd` if given.
    Run {
        program: PathBuf,
        args: Vec<String>,
        cwd: Option<PathBuf>,
        /// Added to the error if the program fails.
        failure_hint: Option<String>,
    },
}

impl std::fmt::Debug for Change {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Write { path, private, .. } => f
                .debug_struct("Write")
                .field("path", path)
                .field("private", private)
                .finish_non_exhaustive(),
            Self::Delete { path, .. } => f.debug_struct("Delete").field("path", path).finish(),
            Self::Run { program, args, .. } => f
                .debug_struct("Run")
                .field("program", program)
                .field("args", args)
                .finish_non_exhaustive(),
        }
    }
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
    /// Adds writing `transform(current content)` to `path`, unless that is
    /// what the file already holds (then `up_to_date` is printed).
    pub fn write(
        &mut self,
        path: PathBuf,
        private: bool,
        up_to_date: impl Into<String>,
        transform: Transform,
    ) -> anyhow::Result<()> {
        let before = read_optional(&path)?;
        let after = transform(before.as_deref())?;
        if before.as_deref() == Some(after.as_str()) {
            self.up_to_date.push(up_to_date.into());
        } else {
            self.changes.push(Change::Write {
                path,
                before,
                after,
                transform,
                private,
            });
        }
        Ok(())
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

fn print_write(path: &Path, before: Option<&str>, after: &str) {
    match before {
        // A long new file (a skill) is named, not dumped.
        None if after.lines().count() > NEW_FILE_LINES => println!(
            "new file {} ({} lines)",
            path.display(),
            after.lines().count()
        ),
        _ => print!("{}", diff(path, before, after)),
    }
}

/// Asks `question [y/N]` on stderr, reading one line (the stdin lock is
/// held only for that line).
fn ask(question: &str) -> anyhow::Result<bool> {
    eprint!("{question} [y/N] ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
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
                ..
            } => print_write(path, before.as_deref(), after),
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
        if !ask("Apply?")? {
            eprintln!("not applied");
            return Ok(Code::OK);
        }
    }
    for change in &plan.changes {
        apply(change, confirm)?;
    }
    for line in &plan.after {
        eprintln!("{line}");
    }
    Ok(Code::OK)
}

fn apply(change: &Change, confirm: Confirm) -> anyhow::Result<()> {
    match change {
        Change::Write {
            path,
            before,
            after,
            transform,
            private,
        } => {
            // Re-read right before writing: the file may have changed while
            // we waited for an answer.
            let fresh = read_optional(path)?;
            let content = if fresh == *before {
                after.clone()
            } else {
                let replanned = transform(fresh.as_deref())?;
                eprintln!("{} changed since it was read", path.display());
                if fresh.as_deref() == Some(replanned.as_str()) {
                    eprintln!("{} is now up to date", path.display());
                    return Ok(());
                }
                if confirm == Confirm::Ask {
                    print_write(path, fresh.as_deref(), &replanned);
                    std::io::stdout().flush()?;
                    if !ask("Apply this instead?")? {
                        eprintln!("not applied: {}", path.display());
                        return Ok(());
                    }
                }
                replanned
            };
            write_file(path, &content, *private)?;
            eprintln!("wrote {}", path.display());
        }
        Change::Delete { path, before } => {
            if read_optional(path)?.as_deref() != Some(before.as_str()) {
                return Err(Exit::new(
                    Code::FAILED,
                    format!(
                        "{} changed since it was read; not removed (re-run to see it)",
                        path.display()
                    ),
                )
                .into());
            }
            std::fs::remove_file(path)
                .with_context(|| format!("cannot remove {}", path.display()))?;
            if let Some(dir) = path.parent() {
                // Only succeeds when empty.
                let _ = std::fs::remove_dir(dir);
            }
            eprintln!("removed {}", path.display());
        }
        Change::Run {
            program,
            args,
            cwd,
            failure_hint,
        } => {
            let mut command = Command::new(program);
            command.args(args);
            if let Some(cwd) = cwd {
                command.current_dir(cwd);
            }
            let status = command
                .status()
                .with_context(|| format!("cannot run {}", program.display()))?;
            if !status.success() {
                let mut message = format!(
                    "`{} {}` failed ({status})",
                    program.display(),
                    args.join(" ")
                );
                if let Some(hint) = failure_hint {
                    message.push_str("\n  ");
                    message.push_str(hint);
                }
                return Err(Exit::new(Code::FAILED, message).into());
            }
        }
    }
    Ok(())
}

/// Writes `content` to `path` without breaking links:
///
/// - a symbolic link (stow, chezmoi, home-manager) is written through: the
///   temp file goes next to the resolved target and is renamed onto it, so
///   the link stays. A target we can't write (a read-only store) is an
///   error, and the link is left as it is;
/// - a file with several hard links is rewritten in place (not atomic, but
///   the links keep sharing it);
/// - otherwise a temp file (created exclusively, mode 0600) in the same
///   directory gets the final mode (the old file's, 0600 for a new `private`
///   file, else 0644), the content and an fsync, then replaces `path`.
pub fn write_file(path: &Path, content: &str, private: bool) -> anyhow::Result<()> {
    let is_link = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    let target = if is_link {
        std::fs::canonicalize(path).with_context(|| {
            format!(
                "{} is a symbolic link to a missing file; not replacing the link",
                path.display()
            )
        })?
    } else {
        path.to_path_buf()
    };
    let link_note = || {
        if is_link {
            format!(
                " (the target of the link {}; the link was left as is)",
                path.display()
            )
        } else {
            String::new()
        }
    };
    let existing = std::fs::metadata(&target).ok();

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if existing.as_ref().is_some_and(|m| m.nlink() > 1) {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&target)
                .with_context(|| format!("cannot write {}{}", target.display(), link_note()))?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
            return Ok(());
        }
    }

    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !is_link {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("cannot write {}{}", target.display(), link_note()))?;
    match &existing {
        Some(meta) => std::fs::set_permissions(tmp.path(), meta.permissions())?,
        None => set_new_file_mode(tmp.path(), private)?,
    }
    tmp.write_all(content.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(&target).map_err(|e| {
        anyhow::anyhow!(
            "cannot write {}{}: {}",
            target.display(),
            link_note(),
            e.error
        )
    })?;
    Ok(())
}

#[cfg(unix)]
fn set_new_file_mode(path: &Path, private: bool) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if private { 0o600 } else { 0o644 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_new_file_mode(_path: &Path, _private: bool) -> std::io::Result<()> {
    Ok(())
}
