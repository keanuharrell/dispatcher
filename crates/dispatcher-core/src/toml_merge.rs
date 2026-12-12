//! Comment-preserving TOML writes.
//!
//! A value is serialized with `toml`, parsed into a [`DocumentMut`], and
//! merged into the existing file's document:
//! - Tables merge key by key: keys the type knows (see [`KnownKeys`]) that
//!   are missing from the new value are removed, existing keys are updated in
//!   place (keeping their comments) and new keys are appended.
//! - Keys the type doesn't know are kept untouched. They may come from a hand
//!   edit or from a newer version of Dispatcher, and dropping them on save
//!   would silently destroy data.
//! - Scalars that changed are replaced; the old value's decor (whitespace and
//!   trailing comment) is kept. Unchanged scalars keep their exact text.
//! - Arrays and arrays of tables of equal length merge element-wise; arrays of
//!   a different length are replaced (unknown keys inside their elements are
//!   lost then, because elements can't be matched up reliably).
//!
//! Multi-line strings are written as `'''` literal strings when that's
//! possible, because the content (usually JSON) reads best unescaped.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value as Json;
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
/// parses, the result is merged into it so comments, key order, formatting
/// and keys unknown to `T` survive. Otherwise the pretty serializer's output
/// is returned (with multi-line strings restyled).
pub fn render<T: Serialize + JsonSchema + ?Sized>(
    existing: Option<&str>,
    value: &T,
) -> Result<String, RenderError> {
    render_with(existing, value, &KnownKeys::of::<T>())
}

/// [`render`] with an explicit set of known keys.
pub fn render_with<T: Serialize + ?Sized>(
    existing: Option<&str>,
    value: &T,
    known: &KnownKeys,
) -> Result<String, RenderError> {
    render_styled(existing, value, known, &[])
}

/// A table whose entries are written inline, in a given order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineEntries<'a> {
    /// Dotted path of the table, such as `expect.json`.
    pub path: &'a str,
    /// Its keys in the order to write them (the serializer puts plain
    /// values before tables); keys not listed keep their place at the end.
    pub order: Vec<&'a str>,
}

/// [`render_with`], writing the entries of each table in `inline` as inline
/// tables (`"$.id" = { exists = true }` under `[expect.json]` rather than a
/// `[expect.json."$.id"]` header), in the given order. Only new entries are
/// affected: the merge keeps whatever style and order the file already has.
pub fn render_styled<T: Serialize + ?Sized>(
    existing: Option<&str>,
    value: &T,
    known: &KnownKeys,
    inline: &[InlineEntries<'_>],
) -> Result<String, RenderError> {
    let serialized = toml::to_string_pretty(value)?;
    let mut new_doc: DocumentMut = serialized.parse()?;
    for table in inline {
        inline_children(&mut new_doc, table);
    }
    MultilineLiterals.visit_document_mut(&mut new_doc);

    match existing.and_then(|s| s.parse::<DocumentMut>().ok()) {
        Some(mut old_doc) => {
            merge_document(&mut old_doc, &new_doc, known);
            Ok(old_doc.to_string())
        }
        None => Ok(new_doc.to_string()),
    }
}

/// Turns the child tables of the table at `inline.path` into inline tables
/// and orders its entries.
fn inline_children(doc: &mut DocumentMut, inline: &InlineEntries<'_>) {
    // `Table::get_mut`, not `Item::get_mut`: the latter inserts missing keys.
    let mut table = doc.as_table_mut();
    for segment in inline.path.split('.') {
        match table.get_mut(segment).and_then(Item::as_table_mut) {
            Some(child) => table = child,
            None => return,
        }
    }
    let keys: Vec<String> = table
        .iter()
        .filter(|(_, child)| child.is_table())
        .map(|(key, _)| key.to_owned())
        .collect();
    let rank = |key: &str| {
        inline
            .order
            .iter()
            .position(|k| *k == key)
            .unwrap_or(usize::MAX)
    };
    table.set_implicit(false);
    for key in keys {
        if let Some(slot) = table.get_mut(&key)
            && let Item::Table(child) = std::mem::take(slot)
        {
            let mut inline = child.into_inline_table();
            inline.fmt();
            *slot = Item::Value(Value::InlineTable(inline));
            if let Some(mut k) = table.key_mut(&key) {
                k.fmt();
            }
        }
    }
    table.sort_values_by(|a, _, b, _| rank(a.get()).cmp(&rank(b.get())));
}

/// Merges `new` into `old` (see the module docs for the rules). Keys of `old`
/// that `known` doesn't know are kept.
pub fn merge_document(old: &mut DocumentMut, new: &DocumentMut, known: &KnownKeys) {
    merge_table(old.as_table_mut(), new.as_table(), known);
}

/// Which keys a serialized type knows, per table. Derived from the type's
/// JSON schema by [`KnownKeys::of`].
///
/// A merge only removes keys the type knows; anything else in the file is
/// left alone. Arrays are transparent: the keys of `[[headers]]` entries are
/// the keys of the array's item type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KnownKeys {
    /// Every key is known, at every depth. Used when the schema says nothing
    /// (the type serializes the value wholesale).
    Any,
    /// A table.
    Table {
        /// Named keys, and what is known below each.
        fields: BTreeMap<String, KnownKeys>,
        /// For maps (such as `[vars]`): every other key is known too, with
        /// this shape. `None` means other keys are unknown.
        other: Option<Box<KnownKeys>>,
    },
}

static ANY: KnownKeys = KnownKeys::Any;

/// Guards against recursive schemas.
const MAX_SCHEMA_DEPTH: usize = 32;

impl KnownKeys {
    /// The known keys of `T`, from its JSON schema.
    pub fn of<T: JsonSchema + ?Sized>() -> Self {
        let schema = schemars::SchemaGenerator::default().into_root_schema_for::<T>();
        Self::from_schema(schema.as_value())
    }

    /// The known keys described by a JSON schema (with `$defs` at its root).
    /// `properties`, `additionalProperties`, `items`, local `$ref`s and
    /// `anyOf`/`oneOf`/`allOf` are followed; variants are unioned, so every
    /// key of every enum variant is known.
    pub fn from_schema(root: &Json) -> Self {
        shape(root, root, 0).unwrap_or(Self::Any)
    }

    /// Whether `key` is known in this table.
    pub fn knows(&self, key: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Table { fields, other } => other.is_some() || fields.contains_key(key),
        }
    }

    /// What is known below `key`; [`KnownKeys::Any`] for an unknown key.
    pub fn child(&self, key: &str) -> &KnownKeys {
        match self {
            Self::Any => &ANY,
            Self::Table { fields, other } => fields.get(key).or(other.as_deref()).unwrap_or(&ANY),
        }
    }

    fn union(self, other: Self) -> Self {
        match (self, other) {
            (
                Self::Table {
                    fields: mut a,
                    other: a_other,
                },
                Self::Table {
                    fields: b,
                    other: b_other,
                },
            ) => {
                for (key, b_child) in b {
                    let merged = match a.remove(&key) {
                        Some(a_child) => a_child.union(b_child),
                        None => b_child,
                    };
                    a.insert(key, merged);
                }
                let other = match (a_other, b_other) {
                    (Some(x), Some(y)) => Some(Box::new(x.union(*y))),
                    (x, y) => x.or(y),
                };
                Self::Table { fields: a, other }
            }
            _ => Self::Any,
        }
    }
}

fn union_opt(a: Option<KnownKeys>, b: Option<KnownKeys>) -> Option<KnownKeys> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.union(b)),
        (a, b) => a.or(b),
    }
}

/// The shape of `schema`, or `None` for a leaf: a scalar says nothing about keys.
fn shape(root: &Json, schema: &Json, depth: usize) -> Option<KnownKeys> {
    if depth > MAX_SCHEMA_DEPTH {
        return Some(KnownKeys::Any);
    }
    let obj = match schema {
        Json::Bool(true) => return Some(KnownKeys::Any),
        Json::Object(obj) => obj,
        _ => return None,
    };
    let mut acc = None;
    if let Some(target) = obj.get("$ref").and_then(Json::as_str) {
        let resolved = target
            .strip_prefix("#/$defs/")
            .and_then(|name| root.get("$defs")?.get(name));
        acc = match resolved {
            Some(def) => shape(root, def, depth + 1),
            // Unresolvable: assume everything is known (the old behavior).
            None => Some(KnownKeys::Any),
        };
    }
    let props = obj.get("properties").and_then(Json::as_object);
    let additional = obj
        .get("additionalProperties")
        .filter(|a| **a != Json::Bool(false));
    if props.is_some() || additional.is_some() {
        let fields = props
            .into_iter()
            .flatten()
            .map(|(k, v)| {
                let child = shape(root, v, depth + 1).unwrap_or(KnownKeys::Any);
                (k.clone(), child)
            })
            .collect();
        let other =
            additional.map(|a| Box::new(shape(root, a, depth + 1).unwrap_or(KnownKeys::Any)));
        acc = union_opt(acc, Some(KnownKeys::Table { fields, other }));
    } else if obj.get("type").and_then(Json::as_str) == Some("object")
        && !obj.contains_key("additionalProperties")
    {
        // An object schema with no properties at all accepts anything.
        acc = union_opt(acc, Some(KnownKeys::Any));
    }
    if let Some(items) = obj.get("items") {
        acc = union_opt(acc, shape(root, items, depth + 1));
    }
    for combinator in ["anyOf", "oneOf", "allOf"] {
        let variants = obj.get(combinator).and_then(Json::as_array);
        for variant in variants.into_iter().flatten() {
            acc = union_opt(acc, shape(root, variant, depth + 1));
        }
    }
    acc
}

/// A key in a document that the type doesn't know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownKey {
    /// Dotted path with array indexes, such as `headers[1].note`.
    pub path: String,
    /// Byte offset of the key in the input, when known.
    pub offset: Option<usize>,
}

/// Lists the keys in `content` that `known` doesn't know, in document order.
/// Returns nothing if `content` doesn't parse.
pub fn unknown_keys(content: &str, known: &KnownKeys) -> Vec<UnknownKey> {
    let mut out = Vec::new();
    if let Ok(doc) = toml_edit::Document::parse(content)
        && let Some(table) = doc.as_item().as_table()
    {
        walk_table(table, known, "", &mut out);
    }
    out
}

fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

fn walk_table(table: &Table, known: &KnownKeys, prefix: &str, out: &mut Vec<UnknownKey>) {
    for (key, item) in table.iter() {
        let path = join(prefix, key);
        if !known.knows(key) {
            let offset = table
                .get_key_value(key)
                .and_then(|(k, _)| k.span())
                .map(|s| s.start);
            out.push(UnknownKey { path, offset });
            continue;
        }
        let child = known.child(key);
        match item {
            Item::Table(t) => walk_table(t, child, &path, out),
            Item::ArrayOfTables(a) => {
                for (i, t) in a.iter().enumerate() {
                    walk_table(t, child, &format!("{path}[{i}]"), out);
                }
            }
            Item::Value(v) => walk_value(v, child, &path, out),
            Item::None => {}
        }
    }
}

fn walk_value(value: &Value, known: &KnownKeys, path: &str, out: &mut Vec<UnknownKey>) {
    match value {
        Value::InlineTable(t) => {
            for (key, v) in t.iter() {
                let child_path = join(path, key);
                if known.knows(key) {
                    walk_value(v, known.child(key), &child_path, out);
                } else {
                    let offset = t
                        .get_key_value(key)
                        .and_then(|(k, _)| k.span())
                        .map(|s| s.start);
                    out.push(UnknownKey {
                        path: child_path,
                        offset,
                    });
                }
            }
        }
        Value::Array(a) => {
            for (i, v) in a.iter().enumerate() {
                walk_value(v, known, &format!("{path}[{i}]"), out);
            }
        }
        _ => {}
    }
}

fn merge_table(old: &mut Table, new: &Table, known: &KnownKeys) {
    let stale: Vec<String> = old
        .iter()
        .map(|(k, _)| k.to_owned())
        .filter(|k| !new.contains_key(k) && known.knows(k))
        .collect();
    for key in stale {
        old.remove(&key);
    }
    for (key, new_item) in new.iter() {
        match old.get_mut(key) {
            Some(old_item) => merge_item(old_item, new_item, known.child(key)),
            None => {
                let mut item = new_item.clone();
                set_positions(&mut item, None);
                old.insert(key, item);
            }
        }
    }
}

fn merge_inline(old: &mut InlineTable, new: &InlineTable, known: &KnownKeys) {
    let stale: Vec<String> = old
        .iter()
        .map(|(k, _)| k.to_owned())
        .filter(|k| !new.contains_key(k) && known.knows(k))
        .collect();
    for key in stale {
        old.remove(&key);
    }
    for (key, new_value) in new.iter() {
        match old.get_mut(key) {
            Some(old_value) => merge_value(old_value, new_value, known.child(key)),
            None => {
                old.insert(key, new_value.clone());
            }
        }
    }
}

fn merge_item(old: &mut Item, new: &Item, known: &KnownKeys) {
    match (&mut *old, new) {
        (Item::Table(o), Item::Table(n)) => merge_table(o, n, known),
        (Item::ArrayOfTables(o), Item::ArrayOfTables(n)) => {
            if o.len() == n.len() {
                for (ot, nt) in o.iter_mut().zip(n.iter()) {
                    merge_table(ot, nt, known);
                }
            } else {
                replace_item(old, new);
            }
        }
        (Item::Value(o), Item::Value(n)) => merge_value(o, n, known),
        // The user wrote `key = { ... }` where the serializer writes `[key]`:
        // keep the inline style.
        (Item::Value(Value::InlineTable(o)), Item::Table(n)) => {
            merge_inline(o, &n.clone().into_inline_table(), known);
        }
        // The user wrote `key = [{ ... }]` where the serializer writes `[[key]]`.
        (Item::Value(o @ Value::Array(_)), Item::ArrayOfTables(n)) => {
            merge_value(o, &Value::Array(n.clone().into_array()), known);
        }
        (Item::Table(o), Item::Value(Value::InlineTable(n))) => {
            merge_table(o, &n.clone().into_table(), known);
        }
        _ => replace_item(old, new),
    }
}

fn merge_value(old: &mut Value, new: &Value, known: &KnownKeys) {
    match (&mut *old, new) {
        (Value::InlineTable(o), Value::InlineTable(n)) => merge_inline(o, n, known),
        (Value::Array(o), Value::Array(n)) if o.len() == n.len() => {
            for (i, nv) in n.iter().enumerate() {
                if let Some(ov) = o.get_mut(i) {
                    merge_value(ov, nv, known);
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
    use crate::model::{Environment, Manifest, Request};

    #[derive(Serialize, JsonSchema)]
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
        merge_document(&mut doc, &new, &KnownKeys::Any);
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
        merge_document(&mut doc, &new, &KnownKeys::Any);
        assert_eq!(
            doc.to_string(),
            "[secrets]\ntoken = { description = \"b\" } # keep\n"
        );
    }

    #[test]
    fn known_keys_of_request() {
        let known = KnownKeys::of::<Request>();
        for key in ["name", "method", "url", "mode", "query", "headers", "body"] {
            assert!(known.knows(key), "{key}");
        }
        assert!(!known.knows("tags"));
        let headers = known.child("headers");
        assert!(headers.knows("enabled"));
        assert!(!headers.knows("note"));
        // The body's keys are the union of every variant's.
        let body = known.child("body");
        for key in ["type", "content", "content_type", "fields"] {
            assert!(body.knows(key), "{key}");
        }
        assert!(body.child("fields").knows("value"));
        assert!(known.child("settings").knows("timeout_ms"));
        assert!(!known.child("settings").knows("retries"));
    }

    #[test]
    fn known_keys_of_maps() {
        let manifest = KnownKeys::of::<Manifest>();
        assert!(manifest.child("vars").knows("anything"));
        let env = KnownKeys::of::<Environment>();
        let secret = env.child("secrets").child("token");
        assert!(secret.knows("description"));
        assert!(!secret.knows("rotate_every"));
    }

    #[test]
    fn unknown_keys_are_listed_with_offsets() {
        let src = "name = \"x\"\nmethod = \"GET\"\nurl = \"/\"\ntags = [1]\n\n\
                   [[headers]]\nname = \"a\"\nvalue = \"b\"\nnote = \"n\"\n\n\
                   [extra]\nk = 1\n";
        let found = unknown_keys(src, &KnownKeys::of::<Request>());
        let paths: Vec<&str> = found.iter().map(|k| k.path.as_str()).collect();
        assert_eq!(paths, ["tags", "headers[0].note", "extra"]);
        assert_eq!(found[0].offset, src.find("tags"));
    }
}
