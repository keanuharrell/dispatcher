//! Policy files: the kernel's ([`windlass_core::policy`]) parsing and
//! editing (comments and order survive), for Dispatcher's [`PolicyRule`].

use std::path::Path;

use super::rule::PolicyRule;

pub use windlass_core::policy::{PolicyFileError, PolicySettings, parse_duration};

/// A parsed, validated `policy.toml` or `dispatcher.policy.toml`.
pub type PolicyFile = windlass_core::policy::PolicyFile<PolicyRule>;

/// Validates `rules` in order: each rule, then unique ids.
pub fn compile_all(
    rules: Vec<PolicyRule>,
    source: super::RuleSource,
) -> Result<Vec<super::CompiledRule>, PolicyFileError> {
    windlass_core::policy::compile_all(rules, source)
}

/// Adds `rule` to the file at `path` (created if missing), first or last
/// among its rules. Validates the whole result before writing; returns the
/// rule as stored (with its id).
pub fn add_rule(path: &Path, rule: PolicyRule, first: bool) -> Result<PolicyRule, PolicyFileError> {
    windlass_core::policy::add_rule(path, rule, first)
}

/// Removes the rule with `id` (its `id`, or its default `rule-<n>`) from
/// the file at `path`. Returns the removed rule.
pub fn remove_rule(path: &Path, id: &str) -> Result<PolicyRule, PolicyFileError> {
    windlass_core::policy::remove_rule(path, id)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::policy::rule::{OneOrMany, RuleDecision, RuleSource};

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
        let ids: Vec<&str> = f.rules.iter().map(|r| r.id()).collect();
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
