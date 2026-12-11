//! Comment-preserving TOML writes.
//!
//! A value is serialized with `toml`, parsed into a [`DocumentMut`], and
//! merged into the existing file's document:
//! - Tables merge key by key: keys missing from the new value are removed,
//!   existing keys are updated in place (keeping their comments) and new keys
//!   are appended.
//! - Scalars that changed are replaced; the old value's decor (whitespace and
//!   trailing comment) is kept. Unchanged scalars keep their exact text.
//! - Arrays and arrays of tables of equal length merge element-wise; arrays of
//!   a different length are replaced.
//!
//! Multi-line strings are written as `'''` literal strings when that's
//! possible, because the content (usually JSON) reads best unescaped.

use serde::Serialize;
use toml_edit::visit_mut::VisitMut;
use toml_edit::{DocumentMut, Formatted, InlineTable, Item, Table, Value};

/// Errors from [`render`].
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    /// The value couldn't be serialized.
    #[error(transparent)]
    Serialize(#[from] toml::ser::Error),
    /// The serializer's output didn't parse (a bug in the serializer).
    #[error("serialized TOML did not parse: {0}")]
    Reparse(#[from] toml_edit::TomlError),
}

/// Renders `value` as TOML. If `existing` holds the current file content and
/// parses, the result is merged into it so comments, key order and formatting
/// survive. Otherwise the pretty serializer's output is returned (with
/// multi-line strings restyled).
pub fn render<T: Serialize + ?Sized>(
    existing: Option<&str>,
    value: &T,
) -> Result<String, RenderError> {
    let serialized = toml::to_string_pretty(value)?;
    let mut new_doc: DocumentMut = serialized.parse()?;
    MultilineLiterals.visit_document_mut(&mut new_doc);

    match existing.and_then(|s| s.parse::<DocumentMut>().ok()) {
        Some(mut old_doc) => {
            merge_document(&mut old_doc, &new_doc);
            Ok(old_doc.to_string())
        }
        None => Ok(new_doc.to_string()),
    }
}

/// Merges `new` into `old` (see the module docs for the rules).
pub fn merge_document(old: &mut DocumentMut, new: &DocumentMut) {
    merge_table(old.as_table_mut(), new.as_table());
}

fn merge_table(old: &mut Table, new: &Table) {
    let stale: Vec<String> = old
        .iter()
        .map(|(k, _)| k.to_owned())
        .filter(|k| !new.contains_key(k))
        .collect();
    for key in stale {
        old.remove(&key);
    }
    for (key, new_item) in new.iter() {
        match old.get_mut(key) {
            Some(old_item) => merge_item(old_item, new_item),
            None => {
                let mut item = new_item.clone();
                set_positions(&mut item, None);
                old.insert(key, item);
            }
        }
    }
}

fn merge_inline(old: &mut InlineTable, new: &InlineTable) {
    let stale: Vec<String> = old
        .iter()
        .map(|(k, _)| k.to_owned())
        .filter(|k| !new.contains_key(k))
        .collect();
    for key in stale {
        old.remove(&key);
    }
    for (key, new_value) in new.iter() {
        match old.get_mut(key) {
            Some(old_value) => merge_value(old_value, new_value),
            None => {
                old.insert(key, new_value.clone());
            }
        }
    }
}

fn merge_item(old: &mut Item, new: &Item) {
    match (&mut *old, new) {
        (Item::Table(o), Item::Table(n)) => merge_table(o, n),
        (Item::ArrayOfTables(o), Item::ArrayOfTables(n)) => {
            if o.len() == n.len() {
                for (ot, nt) in o.iter_mut().zip(n.iter()) {
                    merge_table(ot, nt);
                }
            } else {
                replace_item(old, new);
            }
        }
        (Item::Value(o), Item::Value(n)) => merge_value(o, n),
        // The user wrote `key = { ... }` where the serializer writes `[key]`:
        // keep the inline style.
        (Item::Value(Value::InlineTable(o)), Item::Table(n)) => {
            merge_inline(o, &n.clone().into_inline_table());
        }
        // The user wrote `key = [{ ... }]` where the serializer writes `[[key]]`.
        (Item::Value(o @ Value::Array(_)), Item::ArrayOfTables(n)) => {
            merge_value(o, &Value::Array(n.clone().into_array()));
        }
        (Item::Table(o), Item::Value(Value::InlineTable(n))) => {
            merge_table(o, &n.clone().into_table());
        }
        _ => replace_item(old, new),
    }
}

fn merge_value(old: &mut Value, new: &Value) {
    match (&mut *old, new) {
        (Value::InlineTable(o), Value::InlineTable(n)) => merge_inline(o, n),
        (Value::Array(o), Value::Array(n)) if o.len() == n.len() => {
            for (i, nv) in n.iter().enumerate() {
                if let Some(ov) = o.get_mut(i) {
                    merge_value(ov, nv);
                }
            }
        }
        _ => {
            if !value_eq(old, new) {
                let decor = old.decor().clone();
                *old = new.clone();
                *old.decor_mut() = decor;
            }
        }
    }
}

/// Replaces `old` with `new`, keeping `old`'s place in the document.
/// Comments above the first header of a replaced array of tables are kept.
fn replace_item(old: &mut Item, new: &Item) {
    let position = first_position(old);
    let leading = match &*old {
        Item::ArrayOfTables(a) => a.get(0).map(|t| t.decor().clone()),
        _ => None,
    };
    *old = new.clone();
    set_positions(old, position);
    if let (Some(decor), Item::ArrayOfTables(a)) = (leading, &mut *old)
        && let Some(first) = a.get_mut(0)
    {
        *first.decor_mut() = decor;
    }
}

fn first_position(item: &Item) -> Option<isize> {
    match item {
        Item::Table(t) => t.position(),
        Item::ArrayOfTables(a) => a.iter().find_map(Table::position),
        _ => None,
    }
}

/// Sets the document position of every table in `item`. Tables copied from
/// another document carry that document's positions, which would misorder
/// them; `None` places a table right after the table visited before it.
fn set_positions(item: &mut Item, position: Option<isize>) {
    match item {
        Item::Table(t) => set_table_positions(t, position),
        Item::ArrayOfTables(a) => {
            for t in a.iter_mut() {
                set_table_positions(t, position);
            }
        }
        _ => {}
    }
}

fn set_table_positions(table: &mut Table, position: Option<isize>) {
    table.set_position(position);
    for (_, child) in table.iter_mut() {
        set_positions(child, position);
    }
}

/// Semantic equality, ignoring formatting.
fn value_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(a), Value::String(b)) => a.value() == b.value(),
        (Value::Integer(a), Value::Integer(b)) => a.value() == b.value(),
        (Value::Float(a), Value::Float(b)) => a.value().to_bits() == b.value().to_bits(),
        (Value::Boolean(a), Value::Boolean(b)) => a.value() == b.value(),
        (Value::Datetime(a), Value::Datetime(b)) => a.value() == b.value(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| value_eq(x, y))
        }
        (Value::InlineTable(a), Value::InlineTable(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|w| value_eq(v, w)))
        }
        _ => false,
    }
}

/// Rewrites strings that contain newlines as `'''` multi-line literals.
struct MultilineLiterals;

impl VisitMut for MultilineLiterals {
    fn visit_string_mut(&mut self, node: &mut Formatted<String>) {
        if let Some(mut literal) = multiline_literal(node.value()) {
            *literal.decor_mut() = node.decor().clone();
            *node = literal;
        }
    }
}

/// `s` as a `'''` literal, if it has a newline and a literal can hold it
/// exactly: no `'''`, no trailing `'`, and no control characters other than
/// tab and newline (a carriage return could be normalized by parsers).
fn multiline_literal(s: &str) -> Option<Formatted<String>> {
    let representable = s.contains('\n')
        && !s.contains("'''")
        && !s.ends_with('\'')
        && !s.chars().any(|c| c.is_control() && c != '\n' && c != '\t');
    if !representable {
        return None;
    }
    // The newline after the opening delimiter is trimmed by TOML parsers.
    let raw = format!("'''\n{s}'''");
    match raw.parse::<Value>() {
        Ok(Value::String(f)) if f.value() == s => Some(f),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize)]
    struct Body {
        content: String,
    }

    #[test]
    fn multiline_prefers_literal() {
        let out = render(
            None,
            &Body {
                content: "{\n  \"a\": \"b\\n\"\n}\n".into(),
            },
        )
        .unwrap();
        assert_eq!(out, "content = '''\n{\n  \"a\": \"b\\n\"\n}\n'''\n");
        let back: toml::Table = toml::from_str(&out).unwrap();
        assert_eq!(back["content"].as_str(), Some("{\n  \"a\": \"b\\n\"\n}\n"));
    }

    #[test]
    fn multiline_falls_back_when_literal_impossible() {
        for content in ["a'''b\nc", "x\ny'", "a\r\nb", "a\u{1}\nb"] {
            let out = render(
                None,
                &Body {
                    content: content.into(),
                },
            )
            .unwrap();
            assert!(!out.contains("content = '''"), "{content:?}: {out}");
            let back: toml::Table = toml::from_str(&out).unwrap();
            assert_eq!(back["content"].as_str(), Some(content));
        }
    }

    #[test]
    fn merge_keeps_comments_and_unchanged_text() {
        let old = "# top\nname = 'x' # trailing\n\n[t]\n# above b\nb = 1 # b comment\nc = 2\n";
        let new: DocumentMut = "name = \"x\"\n[t]\nb = 5\nd = 3\n".parse().unwrap();
        let mut doc: DocumentMut = old.parse().unwrap();
        merge_document(&mut doc, &new);
        assert_eq!(
            doc.to_string(),
            "# top\nname = 'x' # trailing\n\n[t]\n# above b\nb = 5 # b comment\nd = 3\n"
        );
    }

    #[test]
    fn inline_table_style_is_kept() {
        let old = "[secrets]\ntoken = { description = \"a\" } # keep\n";
        let new: DocumentMut = "[secrets.token]\ndescription = \"b\"\n".parse().unwrap();
        let mut doc: DocumentMut = old.parse().unwrap();
        merge_document(&mut doc, &new);
        assert_eq!(
            doc.to_string(),
            "[secrets]\ntoken = { description = \"b\" } # keep\n"
        );
    }
}
