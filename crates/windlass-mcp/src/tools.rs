//! Action specs as MCP tools, and action results as MCP tool results.
//!
//! # Tool names
//!
//! A tool is named exactly like its action (`request.send`). The MCP tool
//! name rules (SEP-986, in the `2025-11-25` revision and later, which rmcp
//! 3.13 implements) allow `A-Z a-z 0-9 _ - .`, so action ids, which are
//! dotted lowercase segments, need no mapping. [`tool_name`] and
//! [`action_id`] are the identity, kept as the one place to change should a
//! client ever need a mapping.
//!
//! (The built-in agent maps `.` to `_` because the Messages API forbids dots
//! in tool names; MCP does not.)
//!
//! # A small tool list
//!
//! Every tool definition costs the client's model context on every turn,
//! so the list is kept small (ARCHITECTURE.md §8b, "Slim tool list"):
//!
//! - A product sorts its actions into named groups ([`ToolCatalog`]); only
//!   its default groups are offered unless more are chosen (`--tools`).
//! - Tools no MCP client can ever succeed with are never listed
//!   ([`HiddenActions`]).
//! - A definition carries the first sentence of the action's description,
//!   a compacted input schema ([`compact_schema`]) and no `outputSchema`;
//!   the workflow lives in the server instructions.
//! - A result is the output as compact JSON text, once.

use std::borrow::Cow;
use std::sync::Arc;

use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use serde_json::Value;
use windlass_core::action::{ActionError, ActionSpec, ErrorCode, SideEffect};

/// Text a product passes in: usually a `&'static str`, owned when built at
/// run time.
pub type Text = Cow<'static, str>;

/// The actions never offered as tools, because no MCP client can ever
/// succeed with them. An action is hidden if its id starts with one of
/// [`prefixes`](Self::prefixes), ends with one of
/// [`suffixes`](Self::suffixes) or is one of [`ids`](Self::ids).
///
/// The [`Default`] hides what the kernel's own actions require: `approval.*`
/// (no MCP client may answer its own approval) and `secret.*` (writing or
/// deleting keychain secrets is hard-denied to MCP callers, so they aren't
/// listed either). A product adds its own rules on top.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenActions {
    pub prefixes: Vec<Text>,
    pub suffixes: Vec<Text>,
    pub ids: Vec<Text>,
}

/// Prefixes [`HiddenActions::default`] hides.
pub const KERNEL_HIDDEN_PREFIXES: &[&str] = &["approval.", "secret."];

impl Default for HiddenActions {
    fn default() -> Self {
        Self {
            prefixes: KERNEL_HIDDEN_PREFIXES
                .iter()
                .map(|p| Text::Borrowed(p))
                .collect(),
            suffixes: Vec::new(),
            ids: Vec::new(),
        }
    }
}

impl HiddenActions {
    /// Whether the action `id` is never offered.
    pub fn hides(&self, id: &str) -> bool {
        self.prefixes.iter().any(|p| id.starts_with(p.as_ref()))
            || self.ids.iter().any(|i| i == id)
            || self.suffixes.iter().any(|s| id.ends_with(s.as_ref()))
    }
}

/// One tool group, chosen by name with `--tools` (or `?tools=`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolGroupDef {
    /// The name used in `--tools`, e.g. `core`.
    pub name: Text,
    /// Actions in this group by id. Ids win over every group's prefixes.
    pub ids: Vec<Text>,
    /// Actions in this group by id prefix, e.g. `schema.`.
    pub prefixes: Vec<Text>,
}

impl ToolGroupDef {
    /// A group with no members of its own (a fallback, or one filled with
    /// [`ids`](Self::ids) and [`prefixes`](Self::prefixes) later).
    pub fn new(name: impl Into<Text>) -> Self {
        Self {
            name: name.into(),
            ids: Vec::new(),
            prefixes: Vec::new(),
        }
    }

    /// The group with these member ids.
    #[must_use]
    pub fn ids(mut self, ids: impl IntoIterator<Item = impl Into<Text>>) -> Self {
        self.ids.extend(ids.into_iter().map(Into::into));
        self
    }

    /// The group with these member id prefixes.
    #[must_use]
    pub fn prefixes(mut self, prefixes: impl IntoIterator<Item = impl Into<Text>>) -> Self {
        self.prefixes.extend(prefixes.into_iter().map(Into::into));
        self
    }
}

/// A set of a [`ToolCatalog`]'s groups, by their index in
/// [`ToolCatalog::groups`] (at most 64 groups).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GroupSet(u64);

impl GroupSet {
    /// No group.
    pub const EMPTY: Self = Self(0);

    /// The set of only the group at `index`.
    pub const fn of(index: usize) -> Self {
        Self::EMPTY.with(index)
    }

    /// The set with the group at `index` added.
    #[must_use]
    pub const fn with(self, index: usize) -> Self {
        if index < 64 {
            Self(self.0 | (1 << index))
        } else {
            self
        }
    }

    /// Whether the group at `index` is in the set.
    pub const fn contains(self, index: usize) -> bool {
        index < 64 && self.0 & (1 << index) != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// A product's tools: which groups exist, which actions belong to each,
/// which actions are never offered, and per-tool schema tweaks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCatalog {
    /// Every group, in display order.
    pub groups: Vec<ToolGroupDef>,
    /// The index of the group an action belongs to when no group's ids or
    /// prefixes claim it.
    pub fallback: usize,
    /// The groups offered when none are chosen.
    pub default: GroupSet,
    /// An example list for the error when `--tools` names no group, e.g.
    /// `core,schema`.
    pub example: Text,
    /// Actions never offered, in any group.
    pub hidden: HiddenActions,
    /// `(tool, argument)` pairs left out of the tool's schema: arguments
    /// only the user's own clients may use, or that the connection fills
    /// in (a workspace). The tool is an action id or a pattern: `*` for
    /// every tool, `prefix*` for every id starting with `prefix`
    /// ([`glob_matches`](windlass_core::action::glob_matches)).
    pub hidden_arguments: Vec<(Text, Text)>,
    /// `(tool, argument)` pairs whose description names another tool's
    /// argument with the same shape ("Same shape as request.update's
    /// `patch`"): only that description is listed, not the shape a second
    /// time.
    pub shape_by_reference: Vec<(Text, Text)>,
}

impl ToolCatalog {
    /// Every group.
    pub fn all(&self) -> GroupSet {
        (0..self.groups.len()).fold(GroupSet::EMPTY, GroupSet::with)
    }

    /// The index of the group the action `id` belongs to: the first group
    /// listing it in its ids, else the first whose prefix it has, else
    /// [`fallback`](Self::fallback).
    pub fn group_of(&self, id: &str) -> usize {
        self.groups
            .iter()
            .position(|g| g.ids.iter().any(|i| i == id))
            .or_else(|| {
                self.groups
                    .iter()
                    .position(|g| g.prefixes.iter().any(|p| id.starts_with(p.as_ref())))
            })
            .unwrap_or(self.fallback)
    }

    /// Whether the action `id` is offered with `groups`: not
    /// [`hidden`](Self::hidden), and in one of the groups.
    pub fn offers(&self, groups: GroupSet, id: &str) -> bool {
        !self.hidden.hides(id) && groups.contains(self.group_of(id))
    }

    /// Parses a comma-separated list of group names, or `all`.
    pub fn parse(&self, s: &str) -> Result<GroupSet, String> {
        let mut groups = GroupSet::EMPTY;
        for name in s.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            if name == "all" {
                groups = self.all();
                continue;
            }
            let index = self
                .groups
                .iter()
                .position(|g| g.name == name)
                .ok_or_else(|| {
                    let names: Vec<&str> = self.groups.iter().map(|g| g.name.as_ref()).collect();
                    format!(
                        "unknown tool group {name:?}; expected a comma-separated list of {}, or all",
                        names.join(", ")
                    )
                })?;
            groups = groups.with(index);
        }
        if groups.is_empty() {
            return Err(format!(
                "no tool group given; expected e.g. {} or all",
                self.example
            ));
        }
        Ok(groups)
    }

    /// `groups` as [`parse`](Self::parse) reads them: `all`, or the names
    /// in display order, comma-separated.
    pub fn format(&self, groups: GroupSet) -> String {
        if groups == self.all() {
            return "all".to_owned();
        }
        let names: Vec<&str> = self
            .groups
            .iter()
            .enumerate()
            .filter(|(i, _)| groups.contains(*i))
            .map(|(_, g)| g.name.as_ref())
            .collect();
        names.join(",")
    }

    /// The tool for an action spec.
    ///
    /// - Description: the first sentence of the action's description (its
    ///   title if it has none), plus "Needs the user's approval." for writes
    ///   and sends.
    /// - `inputSchema`: the action's input schema, compacted
    ///   ([`compact_schema`]), without [`hidden_arguments`](Self::hidden_arguments);
    ///   an argument in [`shape_by_reference`](Self::shape_by_reference)
    ///   keeps only its description.
    /// - No `outputSchema`: results are JSON text (see [`success_result`]).
    /// - Annotations: `read` is read-only; `write` is not destructive
    ///   (edits) except for `*.delete`; `external` is open-world.
    pub fn tool_for(&self, spec: &ActionSpec) -> Tool {
        let id = spec.id.as_str();
        let mut description = first_sentence(&spec.description);
        if description.is_empty() {
            description = format!("{}.", spec.title.trim_end_matches('.'));
        }
        if spec.side_effect != SideEffect::Read {
            description.push_str(" Needs the user's approval.");
        }

        let annotations = ToolAnnotations::default();
        let annotations = match spec.side_effect {
            SideEffect::Read => annotations.read_only(true).open_world(false),
            SideEffect::Write => annotations
                .read_only(false)
                .destructive(id.ends_with(".delete"))
                .open_world(false),
            SideEffect::External => annotations.read_only(false).open_world(true),
        };

        let mut schema = compact_schema(&spec.input_schema);
        for (tool, property) in &self.hidden_arguments {
            if windlass_core::action::glob_matches(tool, id)
                && let Some(Value::Object(properties)) = schema.get_mut("properties")
            {
                properties.remove(property.as_ref());
            }
        }
        for (tool, property) in &self.shape_by_reference {
            if tool == id
                && let Some(Value::Object(properties)) = schema.get_mut("properties")
                && let Some(Value::Object(field)) = properties.get_mut(property.as_ref())
            {
                field.retain(|key, _| key == "description");
                field.insert("type".into(), Value::from("object"));
            }
        }
        Tool::new(tool_name(id).to_owned(), description, Arc::new(schema))
            .with_annotations(annotations)
    }
}

/// The MCP tool name for an action id: the id itself (see the module docs).
pub fn tool_name(action_id: &str) -> &str {
    action_id
}

/// The action id for an MCP tool name: the name itself (see the module docs).
pub fn action_id(tool_name: &str) -> &str {
    tool_name
}

/// The first sentence of `text` (up to the first `.` followed by a space or
/// a line break, not counting "e.g." and "i.e."), with whitespace runs
/// collapsed.
pub fn first_sentence(text: &str) -> String {
    let text = collapse_whitespace(text);
    let mut search = 0;
    while let Some(found) = text[search..].find(". ") {
        let end = search + found;
        let before = &text[..end];
        if before.ends_with("e.g") || before.ends_with("i.e") {
            search = end + 2;
            continue;
        }
        return text[..=end].to_owned();
    }
    text
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Keys that cost tokens and don't help a model call a tool correctly
/// (the registry still validates every input against the full schema).
const DROPPED_KEYS: &[&str] = &["$schema", "title", "format", "examples", "pattern"];

/// `schema` as a compact JSON object for a tool's `inputSchema`:
///
/// - the root's `description` (the tool's description says it), `$schema`,
///   every `title`, `format`, `examples`, `pattern` and
///   `additionalProperties: false` are dropped;
/// - `minimum: 0` on integers goes, and `type: [T, "null"]` becomes `T`
///   (optional fields are simply not `required`);
/// - a `oneOf`/`anyOf` of string constants becomes an `enum`;
/// - `anyOf: [S, {type: null}]` becomes `S`;
/// - descriptions of `oneOf`/`anyOf` variants, of array `items` and of
///   properties nested more than [`DESCRIBED_DEPTH`] levels deep go (the
///   enclosing property's description covers them), and whitespace in the
///   rest is collapsed.
///
/// A schema that isn't an object becomes `{ "type": "object" }`.
pub fn compact_schema(schema: &Value) -> JsonObject {
    let mut schema = schema.clone();
    compact(&mut schema, 0, false);
    match schema {
        Value::Object(mut map) => {
            map.remove("description");
            map
        }
        _ => {
            let mut map = JsonObject::new();
            map.insert("type".into(), Value::String("object".into()));
            map
        }
    }
}

/// How deep property descriptions are kept: the tool's arguments (1) and
/// their fields (2), e.g. `request.url`.
pub const DESCRIBED_DEPTH: usize = 2;

fn compact(schema: &mut Value, depth: usize, drop_description: bool) {
    let Value::Object(map) = schema else {
        return;
    };
    // `anyOf: [S, {type: null}]` (an optional enum or object): `S`, keeping
    // this level's description.
    if let Some(Value::Array(variants)) = map.get("anyOf")
        && variants.len() == 2
        && let Some(null_at) = variants
            .iter()
            .position(|v| v == &serde_json::json!({ "type": "null" }))
        && let Some(Value::Object(inner)) = variants.get(1 - null_at).cloned()
    {
        map.remove("anyOf");
        for (key, value) in inner {
            map.entry(key).or_insert(value);
        }
    }
    let drop_description = drop_description || depth > DESCRIBED_DEPTH;
    for key in DROPPED_KEYS {
        map.remove(*key);
    }
    if map.get("additionalProperties") == Some(&Value::Bool(false)) {
        map.remove("additionalProperties");
    }
    if drop_description {
        map.remove("description");
    } else if let Some(Value::String(d)) = map.get_mut("description") {
        *d = collapse_whitespace(d);
    }
    if let Some(Value::Array(types)) = map.get("type")
        && types.len() == 2
        && types.contains(&Value::from("null"))
        && let Some(other) = types.iter().find(|t| *t != &Value::from("null")).cloned()
    {
        map.insert("type".into(), other);
    }
    if map.get("type") == Some(&Value::from("integer"))
        && map.get("minimum") == Some(&Value::from(0))
    {
        map.remove("minimum");
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(Value::Array(variants)) = map.get(key) {
            let consts: Option<Vec<Value>> = variants
                .iter()
                .map(|v| v.get("const").filter(|c| c.is_string()).cloned())
                .collect();
            if let Some(consts) = consts.filter(|c| !c.is_empty()) {
                map.remove(key);
                map.insert("type".into(), Value::from("string"));
                map.insert("enum".into(), Value::Array(consts));
            }
        }
    }
    for (key, value) in map.iter_mut() {
        match key.as_str() {
            "properties" | "$defs" | "definitions" | "patternProperties" => {
                if let Value::Object(children) = value {
                    for child in children.values_mut() {
                        compact(child, depth + 1, false);
                    }
                }
            }
            "oneOf" | "anyOf" | "allOf" => {
                if let Value::Array(variants) = value {
                    for variant in variants {
                        compact(variant, depth, true);
                    }
                }
            }
            "items" | "additionalProperties" => compact(value, depth, true),
            _ => {}
        }
    }
}

/// A successful action output, as compact JSON text: the one payload every
/// client hands its model. No `structuredContent`: clients differ in which
/// of the two they read (some only `content`), and sending both doubles the
/// bytes for nothing, since no tool declares an `outputSchema`.
pub fn success_result(output: Value) -> CallToolResult {
    let text = match &output {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    CallToolResult::success(vec![ContentBlock::text(text)])
}

/// An [`ActionError`] as a tool result with `isError: true`, so the model
/// can read the code, message and details (a protocol error would hide
/// them from it). An `approval_required` error gets `approval_hint` (the
/// product's [`McpProduct::approval_hint`](crate::McpProduct::approval_hint))
/// as a `hint:` line.
pub fn error_result(error: &ActionError, approval_hint: &str) -> CallToolResult {
    let mut text = format!("{}: {}", error.code.as_str(), error.message);
    if let Some(details) = &error.details {
        let details = serde_json::to_string_pretty(details).unwrap_or_else(|_| details.to_string());
        text.push_str("\ndetails: ");
        text.push_str(&details);
    }
    if error.code == ErrorCode::ApprovalRequired {
        text.push_str("\nhint: ");
        text.push_str(approval_hint);
    }
    CallToolResult::error(vec![ContentBlock::text(text)])
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use serde_json::json;
    use windlass_core::action::ActionId;

    use super::*;

    fn spec(id: &str, side_effect: SideEffect) -> ActionSpec {
        ActionSpec {
            id: ActionId::new(id).unwrap(),
            title: "Do It".into(),
            description: "Does it.".into(),
            side_effect,
            long_running: false,
            input_schema: json!({ "type": "object", "properties": { "x": { "type": "string" } } }),
            output_schema: json!({ "type": "object" }),
        }
    }

    #[test]
    fn names_round_trip_and_are_valid_mcp_tool_names() {
        for id in ["query.run", "workspace.open", "schema.get", "a_b.c_d.e"] {
            let name = tool_name(id);
            assert_eq!(action_id(name), id);
            assert!(name.len() <= 128);
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')),
                "{name}"
            );
        }
    }

    /// Another product's catalog: its own groups, defaults and hidden
    /// actions, plus the kernel's.
    #[test]
    fn a_catalog_for_another_product() {
        let mut hidden = HiddenActions::default();
        hidden.ids.push("db.drop_everything".into());
        let catalog = ToolCatalog {
            groups: vec![
                ToolGroupDef::new("core").ids(["query.run", "schema.get"]),
                ToolGroupDef::new("admin"),
                ToolGroupDef::new("schema").prefixes(["schema."]),
            ],
            fallback: 1,
            default: GroupSet::of(0),
            example: "core,schema".into(),
            hidden,
            hidden_arguments: vec![("query.run".into(), "unsafe".into())],
            shape_by_reference: Vec::new(),
        };
        assert_eq!(catalog.group_of("schema.get"), 0, "ids win over prefixes");
        assert_eq!(catalog.group_of("schema.diff"), 2);
        assert_eq!(catalog.group_of("user.create"), 1);
        assert!(catalog.offers(catalog.default, "query.run"));
        assert!(!catalog.offers(catalog.default, "schema.diff"));
        assert!(!catalog.offers(catalog.all(), "secret.set"), "kernel rule");
        assert!(
            !catalog.offers(catalog.all(), "approval.respond"),
            "kernel rule"
        );
        assert!(!catalog.offers(catalog.all(), "db.drop_everything"));
        assert!(
            catalog.offers(catalog.all(), "agent.run"),
            "another product's rule only"
        );

        let set = catalog.parse("schema, core").unwrap();
        assert_eq!(catalog.format(set), "core,schema");
        assert_eq!(catalog.format(catalog.parse("all").unwrap()), "all");
        assert_eq!(
            catalog.parse("extra").unwrap_err(),
            "unknown tool group \"extra\"; expected a comma-separated list of core, admin, schema, or all"
        );
        assert_eq!(
            catalog.parse("").unwrap_err(),
            "no tool group given; expected e.g. core,schema or all"
        );

        let mut s = spec("query.run", SideEffect::Read);
        s.input_schema = json!({ "type": "object", "properties": {
            "sql": { "type": "string" }, "unsafe": { "type": "boolean" }
        } });
        let tool = catalog.tool_for(&s);
        assert!(tool.input_schema["properties"].get("unsafe").is_none());
        assert!(tool.input_schema["properties"].get("sql").is_some());
    }

    #[test]
    fn hidden_arguments_take_wildcards() {
        let catalog = ToolCatalog {
            groups: vec![ToolGroupDef::new("core")],
            fallback: 0,
            default: GroupSet::of(0),
            example: "core".into(),
            hidden: HiddenActions::default(),
            hidden_arguments: vec![
                ("*".into(), "workspace".into()),
                ("query.*".into(), "unsafe".into()),
            ],
            shape_by_reference: Vec::new(),
        };
        let with = |id: &str| {
            let mut s = spec(id, SideEffect::Read);
            s.input_schema = json!({ "type": "object", "properties": {
                "workspace": { "type": "string" }, "unsafe": { "type": "boolean" },
                "name": { "type": "string" }
            } });
            catalog.tool_for(&s).input_schema["properties"].clone()
        };
        let query = with("query.run");
        assert!(query.get("workspace").is_none() && query.get("unsafe").is_none());
        let schema = with("schema.get");
        assert!(schema.get("workspace").is_none());
        assert!(schema.get("unsafe").is_some() && schema.get("name").is_some());
    }

    #[test]
    fn first_sentences() {
        assert_eq!(first_sentence("One. Two."), "One.");
        assert_eq!(
            first_sentence("A URL, e.g. \"x\", i.e. this.\nNext."),
            "A URL, e.g. \"x\", i.e. this."
        );
        assert_eq!(first_sentence("No period"), "No period");
        assert_eq!(first_sentence("Line\n  break. More"), "Line break.");
    }

    #[test]
    fn compacts_schemas() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": "Input",
            "description": "Root.",
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "n": { "type": ["integer", "null"], "format": "uint64", "minimum": 0,
                       "description": "A\n  number." },
                "mode": { "description": "The mode.", "oneOf": [
                    { "const": "a", "type": "string", "description": "A." },
                    { "const": "b", "type": "string", "description": "B." }
                ] },
                "list": { "type": "array", "items": { "type": "string", "description": "x" } },
                "vars": { "type": "object", "additionalProperties": { "type": "string" } },
                "body": { "oneOf": [
                    { "type": "object", "description": "Json.", "title": "J",
                      "properties": { "content": { "type": "string" } } }
                ] }
            },
            "required": ["mode"]
        });
        assert_eq!(
            Value::Object(compact_schema(&schema)),
            json!({
                "type": "object",
                "properties": {
                    "n": { "type": "integer", "description": "A number." },
                    "mode": { "description": "The mode.", "type": "string", "enum": ["a", "b"] },
                    "list": { "type": "array", "items": { "type": "string" } },
                    "vars": { "type": "object", "additionalProperties": { "type": "string" } },
                    "body": { "oneOf": [
                        { "type": "object", "properties": { "content": { "type": "string" } } }
                    ] }
                },
                "required": ["mode"]
            })
        );
        assert_eq!(
            Value::Object(compact_schema(&json!(true))),
            json!({ "type": "object" })
        );
    }

    #[test]
    fn errors_carry_code_message_and_details() {
        let error = ActionError::invalid_input("missing variables")
            .with_details(json!({ "missing": ["token"] }));
        let result = error_result(&error, "answer in the app");
        assert_eq!(result.is_error, Some(true));
        let text = serde_json::to_value(&result.content[0]).unwrap();
        let text = text["text"].as_str().unwrap();
        assert!(
            text.starts_with("invalid_input: missing variables"),
            "{text}"
        );
        assert!(text.contains("\"token\""), "{text}");
    }

    #[test]
    fn approval_errors_carry_the_hint() {
        let result = error_result(
            &ActionError::approval_required("run it?"),
            "answer in the app",
        );
        let text = serde_json::to_value(&result.content[0]).unwrap();
        let text = text["text"].as_str().unwrap();
        assert!(text.ends_with("\nhint: answer in the app"), "{text}");
        let other = error_result(&ActionError::failed("no"), "answer in the app");
        let text = serde_json::to_value(&other.content[0]).unwrap();
        assert!(!text["text"].as_str().unwrap().contains("hint:"));
    }

    #[test]
    fn success_is_compact_json_text_once() {
        let result = success_result(json!({ "a": 1, "b": [true] }));
        assert!(result.structured_content.is_none());
        assert_eq!(result.is_error, Some(false));
        let text = serde_json::to_value(&result.content[0]).unwrap();
        assert_eq!(text["text"], r#"{"a":1,"b":[true]}"#);
    }
}
