//! Quarry's audit log: the kernel's [`FileAudit`] (JSON Lines, rotation at
//! 10 MB keeping three files), with SQL literals masked.
//!
//! Inputs are masked with [`Quarry::redact_input`] (the kernel's key rules:
//! `secret.*` inputs entirely). The `sql` of `query.run`, `query.explain`
//! and `query.save` (and of the call `policy.test` explains) also has its
//! string and number literals replaced by `?` ([`mask_sql_literals`]), so `ALTER ROLE app PASSWORD 'secret'` is
//! logged as `ALTER ROLE app PASSWORD ?`. Approvals still show the SQL as
//! written: the user must see what they approve.

use std::io;
use std::path::PathBuf;

use serde_json::Value;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::classify::{byte_offset, line_starts};
use windlass_core::Product;
use windlass_core::file_audit::FileAudit;

use crate::product::Quarry;

/// The actions whose `sql` input is masked in the log (`policy.test`: the
/// `sql` of the call it explains).
pub const SQL_ACTIONS: &[&str] = &["query.run", "query.explain", "query.save", "policy.test"];

/// What replaces each literal.
pub const MASK: &str = "?";

/// The audit log at `path`: every caller's invocations, inputs masked
/// (see the [module docs](self)). Writes happen on a background thread:
/// call [`FileAudit::flush`] before the process exits.
pub fn file_audit(path: impl Into<PathBuf>) -> io::Result<FileAudit> {
    let mut builder = FileAudit::builder(path)
        .redact(Quarry::redact_input)
        .thread_name("quarry-audit");
    for &action in SQL_ACTIONS {
        builder = builder.redact_action(action, move |input| mask_sql_input(action, input));
    }
    builder.open()
}

/// `input` of `action` as the log writes it: the kernel's masking, then
/// the literals of its `sql`.
pub fn mask_sql_input(action: &str, input: &Value) -> Value {
    let mut input = Quarry::redact_input(action, input);
    // `policy.test` carries the call it explains under `input`.
    let nested = action == "policy.test";
    let holder = if nested {
        input.get_mut("input")
    } else {
        Some(&mut input)
    };
    if let Some(sql) = holder.and_then(|h| h.get_mut("sql"))
        && let Some(text) = sql.as_str()
    {
        *sql = Value::String(mask_sql_literals(text));
    }
    input
}

/// `sql` with every string and number literal replaced by `?`, comments
/// and the rest kept as written. SQL that doesn't tokenize is cut at its
/// first quote, backtick or dollar sign, so nothing after it is logged.
pub fn mask_sql_literals(sql: &str) -> String {
    let unparsed = || {
        let end = sql.find(['\'', '"', '$', '`']).unwrap_or(sql.len());
        format!("{}{MASK} (masked: the SQL doesn't tokenize)", &sql[..end])
    };
    let Ok(tokens) = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location() else {
        return unparsed();
    };
    let lines = line_starts(sql);
    let mut out = String::with_capacity(sql.len());
    let mut copied = 0;
    for token in tokens.iter().filter(|t| is_literal(&t.token)) {
        let (Some(start), Some(end)) = (
            byte_offset(sql, &lines, token.span.start),
            byte_offset(sql, &lines, token.span.end),
        ) else {
            return unparsed();
        };
        let Some(before) = sql.get(copied..start) else {
            return unparsed();
        };
        out.push_str(before);
        out.push_str(MASK);
        copied = end;
    }
    out.push_str(sql.get(copied..).unwrap_or_default());
    out
}

fn is_literal(token: &Token) -> bool {
    matches!(
        token,
        Token::Number(..)
            | Token::SingleQuotedString(_)
            | Token::DoubleQuotedString(_)
            | Token::TripleSingleQuotedString(_)
            | Token::TripleDoubleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::SingleQuotedByteStringLiteral(_)
            | Token::DoubleQuotedByteStringLiteral(_)
            | Token::TripleSingleQuotedByteStringLiteral(_)
            | Token::TripleDoubleQuotedByteStringLiteral(_)
            | Token::SingleQuotedRawStringLiteral(_)
            | Token::DoubleQuotedRawStringLiteral(_)
            | Token::TripleSingleQuotedRawStringLiteral(_)
            | Token::TripleDoubleQuotedRawStringLiteral(_)
            | Token::NationalStringLiteral(_)
            | Token::QuoteDelimitedStringLiteral(_)
            | Token::NationalQuoteDelimitedStringLiteral(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::HexStringLiteral(_)
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::json;
    use windlass_core::action::{AuditOutcome, AuditRecord, AuditSink, Caller};

    use super::*;

    #[test]
    fn literals_are_masked_and_the_rest_is_kept() {
        for (sql, masked) in [
            (
                "ALTER ROLE app PASSWORD 'hunter2'",
                "ALTER ROLE app PASSWORD ?",
            ),
            (
                "SELECT * FROM \"Users\" WHERE email = 'ada@example.com' AND id > 42",
                "SELECT * FROM \"Users\" WHERE email = ? AND id > ?",
            ),
            (
                "INSERT INTO t (a, b)\nVALUES (E'it''s', 3.14), ($$x$$, X'ff');",
                "INSERT INTO t (a, b)\nVALUES (?, ?), (?, ?);",
            ),
            (
                "UPDATE t SET a = $1 -- keep\nWHERE b = 'it''s'",
                "UPDATE t SET a = $1 -- keep\nWHERE b = ?",
            ),
            ("SELECT 1", "SELECT ?"),
            (
                "SELECT 'é\nx', 'ü' AS «a» FROM t",
                "SELECT ?, ? AS «a» FROM t",
            ),
        ] {
            assert_eq!(mask_sql_literals(sql), masked, "{sql}");
        }
    }

    #[test]
    fn sql_that_does_not_tokenize_is_cut_at_its_first_quote() {
        let masked = mask_sql_literals("ALTER ROLE app PASSWORD 'hunter2");
        assert!(!masked.contains("hunter2"), "{masked}");
        assert!(masked.starts_with("ALTER ROLE app PASSWORD ?"), "{masked}");
    }

    #[test]
    fn the_log_masks_sql_literals_and_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/audit.jsonl");
        let audit = file_audit(&path).unwrap();
        let caller = Caller::Cli {
            client: "test".into(),
        };
        let record = |action: &str, input: Value| AuditRecord {
            ts: 1,
            caller: caller.clone(),
            action: action.into(),
            input,
            outcome: AuditOutcome::Completed,
            duration_ms: 1,
            effect: None,
            invocation_id: None,
        };
        audit.record(&record(
            "query.run",
            json!({ "connection": "app", "sql": "ALTER ROLE app PASSWORD 'hunter2'" }),
        ));
        audit.record(&record(
            "query.save",
            json!({ "name": "x", "sql": "SELECT 'hunter3'" }),
        ));
        audit.record(&record(
            "secret.set",
            json!({ "connection": "app", "value": "hunter4" }),
        ));
        audit.record(&record(
            "connection.add",
            json!({ "name": "pg", "host": "db" }),
        ));
        audit.flush();
        let text = std::fs::read_to_string(&path).unwrap();
        for secret in ["hunter2", "hunter3", "hunter4"] {
            assert!(!text.contains(secret), "{text}");
        }
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["input"]["sql"], "ALTER ROLE app PASSWORD ?");
        assert_eq!(lines[0]["input"]["connection"], "app");
        assert_eq!(
            lines[3]["input"]["host"], "db",
            "other actions are as written"
        );
    }
}
