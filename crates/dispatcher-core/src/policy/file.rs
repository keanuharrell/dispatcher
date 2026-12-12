//! Policy files: parsing, and adding or removing a rule with `toml_edit` so
//! the user's comments and order survive.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};

use super::rule::{CompiledRule, OneOrMany, PolicyRule, RuleError, RuleSource};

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
    #[error(
        "no rule with id {0:?} in the policy file (`dispatch approvals rules list` shows the ids)"
    )]
    NotFound(String),
    #[error("this policy has no file to edit")]
    NoFile,
}

/// `[approvals]` of the user's policy file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PolicySettings {
    /// How long a prompt waits for an answer (default 10 minutes).
    pub timeout: Option<Duration>,
    /// How long a prompt waits when no app window or `dispatch approvals
    /// watch` is connected (default 5 seconds).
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
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    approvals: Option<RawSettings>,
    #[serde(default, rename = "rule")]
    rules: Vec<PolicyRule>,
}

/// A parsed, validated policy file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PolicyFile {
    pub settings: PolicySettings,
    pub rules: Vec<CompiledRule>,
}

impl PolicyFile {
    /// Parses and validates `text`; its rules get `source`.
    pub fn parse(text: &str, source: RuleSource) -> Result<Self, PolicyFileError> {
        let raw: RawFile = toml::from_str(text)?;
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
pub fn compile_all(
    rules: Vec<PolicyRule>,
    source: RuleSource,
) -> Result<Vec<CompiledRule>, PolicyFileError> {
    let mut out: Vec<CompiledRule> = Vec::with_capacity(rules.len());
    for (i, rule) in rules.into_iter().enumerate() {
        let id = rule.id.clone();
        let compiled =
            CompiledRule::compile(rule, source, i + 1).map_err(|source| PolicyFileError::Rule {
                position: i + 1,
                id,
                source,
            })?;
        if out.iter().any(|r| r.id == compiled.id) {
            return Err(PolicyFileError::DuplicateId(compiled.id));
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
pub fn add_rule(
    path: &Path,
    mut rule: PolicyRule,
    first: bool,
) -> Result<PolicyRule, PolicyFileError> {
    let text = read_or_empty(path)?;
    let existing = PolicyFile::parse(&text, RuleSource::User)?;
    if rule.id.is_none() {
        rule.id = Some(unique_id(&suggest_id(&rule), &existing.rules));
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
    PolicyFile::parse(&new_text, RuleSource::User)?;
    write(path, &new_text)?;
    Ok(rule)
}

/// Removes the rule with `id` (its `id`, or its default `rule-<n>`) from
/// the file at `path`. Returns the removed rule.
pub fn remove_rule(path: &Path, id: &str) -> Result<PolicyRule, PolicyFileError> {
    let text = read_or_empty(path)?;
    let existing = PolicyFile::parse(&text, RuleSource::User)?;
    let Some(index) = existing.rules.iter().position(|r| r.id == id) else {
        return Err(PolicyFileError::NotFound(id.to_owned()));
    };
    let mut doc: DocumentMut = text.parse()?;
    if let Some(Item::ArrayOfTables(a)) = doc.get_mut("rule") {
        a.remove(index);
        if a.is_empty() {
            doc.remove("rule");
        }
    }
    let new_text = doc.to_string();
    PolicyFile::parse(&new_text, RuleSource::User)?;
    write(path, &new_text)?;
    Ok(existing.rules[index].rule.clone())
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

fn rule_table(rule: &PolicyRule) -> Table {
    let mut t = Table::new();
    if let Some(id) = &rule.id {
        t["id"] = value(id.as_str());
    }
    if let Some(note) = &rule.note {
        t["note"] = value(note.as_str());
    }
    if rule.caller != "*" {
        t["caller"] = value(rule.caller.as_str());
    }
    if rule.action != "*" {
        t["action"] = value(rule.action.as_str());
    }
    if let Some(effect) = rule.effect {
        let s = serde_json::to_value(effect)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        t["effect"] = value(s);
    }
    for (key, list) in [
        ("host", &rule.host),
        ("env", &rule.env),
        ("method", &rule.method),
    ] {
        match list {
            None => {}
            Some(OneOrMany::One(s)) => t[key] = value(s.as_str()),
            Some(OneOrMany::Many(v)) => {
                let mut a = Array::new();
                for s in v {
                    a.push(s.as_str());
                }
                t[key] = value(a);
            }
        }
    }
    t["decision"] = value(rule.decision.as_str());
    if !rule.allow_session {
        t["allow_session"] = value(false);
    }
    t
}

/// `allow-api-example-com`, `ask-prod`, `deny-request-delete`.
fn suggest_id(rule: &PolicyRule) -> String {
    let subject = [&rule.host, &rule.env]
        .into_iter()
        .flatten()
        .map(|l| l.list().first().copied().unwrap_or_default().to_owned())
        .next()
        .or_else(|| (rule.action != "*").then(|| rule.action.clone()))
        .or_else(|| (rule.caller != "*").then(|| rule.caller.clone()))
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
    format!("{}-{slug}", rule.decision.as_str())
}

fn unique_id(base: &str, rules: &[CompiledRule]) -> String {
    let taken = |id: &str| rules.iter().any(|r| r.id == id);
    if !taken(base) {
        return base.to_owned();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|id| !taken(id))
        .unwrap_or_else(|| base.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::rule::RuleDecision;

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

    #[test]
    fn settings_and_errors() {
        let f = PolicyFile::parse(
            "[approvals]\ntimeout = \"2m\"\nno_responder_timeout = 3\n",
            RuleSource::User,
        )
        .unwrap();
        assert_eq!(f.settings.timeout, Some(Duration::from_secs(120)));
        assert_eq!(
            f.settings.no_responder_timeout,
            Some(Duration::from_secs(3))
        );
        assert!(matches!(
            PolicyFile::parse("[approvals]\ntimeout = \"later\"\n", RuleSource::User),
            Err(PolicyFileError::Duration { key: "timeout", .. })
        ));
        assert!(matches!(
            PolicyFile::parse(
                "[[rule]]\nid = \"a\"\ndecision = \"allow\"\n[[rule]]\nid = \"a\"\ndecision = \"ask\"\n",
                RuleSource::User
            ),
            Err(PolicyFileError::DuplicateId(_))
        ));
        assert!(matches!(
            PolicyFile::parse(
                "[[rule]]\nhost = \"localhost:3000\"\ndecision = \"allow\"\n",
                RuleSource::User
            ),
            Err(PolicyFileError::Rule { position: 1, .. })
        ));
    }

    #[test]
    fn add_and_remove_keep_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("policy.toml");
        let mut rule = PolicyRule::new(RuleDecision::Allow);
        rule.host = Some(OneOrMany::One("api.example.com".into()));
        let added = add_rule(&path, rule.clone(), false).unwrap();
        assert_eq!(added.id.as_deref(), Some("allow-api-example-com"));
        // Same conditions again: a fresh id.
        assert_eq!(
            add_rule(&path, rule, false).unwrap().id.as_deref(),
            Some("allow-api-example-com-2")
        );

        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("# My rules.\n{text}")).unwrap();
        let mut first = PolicyRule::new(RuleDecision::Deny);
        first.id = Some("no-prod".into());
        first.env = Some(OneOrMany::Many(vec!["prod".into(), "production".into()]));
        add_rule(&path, first, true).unwrap();
        let f = PolicyFile::load(&path, RuleSource::User).unwrap();
        let ids: Vec<&str> = f.rules.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "no-prod",
                "allow-api-example-com",
                "allow-api-example-com-2"
            ]
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# My rules."), "{text}");
        assert!(text.contains("env = [\"prod\", \"production\"]"), "{text}");

        remove_rule(&path, "allow-api-example-com").unwrap();
        assert!(matches!(
            remove_rule(&path, "nope"),
            Err(PolicyFileError::NotFound(_))
        ));
        let f = PolicyFile::load(&path, RuleSource::User).unwrap();
        assert_eq!(f.rules.len(), 2);
        // Invalid rules are refused before anything is written.
        let mut bad = PolicyRule::new(RuleDecision::Allow);
        bad.host = Some(OneOrMany::One("a b".into()));
        assert!(add_rule(&path, bad, false).is_err());
        assert_eq!(
            PolicyFile::load(&path, RuleSource::User)
                .unwrap()
                .rules
                .len(),
            2
        );
    }
}
