//! Policy files: parsing, and adding or removing a rule with `toml_edit` so
//! the user's comments and order survive.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};

use super::rule::{CompiledRule, Rule, RuleDecision, RuleError, RuleSource};

/// Errors from reading or changing a policy file.
#[derive(Debug, thiserror::Error)]
pub enum PolicyFileError {
    #[error("cannot read the policy file {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot write the policy file {}: {source}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid policy file: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid policy file: {0}")]
    Edit(#[from] toml_edit::TomlError),
    #[error("rule {position}{}: {source}", id.as_deref().map(|i| format!(" ({i})")).unwrap_or_default())]
    Rule {
        /// 1-based.
        position: usize,
        id: Option<String>,
        #[source]
        source: RuleError,
    },
    #[error("two rules have the id {0:?}; ids must be unique")]
    DuplicateId(String),
    #[error("[approvals] {key} = {value:?}: expected a duration such as \"30s\", \"5m\" or \"1h\"")]
    Duration { key: &'static str, value: String },
    #[error("{0}")]
    NotFound(RuleNotFound),
    #[error("this policy has no file to edit")]
    NoFile,
}

/// No rule has the id that was asked for ([`PolicyFileError::NotFound`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleNotFound {
    /// The id asked for.
    pub id: String,
    /// How to see the ids ([`Rule::LIST_HINT`]).
    pub hint: &'static str,
}

impl fmt::Display for RuleNotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "no rule with id {:?} in the policy file{}",
            self.id, self.hint
        )
    }
}

/// `[approvals]` of the user's policy file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PolicySettings {
    /// How long a prompt waits for an answer (default 10 minutes).
    pub timeout: Option<Duration>,
    /// How long a prompt waits when nobody can answer approvals (no app
    /// window, no approvals console; default 5 seconds).
    pub no_responder_timeout: Option<Duration>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum DurationValue {
    Seconds(u64),
    Text(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSettings {
    #[serde(default)]
    timeout: Option<DurationValue>,
    #[serde(default)]
    no_responder_timeout: Option<DurationValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "R: Rule"))]
struct RawFile<R> {
    #[serde(default)]
    approvals: Option<RawSettings>,
    #[serde(default = "Vec::new", rename = "rule")]
    rules: Vec<R>,
}

/// A parsed, validated policy file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyFile<R: Rule> {
    pub settings: PolicySettings,
    pub rules: Vec<CompiledRule<R>>,
}

impl<R: Rule> Default for PolicyFile<R> {
    fn default() -> Self {
        Self {
            settings: PolicySettings::default(),
            rules: Vec::new(),
        }
    }
}

impl<R: Rule> PolicyFile<R> {
    /// Parses and validates `text`; its rules get `source`.
    pub fn parse(text: &str, source: RuleSource) -> Result<Self, PolicyFileError> {
        let raw: RawFile<R> = toml::from_str(text)?;
        let settings = match raw.approvals {
            None => PolicySettings::default(),
            Some(s) => PolicySettings {
                timeout: s.timeout.map(|d| duration("timeout", d)).transpose()?,
                no_responder_timeout: s
                    .no_responder_timeout
                    .map(|d| duration("no_responder_timeout", d))
                    .transpose()?,
            },
        };
        Ok(Self {
            settings,
            rules: compile_all(raw.rules, source)?,
        })
    }

    /// Reads `path`; a missing file is an empty policy.
    pub fn load(path: &Path, source: RuleSource) -> Result<Self, PolicyFileError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text, source),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source_err) => Err(PolicyFileError::Io {
                path: path.to_owned(),
                source: source_err,
            }),
        }
    }
}

/// Validates `rules` in order: each rule, then unique ids.
pub fn compile_all<R: Rule>(
    rules: Vec<R>,
    source: RuleSource,
) -> Result<Vec<CompiledRule<R>>, PolicyFileError> {
    let mut out: Vec<CompiledRule<R>> = Vec::with_capacity(rules.len());
    for (i, rule) in rules.into_iter().enumerate() {
        let id = rule.head().id.map(str::to_owned);
        let compiled =
            CompiledRule::compile(rule, source, i + 1).map_err(|source| PolicyFileError::Rule {
                position: i + 1,
                id,
                source,
            })?;
        if out.iter().any(|r| r.id() == compiled.id()) {
            return Err(PolicyFileError::DuplicateId(compiled.id().to_owned()));
        }
        out.push(compiled);
    }
    Ok(out)
}

fn duration(key: &'static str, v: DurationValue) -> Result<Duration, PolicyFileError> {
    match v {
        DurationValue::Seconds(s) => Ok(Duration::from_secs(s)),
        DurationValue::Text(t) => {
            parse_duration(&t).ok_or(PolicyFileError::Duration { key, value: t })
        }
    }
}

/// `500ms`, `30s`, `5m`, `1h`, or a number of seconds.
pub fn parse_duration(text: &str) -> Option<Duration> {
    let t = text.trim();
    let split = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: u64 = num.parse().ok()?;
    match unit.trim() {
        "" | "s" => Some(Duration::from_secs(n)),
        "ms" => Some(Duration::from_millis(n)),
        "m" => Some(Duration::from_secs(n.checked_mul(60)?)),
        "h" => Some(Duration::from_secs(n.checked_mul(3600)?)),
        _ => None,
    }
}

/// Adds `rule` to the file at `path` (created if missing), first or last
/// among its rules. Validates the whole result before writing; returns the
/// rule as stored (with its id).
pub fn add_rule<R: Rule>(path: &Path, mut rule: R, first: bool) -> Result<R, PolicyFileError> {
    let text = read_or_empty(path)?;
    let existing = PolicyFile::<R>::parse(&text, RuleSource::User)?;
    if rule.head().id.is_none() {
        rule.set_id(Some(unique_id(&suggest_id(&rule), &existing.rules)));
    }
    let mut doc: DocumentMut = text.parse()?;
    let mut table = rule_table(&rule);
    if !text.trim().is_empty() {
        table.decor_mut().set_prefix("\n");
    }
    let mut tables: Vec<Table> = match doc.remove("rule") {
        Some(Item::ArrayOfTables(a)) => a.into_iter().collect(),
        Some(_) | None => Vec::new(),
    };
    if first {
        tables.insert(0, table);
    } else {
        tables.push(table);
    }
    let mut array = ArrayOfTables::new();
    for t in tables {
        array.push(t);
    }
    doc.insert("rule", Item::ArrayOfTables(array));
    let new_text = doc.to_string();
    PolicyFile::<R>::parse(&new_text, RuleSource::User)?;
    write(path, &new_text)?;
    Ok(rule)
}

/// Removes the rule with `id` (its `id`, or its default `rule-<n>`) from
/// the file at `path`. Returns the removed rule.
pub fn remove_rule<R: Rule>(path: &Path, id: &str) -> Result<R, PolicyFileError> {
    let text = read_or_empty(path)?;
    let existing = PolicyFile::<R>::parse(&text, RuleSource::User)?;
    let Some(index) = existing.rules.iter().position(|r| r.id() == id) else {
        return Err(PolicyFileError::NotFound(RuleNotFound {
            id: id.to_owned(),
            hint: R::LIST_HINT,
        }));
    };
    let mut doc: DocumentMut = text.parse()?;
    if let Some(Item::ArrayOfTables(a)) = doc.get_mut("rule") {
        a.remove(index);
        if a.is_empty() {
            doc.remove("rule");
        }
    }
    let new_text = doc.to_string();
    PolicyFile::<R>::parse(&new_text, RuleSource::User)?;
    write(path, &new_text)?;
    Ok(existing.rules[index].rule().clone())
}

fn read_or_empty(path: &Path) -> Result<String, PolicyFileError> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(source) => Err(PolicyFileError::Io {
            path: path.to_owned(),
            source,
        }),
    }
}

fn write(path: &Path, text: &str) -> Result<(), PolicyFileError> {
    let err = |source| PolicyFileError::Write {
        path: path.to_owned(),
        source,
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(err)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).map_err(err)?;
    std::fs::rename(&tmp, path).map_err(err)
}

fn rule_table<R: Rule>(rule: &R) -> Table {
    let head = rule.head();
    let mut t = Table::new();
    if let Some(id) = head.id {
        t["id"] = value(id);
    }
    if let Some(note) = head.note {
        t["note"] = value(note);
    }
    if head.caller != "*" {
        t["caller"] = value(head.caller);
    }
    if head.action != "*" {
        t["action"] = value(head.action);
    }
    if let Some(effect) = head.effect {
        t["effect"] = value(effect.as_str());
    }
    rule.write_conditions(&mut t);
    t["decision"] = value(head.decision.as_str());
    if !head.allow_session {
        t["allow_session"] = value(false);
    }
    t
}

/// The keys of a `[[rule]]` the kernel reads itself ([`RuleHead`](super::RuleHead)).
pub const KERNEL_KEYS: [&str; 7] = [
    "id",
    "note",
    "caller",
    "action",
    "effect",
    "decision",
    "allow_session",
];

/// [`Rule::write_conditions`]'s default: every key `rule` serializes to
/// that isn't one of [`KERNEL_KEYS`], in the order serde writes them.
pub(super) fn write_product_keys<R: Rule>(rule: &R, table: &mut Table) {
    // A rule type serializes to a table (it is a struct); anything else
    // has no keys to write.
    let Ok(toml::Value::Table(keys)) = toml::Value::try_from(rule) else {
        return;
    };
    for (key, v) in keys {
        if !KERNEL_KEYS.contains(&key.as_str()) {
            table[key.as_str()] = Item::Value(edit_value(v));
        }
    }
}

/// `v` as `toml_edit` writes a new value: `"a"`, `["a", "b"]`, `{ k = 1 }`.
fn edit_value(v: toml::Value) -> toml_edit::Value {
    match v {
        toml::Value::String(s) => s.into(),
        toml::Value::Integer(i) => i.into(),
        toml::Value::Float(f) => f.into(),
        toml::Value::Boolean(b) => b.into(),
        toml::Value::Datetime(d) => match d.to_string().parse::<toml_edit::Datetime>() {
            Ok(d) => d.into(),
            Err(_) => d.to_string().into(),
        },
        toml::Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(edit_value(item));
            }
            array.into()
        }
        toml::Value::Table(entries) => {
            let mut inline = toml_edit::InlineTable::new();
            for (k, item) in entries {
                inline.insert(&k, edit_value(item));
            }
            inline.into()
        }
    }
}

/// `allow-prod`, `ask-staging`, `deny-note-delete`.
fn suggest_id<R: Rule>(rule: &R) -> String {
    let head = rule.head();
    let subject = rule
        .id_subject()
        .or_else(|| (head.action != "*").then(|| head.action.to_owned()))
        .or_else(|| (head.caller != "*").then(|| head.caller.to_owned()))
        .unwrap_or_else(|| "all".to_owned());
    let slug: String = subject
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug
        .split('-')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug = if slug.is_empty() {
        "all".to_owned()
    } else {
        slug
    };
    format!("{}-{slug}", head.decision.as_str())
}

fn unique_id<R: Rule>(base: &str, rules: &[CompiledRule<R>]) -> String {
    let taken = |id: &str| rules.iter().any(|r| r.id() == id);
    if !taken(base) {
        return base.to_owned();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|id| !taken(id))
        .unwrap_or_else(|| base.to_owned())
}

/// A rule matching everything with `decision`, with an id and a note: the
/// stand-in for a workspace file that doesn't parse.
pub(super) fn catch_all<R: Rule>(id: &str, note: String, decision: RuleDecision) -> R {
    let mut rule = R::new(decision);
    rule.set_id(Some(id.to_owned()));
    rule.set_note(Some(note));
    rule
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("5m"), Some(Duration::from_secs(300)));
        assert_eq!(parse_duration("1h"), Some(Duration::from_secs(3600)));
        assert_eq!(parse_duration("250ms"), Some(Duration::from_millis(250)));
        assert_eq!(parse_duration("12"), Some(Duration::from_secs(12)));
        assert_eq!(parse_duration("soon"), None);
        assert_eq!(parse_duration("5 days"), None);
    }
}
