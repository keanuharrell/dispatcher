//! `[expect]` and `[capture]` in request files (ARCHITECTURE.md §5,
//! "Assertions and captures"): what a response must look like, and values
//! to take from it for later requests.
//!
//! ```toml
//! [expect]
//! status = 201                  # or [200, 201], or "2xx"
//! max_ms = 500
//! body_contains = "ok"
//!
//! [expect.headers]
//! content-type = "~json"        # exact, or `~regex`
//!
//! [expect.json]
//! "$.id" = { exists = true }
//! "$.name" = "ada"              # shorthand for { equals = "ada" }
//!
//! [capture]
//! token = "$.token"             # JSONPath (RFC 9535) into the JSON body
//! location = "header.Location"
//! session = "cookie.session"
//! ```
//!
//! [`evaluate`] checks a response against both and returns one
//! [`CheckResult`] per check plus the captured values. It never masks:
//! `request.send` masks the results with the send's masker before they
//! leave the action.

use std::borrow::Cow;
use std::fmt;

use indexmap::IndexMap;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json_path::JsonPath;

use crate::action::is_sensitive_key;
use crate::transport::Header;

/// `actual` values longer than this many characters are cut in results.
const MAX_ACTUAL_CHARS: usize = 120;

/// The `[expect]` table of a request file. Every key is optional; an empty
/// table checks nothing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Expect {
    /// Expected status: a code (201), a list of codes ([200, 201]) or a
    /// class such as "2xx". Without it, `dispatch run` fails statuses of
    /// 400 and above (`--fail-on-status`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusExpect>,
    /// The response must arrive within this many milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ms: Option<u64>,
    /// The body (as text) must contain this string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_contains: Option<String>,
    /// Response headers by name (case-insensitive): the exact value, or
    /// "~regex" to search for a pattern ("~json").
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub headers: IndexMap<String, TextMatch>,
    /// Checks on the JSON body, by JSONPath ("$.id", "$.items[0].name"):
    /// a value to equal, or a table of checks: exists, equals, type,
    /// matches, length.
    #[serde(
        default,
        skip_serializing_if = "IndexMap::is_empty",
        deserialize_with = "json_checks"
    )]
    pub json: IndexMap<String, JsonMatcher>,
}

impl Expect {
    /// Whether nothing is checked.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

fn json_checks<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<IndexMap<String, JsonMatcher>, D::Error> {
    let checks = IndexMap::<String, JsonMatcher>::deserialize(deserializer)?;
    for path in checks.keys() {
        parse_path(path).map_err(de::Error::custom)?;
    }
    Ok(checks)
}

/// Parses a JSONPath, with an error message that names it.
fn parse_path(path: &str) -> Result<JsonPath, String> {
    JsonPath::parse(path).map_err(|e| {
        format!("invalid JSONPath {path:?}: {e} (paths start with `$`, e.g. \"$.items[0].id\")")
    })
}

// ---------------------------------------------------------------------------
// status

/// Expected status codes: one pattern or several (any may match).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusExpect(Vec<StatusPattern>);

/// A status code (`201`) or class (`2xx`, `20x`), lowercase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusPattern(String);

impl StatusPattern {
    /// Validates `"201"`, `"2xx"` or `"20x"` (any case).
    pub fn new(pattern: &str) -> Result<Self, String> {
        let p = pattern.trim().to_ascii_lowercase();
        let b = p.as_bytes();
        let valid = b.len() == 3
            && (b'1'..=b'5').contains(&b[0])
            && (b[1].is_ascii_digit() && (b[2].is_ascii_digit() || b[2] == b'x')
                || (b[1] == b'x' && b[2] == b'x'));
        if valid {
            Ok(Self(p))
        } else {
            Err(format!(
                "invalid status {pattern:?}: expected a code such as 201 or a class such as \"2xx\""
            ))
        }
    }

    /// Whether `status` matches.
    pub fn matches(&self, status: u16) -> bool {
        let code = status.to_string();
        code.len() == 3
            && self
                .0
                .bytes()
                .zip(code.bytes())
                .all(|(p, c)| p == b'x' || p == c)
    }

    /// The pattern as written in results: `201`, `2xx`.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl StatusExpect {
    /// One or more patterns.
    pub fn new(patterns: Vec<StatusPattern>) -> Option<Self> {
        (!patterns.is_empty()).then_some(Self(patterns))
    }

    /// The patterns, in order.
    pub fn patterns(&self) -> &[StatusPattern] {
        &self.0
    }

    /// Whether any pattern matches `status`.
    pub fn matches(&self, status: u16) -> bool {
        self.0.iter().any(|p| p.matches(status))
    }

    /// `201`, `200 or 201`, `2xx`.
    pub fn describe(&self) -> String {
        let all: Vec<&str> = self.0.iter().map(StatusPattern::as_str).collect();
        match all.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
            _ => all.join(""),
        }
    }
}

impl Serialize for StatusPattern {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.parse::<u16>() {
            Ok(code) => serializer.serialize_u16(code),
            Err(_) => serializer.serialize_str(&self.0),
        }
    }
}

impl Serialize for StatusExpect {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => one.serialize(serializer),
            all => all.serialize(serializer),
        }
    }
}

struct StatusVisitor {
    list_allowed: bool,
}

impl<'de> Visitor<'de> for StatusVisitor {
    type Value = Vec<StatusPattern>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.list_allowed {
            f.write_str("a status code (201), a class (\"2xx\") or a list of them")
        } else {
            f.write_str("a status code (201) or a class (\"2xx\")")
        }
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        StatusPattern::new(&v.to_string())
            .map(|p| vec![p])
            .map_err(E::custom)
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        StatusPattern::new(&v.to_string())
            .map(|p| vec![p])
            .map_err(E::custom)
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        StatusPattern::new(v).map(|p| vec![p]).map_err(E::custom)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        if !self.list_allowed {
            return Err(de::Error::invalid_type(de::Unexpected::Seq, &self));
        }
        let mut out = Vec::new();
        while let Some(one) = seq.next_element::<OnePattern>()? {
            out.push(one.0);
        }
        Ok(out)
    }
}

/// One element of a status list.
struct OnePattern(StatusPattern);

impl<'de> Deserialize<'de> for OnePattern {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut all = deserializer.deserialize_any(StatusVisitor {
            list_allowed: false,
        })?;
        all.pop()
            .map(Self)
            .ok_or_else(|| de::Error::custom("empty status"))
    }
}

impl<'de> Deserialize<'de> for StatusExpect {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let patterns = deserializer.deserialize_any(StatusVisitor { list_allowed: true })?;
        Self::new(patterns).ok_or_else(|| de::Error::custom("the status list is empty"))
    }
}

impl JsonSchema for StatusExpect {
    fn schema_name() -> Cow<'static, str> {
        "StatusExpect".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "A status code (201), a class (\"2xx\", \"20x\") or a list of them.",
            "anyOf": [
                { "type": "integer", "minimum": 100, "maximum": 599 },
                { "type": "string", "pattern": "^[1-5]([0-9][0-9xX]|[xX][xX])$" },
                {
                    "type": "array",
                    "minItems": 1,
                    "items": { "type": ["integer", "string"] }
                }
            ]
        })
    }
}

// ---------------------------------------------------------------------------
// text matches (headers)

/// An exact string, or `~regex` to search for a pattern.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct TextMatch(String);

impl TextMatch {
    /// Validates the regex of a `~regex` value.
    pub fn new(text: impl Into<String>) -> Result<Self, String> {
        let text = text.into();
        if let Some(pattern) = text.strip_prefix('~') {
            compile(pattern)?;
        }
        Ok(Self(text))
    }

    /// As written.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn matches(&self, value: &str) -> bool {
        match self.0.strip_prefix('~') {
            Some(pattern) => compile(pattern).is_ok_and(|re| re.is_match(value)),
            None => self.0 == value,
        }
    }

    fn describe(&self) -> String {
        match self.0.strip_prefix('~') {
            Some(pattern) => format!("matching /{pattern}/"),
            None => quote(&self.0),
        }
    }
}

impl<'de> Deserialize<'de> for TextMatch {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(String::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

impl JsonSchema for TextMatch {
    fn schema_name() -> Cow<'static, str> {
        "TextMatch".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "The exact value, or \"~regex\" to search for a pattern."
        })
    }
}

fn compile(pattern: &str) -> Result<regex::Regex, String> {
    regex::Regex::new(pattern).map_err(|e| format!("invalid regex {pattern:?}: {e}"))
}

// ---------------------------------------------------------------------------
// JSON checks

/// A check on the value(s) a JSONPath selects: a value to equal, or a table
/// of checks.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonMatcher {
    /// Shorthand for `{ equals = value }`.
    Equals(Value),
    /// Explicit checks; all must pass.
    Checks(JsonChecks),
}

/// The checks a `[expect.json]` entry can make. At least one is set.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JsonChecks {
    /// `true`: the path selects something; `false`: it selects nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exists: Option<bool>,
    /// The selected value equals this (numbers compare by value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equals: Option<Value>,
    /// The selected value has this JSON type.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<JsonType>,
    /// The selected value is a string matching this regex (searched, not
    /// anchored).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matches: Option<String>,
    /// Characters of a string, items of an array, keys of an object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<u64>,
}

/// Keys of a [`JsonChecks`] table.
const CHECK_KEYS: &[&str] = &["exists", "equals", "type", "matches", "length"];

/// A JSON type for `type = "..."`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JsonType {
    String,
    Number,
    /// A number without a fraction.
    Integer,
    Boolean,
    Array,
    Object,
    Null,
}

impl JsonType {
    fn of(value: &Value) -> Self {
        match value {
            Value::String(_) => Self::String,
            Value::Number(n) if n.is_i64() || n.is_u64() => Self::Integer,
            Value::Number(_) => Self::Number,
            Value::Bool(_) => Self::Boolean,
            Value::Array(_) => Self::Array,
            Value::Object(_) => Self::Object,
            Value::Null => Self::Null,
        }
    }

    fn accepts(self, value: &Value) -> bool {
        let actual = Self::of(value);
        actual == self || (self == Self::Number && actual == Self::Integer)
    }

    fn name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Number => "number",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
            Self::Array => "array",
            Self::Object => "object",
            Self::Null => "null",
        }
    }

    fn article(self) -> &'static str {
        match self {
            Self::Integer | Self::Array | Self::Object => "an",
            _ => "a",
        }
    }
}

impl Serialize for JsonMatcher {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Equals(value) => value.serialize(serializer),
            Self::Checks(checks) => checks.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for JsonMatcher {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Self::from_value(value).map_err(de::Error::custom)
    }
}

impl JsonMatcher {
    /// A table with any check key (`exists`, `equals`, `type`, `matches`,
    /// `length`) is a table of checks, where every key must be one;
    /// anything else is a value to equal. `null` is refused (TOML has no
    /// null): use `type = "null"`.
    pub fn from_value(value: Value) -> Result<Self, String> {
        if contains_null(&value) {
            return Err("null can't be written in a request file; use { type = \"null\" }".into());
        }
        let is_checks = value
            .as_object()
            .is_some_and(|map| map.keys().any(|k| CHECK_KEYS.contains(&k.as_str())));
        if !is_checks {
            return Ok(Self::Equals(value));
        }
        let checks: JsonChecks = serde_json::from_value(value).map_err(|e| {
            format!(
                "{e} (a table of checks takes {}; to compare an object, write {{ equals = {{ ... }} }})",
                CHECK_KEYS.join(", ")
            )
        })?;
        if let Some(pattern) = &checks.matches {
            compile(pattern)?;
        }
        Ok(Self::Checks(checks))
    }
}

fn contains_null(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.iter().any(contains_null),
        Value::Object(map) => map.values().any(contains_null),
        _ => false,
    }
}

impl JsonSchema for JsonMatcher {
    fn schema_name() -> Cow<'static, str> {
        "JsonMatcher".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "A value to equal, or a table of checks: { exists: bool, equals: any, type: \"string\"|\"number\"|\"integer\"|\"boolean\"|\"array\"|\"object\"|\"null\", matches: regex, length: int }.",
            "anyOf": [
                {
                    "type": "object",
                    "properties": {
                        "exists": { "type": "boolean" },
                        "equals": {},
                        "type": { "type": "string", "enum": ["string", "number", "integer", "boolean", "array", "object", "null"] },
                        "matches": { "type": "string" },
                        "length": { "type": "integer", "minimum": 0 }
                    }
                },
                { "type": ["string", "number", "integer", "boolean", "array", "object"] }
            ]
        })
    }
}

// ---------------------------------------------------------------------------
// captures

/// A `[capture]` entry: where the value comes from, and whether it is a
/// secret. Written as the source alone (`token = "$.token"`) or as a table
/// (`id = { from = "$.id", secret = false }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capture {
    /// `$...` (JSONPath into the JSON body), `header.<Name>`,
    /// `cookie.<name>` (from `Set-Cookie`) or `body`.
    pub from: String,
    /// Whether the value is a secret; guessed from the name and source when
    /// absent ([`Capture::is_secret`]).
    pub secret: Option<bool>,
}

/// Where a capture's value comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureSource {
    /// A JSONPath into the JSON body.
    Json(String),
    /// A response header, by name (case-insensitive).
    Header(String),
    /// A cookie the response sets, by name.
    Cookie(String),
    /// The whole body, as text.
    Body,
}

impl CaptureSource {
    /// Parses `$...`, `header.Name`, `cookie.name` or `body`.
    pub fn parse(from: &str) -> Result<Self, String> {
        let from = from.trim();
        if from.starts_with('$') {
            parse_path(from)?;
            return Ok(Self::Json(from.to_owned()));
        }
        if let Some(name) = from.strip_prefix("header.").filter(|n| !n.is_empty()) {
            return Ok(Self::Header(name.to_owned()));
        }
        if let Some(name) = from.strip_prefix("cookie.").filter(|n| !n.is_empty()) {
            return Ok(Self::Cookie(name.to_owned()));
        }
        if from == "body" {
            return Ok(Self::Body);
        }
        Err(format!(
            "invalid capture source {from:?}: expected a JSONPath (\"$.token\"), \"header.<Name>\", \"cookie.<name>\" or \"body\""
        ))
    }
}

impl Capture {
    /// A capture from `from`, secret or not by the usual guess.
    pub fn new(from: impl Into<String>) -> Result<Self, String> {
        let from = from.into();
        CaptureSource::parse(&from)?;
        Ok(Self { from, secret: None })
    }

    /// The parsed source (validated on load).
    pub fn source(&self) -> Result<CaptureSource, String> {
        CaptureSource::parse(&self.from)
    }

    /// Whether the value captured as `name` is a secret: `secret` when
    /// given, else when the name or the source looks like a credential
    /// (`token`, `session`, `cookie`, `authorization`, `password`, `jwt`,
    /// ...; every cookie counts).
    pub fn is_secret(&self, name: &str) -> bool {
        if let Some(secret) = self.secret {
            return secret;
        }
        let source = match self.source() {
            Ok(CaptureSource::Cookie(_)) => return true,
            Ok(CaptureSource::Header(header)) => header,
            Ok(CaptureSource::Json(path)) => path,
            Ok(CaptureSource::Body) | Err(_) => String::new(),
        };
        looks_like_credential(name) || looks_like_credential(&source)
    }
}

/// Name fragments that mark a capture as a credential, beyond
/// [`is_sensitive_key`]'s.
const CREDENTIAL_HINTS: &[&str] = &[
    "session",
    "jwt",
    "credential",
    "bearer",
    "apikey",
    "api-key",
    "private",
    "refresh",
];

/// Whether a name or source (`$.data.access_token`, `X-Auth-Token`) looks
/// like it holds a credential.
pub fn looks_like_credential(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    // `auth` but not `author`; `authorization` is already sensitive.
    let auth = lower
        .match_indices("auth")
        .any(|(at, _)| !lower[at..].starts_with("author") || lower[at..].starts_with("authoriz"));
    auth || is_sensitive_key(&lower) || CREDENTIAL_HINTS.iter().any(|h| lower.contains(h))
}

impl Serialize for Capture {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.secret {
            None => serializer.serialize_str(&self.from),
            Some(secret) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("from", &self.from)?;
                map.serialize_entry("secret", &secret)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Capture {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            From(String),
            Table(Table),
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Table {
            from: String,
            #[serde(default)]
            secret: Option<bool>,
        }
        let (from, secret) = match Raw::deserialize(deserializer).map_err(|_| {
            de::Error::custom(
                "a capture is a source (\"$.token\", \"header.Location\", \"cookie.session\", \"body\") \
                 or a table { from = \"...\", secret = true|false }",
            )
        })? {
            Raw::From(from) => (from, None),
            Raw::Table(t) => (t.from, t.secret),
        };
        CaptureSource::parse(&from).map_err(de::Error::custom)?;
        Ok(Self { from, secret })
    }
}

impl JsonSchema for Capture {
    fn schema_name() -> Cow<'static, str> {
        "Capture".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "Where the value comes from: \"$.json.path\", \"header.<Name>\", \"cookie.<name>\" or \"body\"; or { from, secret } to say whether it is a secret (guessed from the name otherwise).",
            "anyOf": [
                { "type": "string" },
                {
                    "type": "object",
                    "properties": {
                        "from": { "type": "string" },
                        "secret": { "type": "boolean" }
                    },
                    "required": ["from"]
                }
            ]
        })
    }
}

// ---------------------------------------------------------------------------
// results

/// What a check looked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    Status,
    MaxMs,
    BodyContains,
    Header,
    Json,
    /// A `[capture]` entry: failed when its source has no value.
    Capture,
}

/// One check's outcome. `actual` is given for failures only, masked and cut
/// to 120 characters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckResult {
    pub check: CheckKind,
    /// The header name, JSONPath or capture name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// What was expected, e.g. "201", "to exist", "matching /json/".
    pub expected: String,
    pub ok: bool,
    /// What the response had instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<String>,
}

impl CheckResult {
    /// `$.id: expected to exist, got missing`, `status: expected 201, got 404`.
    pub fn describe(&self) -> String {
        let label = match (&self.target, self.check) {
            (Some(name), CheckKind::Capture) => format!("capture {name}"),
            (Some(target), _) => target.clone(),
            (None, CheckKind::Status) => "status".into(),
            (None, CheckKind::MaxMs) => "time".into(),
            (None, CheckKind::BodyContains) => "body".into(),
            (None, kind) => format!("{kind:?}").to_ascii_lowercase(),
        };
        match &self.actual {
            Some(actual) => format!("{label}: expected {}, got {actual}", self.expected),
            None => format!("{label}: expected {}", self.expected),
        }
    }

    /// Applies `f` (masking) to `expected` and `actual`.
    pub fn map_text(&mut self, f: impl Fn(&str) -> String) {
        self.expected = f(&self.expected);
        if let Some(actual) = &mut self.actual {
            *actual = f(actual);
        }
    }
}

/// The checks of one send, for `request.send`'s output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExpectReport {
    pub passed: usize,
    pub failed: usize,
    /// Every check, in file order (status, max_ms, body_contains, headers,
    /// json, then captures).
    pub results: Vec<CheckResult>,
}

impl ExpectReport {
    /// Counts `results`.
    pub fn new(results: Vec<CheckResult>) -> Self {
        let passed = results.iter().filter(|r| r.ok).count();
        Self {
            passed,
            failed: results.len() - passed,
            results,
        }
    }

    /// Whether every check passed.
    pub fn ok(&self) -> bool {
        self.failed == 0
    }
}

/// A value taken from a response by `[capture]`. `Debug` hides the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Captured {
    pub name: String,
    pub value: String,
    pub secret: bool,
}

impl fmt::Debug for Captured {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Captured")
            .field("name", &self.name)
            .field("secret", &self.secret)
            .finish_non_exhaustive()
    }
}

/// What [`evaluate`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Evaluation {
    pub results: Vec<CheckResult>,
    pub captured: Vec<Captured>,
}

/// The parts of a response the checks look at.
#[derive(Clone, Copy, Debug)]
pub struct ResponseFacts<'a> {
    pub status: u16,
    pub headers: &'a [Header],
    pub body: &'a [u8],
    pub duration_ms: u64,
}

// ---------------------------------------------------------------------------
// evaluation

/// Checks `facts` against `expect` and takes the `capture` values. A
/// capture whose source has no value is a failed [`CheckKind::Capture`]
/// result. Nothing is masked here.
pub fn evaluate(
    expect: &Expect,
    capture: &IndexMap<String, Capture>,
    facts: &ResponseFacts<'_>,
) -> Evaluation {
    let mut results = Vec::new();
    let body_text = || String::from_utf8_lossy(facts.body);
    let needs_json = !expect.json.is_empty()
        || capture
            .values()
            .any(|c| matches!(c.source(), Ok(CaptureSource::Json(_))));
    let json: Option<Result<Value, String>> = needs_json.then(|| {
        serde_json::from_slice(facts.body).map_err(|e| {
            if facts.body.is_empty() {
                "an empty body".to_owned()
            } else {
                format!("a body that isn't JSON ({e})")
            }
        })
    });

    if let Some(status) = &expect.status {
        let ok = status.matches(facts.status);
        results.push(CheckResult {
            check: CheckKind::Status,
            target: None,
            expected: status.describe(),
            ok,
            actual: (!ok).then(|| facts.status.to_string()),
        });
    }
    if let Some(max_ms) = expect.max_ms {
        let ok = facts.duration_ms <= max_ms;
        results.push(CheckResult {
            check: CheckKind::MaxMs,
            target: None,
            expected: format!("at most {max_ms} ms"),
            ok,
            actual: (!ok).then(|| format!("{} ms", facts.duration_ms)),
        });
    }
    if let Some(needle) = &expect.body_contains {
        let ok = body_text().contains(needle.as_str());
        results.push(CheckResult {
            check: CheckKind::BodyContains,
            target: None,
            expected: format!("to contain {}", quote(needle)),
            ok,
            actual: (!ok).then(|| {
                if facts.body.is_empty() {
                    "an empty body".to_owned()
                } else {
                    cut(&body_text())
                }
            }),
        });
    }
    for (name, matcher) in &expect.headers {
        let values: Vec<&str> = facts
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
            .collect();
        let ok = values.iter().any(|v| matcher.matches(v));
        results.push(CheckResult {
            check: CheckKind::Header,
            target: Some(name.clone()),
            expected: matcher.describe(),
            ok,
            actual: (!ok).then(|| {
                if values.is_empty() {
                    "missing".to_owned()
                } else {
                    cut(&quote(&values.join(", ")))
                }
            }),
        });
    }
    for (path, matcher) in &expect.json {
        let selected = match &json {
            Some(Ok(doc)) => select(path, doc),
            Some(Err(why)) => Err(why.clone()),
            None => Err("no body".to_owned()),
        };
        check_json(path, matcher, selected, &mut results);
    }

    let mut captured = Vec::new();
    for (name, spec) in capture {
        let value = match spec.source() {
            Ok(CaptureSource::Json(path)) => match &json {
                Some(Ok(doc)) => match select(&path, doc) {
                    Ok(Some(Value::String(s))) => Ok(s),
                    Ok(Some(other)) => Ok(other.to_string()),
                    Ok(None) => Err("missing".to_owned()),
                    Err(why) => Err(why),
                },
                Some(Err(why)) => Err(why.clone()),
                None => Err("no body".to_owned()),
            },
            Ok(CaptureSource::Header(header)) => facts
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case(&header))
                .map(|h| h.value.clone())
                .ok_or_else(|| "missing".to_owned()),
            Ok(CaptureSource::Cookie(cookie)) => {
                set_cookie(facts.headers, &cookie).ok_or_else(|| "no Set-Cookie for it".to_owned())
            }
            Ok(CaptureSource::Body) => Ok(body_text().into_owned()),
            Err(why) => Err(why),
        };
        let (ok, actual) = match value {
            Ok(value) => {
                captured.push(Captured {
                    name: name.clone(),
                    value,
                    secret: spec.is_secret(name),
                });
                (true, None)
            }
            Err(why) => (false, Some(why)),
        };
        results.push(CheckResult {
            check: CheckKind::Capture,
            target: Some(name.clone()),
            expected: format!("a value from {}", spec.from),
            ok,
            actual,
        });
    }
    Evaluation { results, captured }
}

/// What `path` selects in `doc`: `None` for nothing; the value for a
/// singular path (names and indexes only); an array of every node for any
/// other path (wildcards, filters, slices, `..`), even of one node.
fn select(path: &str, doc: &Value) -> Result<Option<Value>, String> {
    let compiled = parse_path(path)?;
    let nodes = compiled.query(doc).all();
    if nodes.is_empty() {
        return Ok(None);
    }
    if is_singular(path) {
        Ok(nodes.first().map(|v| (*v).clone()))
    } else {
        Ok(Some(Value::Array(nodes.into_iter().cloned().collect())))
    }
}

/// Whether a JSONPath can select at most one node: no `*`, `..`, `?`, `:`
/// or `,` outside quoted names.
fn is_singular(path: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut prev = '\0';
    let mut escaped = false;
    for c in path.chars() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '*' | '?' | ':' | ',' => return false,
            '.' if prev == '.' => return false,
            _ => {}
        }
        prev = c;
    }
    true
}

fn check_json(
    path: &str,
    matcher: &JsonMatcher,
    selected: Result<Option<Value>, String>,
    out: &mut Vec<CheckResult>,
) {
    let push = |out: &mut Vec<CheckResult>, expected: String, actual: Option<String>| {
        out.push(CheckResult {
            check: CheckKind::Json,
            target: Some(path.to_owned()),
            expected,
            ok: actual.is_none(),
            actual,
        });
    };
    // Every failing check reports what was there instead.
    let missing = |selected: &Result<Option<Value>, String>| match selected {
        Ok(None) => Some("missing".to_owned()),
        Err(why) => Some(why.clone()),
        Ok(Some(_)) => None,
    };
    let checks = match matcher {
        JsonMatcher::Equals(expected) => Cow::Owned(JsonChecks {
            equals: Some(expected.clone()),
            ..JsonChecks::default()
        }),
        JsonMatcher::Checks(checks) => Cow::Borrowed(checks),
    };
    if let Some(exists) = checks.exists {
        let actual = match (&selected, exists) {
            (Ok(Some(v)), false) => Some(show(v)),
            (Ok(Some(_)), true) | (Ok(None), false) => None,
            (Ok(None), true) => Some("missing".to_owned()),
            (Err(why), _) => Some(why.clone()),
        };
        let expected = if exists { "to exist" } else { "to be missing" };
        push(out, expected.to_owned(), actual);
    }
    if let Some(expected) = &checks.equals {
        let actual = missing(&selected).or_else(|| match &selected {
            Ok(Some(v)) if !json_eq(v, expected) => Some(show_typed(v, expected)),
            _ => None,
        });
        push(out, show(expected), actual);
    }
    if let Some(kind) = checks.kind {
        let actual = missing(&selected).or_else(|| match &selected {
            Ok(Some(v)) if !kind.accepts(v) => {
                let actual = JsonType::of(v);
                Some(format!(
                    "{} {} ({})",
                    actual.article(),
                    actual.name(),
                    show(v)
                ))
            }
            _ => None,
        });
        push(out, format!("{} {}", kind.article(), kind.name()), actual);
    }
    if let Some(pattern) = &checks.matches {
        let actual = missing(&selected).or_else(|| match &selected {
            Ok(Some(Value::String(s))) => {
                (!compile(pattern).is_ok_and(|re| re.is_match(s))).then(|| cut(&quote(s)))
            }
            Ok(Some(v)) => Some(format!("{} (not a string)", show(v))),
            _ => None,
        });
        push(out, format!("matching /{pattern}/"), actual);
    }
    if let Some(length) = checks.length {
        let actual = missing(&selected).or_else(|| match &selected {
            Ok(Some(v)) => match length_of(v) {
                Some(n) if n == length => None,
                Some(n) => Some(format!("length {n}")),
                None => Some(format!("{} (no length)", show(v))),
            },
            _ => None,
        });
        push(out, format!("length {length}"), actual);
    }
}

fn length_of(value: &Value) -> Option<u64> {
    let n = match value {
        Value::String(s) => s.chars().count(),
        Value::Array(a) => a.len(),
        Value::Object(o) => o.len(),
        _ => return None,
    };
    u64::try_from(n).ok()
}

/// JSON equality where numbers compare by value (`1` equals `1.0`).
fn json_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            x == y || matches!((x.as_f64(), y.as_f64()), (Some(x), Some(y)) if x == y)
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| json_eq(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| json_eq(v, w)))
        }
        _ => a == b,
    }
}

/// Compact JSON, cut.
fn show(value: &Value) -> String {
    cut(&value.to_string())
}

/// [`show`], plus the type when it differs from `expected`'s
/// (`"1" (string)` against `1`).
fn show_typed(value: &Value, expected: &Value) -> String {
    let (a, b) = (JsonType::of(value), JsonType::of(expected));
    let numbers = |t| matches!(t, JsonType::Number | JsonType::Integer);
    if a == b || (numbers(a) && numbers(b)) {
        show(value)
    } else {
        format!("{} ({})", show(value), a.name())
    }
}

fn quote(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| format!("{text:?}"))
}

/// `text` cut to [`MAX_ACTUAL_CHARS`] characters, with `…`.
fn cut(text: &str) -> String {
    match text.char_indices().nth(MAX_ACTUAL_CHARS) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

/// The value of cookie `name` in the response's `Set-Cookie` headers (the
/// last one wins, as in a browser).
fn set_cookie(headers: &[Header], name: &str) -> Option<String> {
    headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("set-cookie"))
        .filter_map(|h| {
            let pair = h.value.split(';').next()?;
            let (n, v) = pair.split_once('=')?;
            (n.trim() == name).then(|| v.trim().trim_matches('"').to_owned())
        })
        .next_back()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_patterns() {
        let p = StatusPattern::new("2XX").unwrap();
        assert!(p.matches(204) && !p.matches(301));
        assert!(StatusPattern::new("20x").unwrap().matches(201));
        assert!(!StatusPattern::new("20x").unwrap().matches(210));
        for bad in ["600", "2x1", "99", "abc", "1234"] {
            assert!(StatusPattern::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn singular_paths() {
        assert!(is_singular("$.a.b[0]"));
        assert!(is_singular("$['a.b*']"));
        assert!(!is_singular("$.items[*].id"));
        assert!(!is_singular("$..id"));
        assert!(!is_singular("$.items[?@.id == 1]"));
        assert!(!is_singular("$.items[0:2]"));
    }

    #[test]
    fn credentials_are_guessed() {
        let c = |from: &str| Capture::new(from).unwrap();
        assert!(c("$.token").is_secret("t"));
        assert!(c("$.data.access_token").is_secret("value"));
        assert!(c("$.x").is_secret("session"));
        assert!(c("cookie.theme").is_secret("theme"));
        assert!(c("header.X-Auth").is_secret("x"));
        assert!(!c("$.id").is_secret("user_id"));
        assert!(!c("header.Location").is_secret("location"));
        assert!(!c("$.author").is_secret("author"));
        assert!(c("$.auth").is_secret("auth_code"));
        let mut forced = c("$.token");
        forced.secret = Some(false);
        assert!(!forced.is_secret("token"));
    }

    #[test]
    fn numbers_compare_by_value() {
        assert!(json_eq(&serde_json::json!(1), &serde_json::json!(1.0)));
        assert!(!json_eq(&serde_json::json!("1"), &serde_json::json!(1)));
    }

    #[test]
    fn cuts_long_values() {
        let long = "x".repeat(200);
        assert_eq!(cut(&long).chars().count(), MAX_ACTUAL_CHARS + 1);
    }
}
