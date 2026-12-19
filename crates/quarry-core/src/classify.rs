//! Statement classification: what a piece of SQL would do, decided before
//! it runs, so the approval policy can tell a read from a write.
//!
//! Each statement is parsed with `sqlparser` in the connection's dialect and
//! sorted into a [`StatementKind`]. A script with several statements gets
//! the most dangerous kind among them, and SQL that doesn't parse is
//! [`StatementKind::Unknown`]. Classification is the first line of defense;
//! reads also run in a read-only transaction ([`crate::engine`]), which
//! catches what the parser misjudges.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlparser::ast::{SetExpr, Statement};
use sqlparser::dialect::{Dialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::Parser;

use crate::workspace::Engine;

/// What a statement does, from least to most dangerous. The order matters:
/// a script is as dangerous as its worst statement.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum StatementKind {
    /// Only reads data: `SELECT`, `SHOW`, `EXPLAIN` (without `ANALYZE`),
    /// a `PRAGMA` without a value.
    Read,
    /// Changes rows: `INSERT`, `UPDATE`, `DELETE`, `MERGE`, `COPY`,
    /// data-modifying CTEs, `SELECT ... FOR UPDATE`.
    Write,
    /// Changes the schema: `CREATE`, `ALTER`, `DROP`, `TRUNCATE`, ...
    Ddl,
    /// Anything else, or SQL that doesn't parse: transactions, `SET`,
    /// `GRANT`, `CALL`, `VACUUM`, ...
    Unknown,
}

impl StatementKind {
    /// `read`, `write`, `ddl`, `unknown`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Ddl => "ddl",
            Self::Unknown => "unknown",
        }
    }

    pub fn is_read(self) -> bool {
        self == Self::Read
    }
}

impl std::fmt::Display for StatementKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The classification of a whole script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Classification {
    /// The most dangerous kind among the statements.
    pub kind: StatementKind,
    /// How many statements the script holds (0 if it didn't parse).
    pub statements: usize,
    /// Why the script is `unknown`, when it didn't parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parse_error: Option<String>,
    /// Each statement's kind, in order.
    pub kinds: Vec<StatementKind>,
}

fn dialect(engine: Engine) -> Box<dyn Dialect> {
    match engine {
        Engine::Sqlite => Box::new(SQLiteDialect {}),
        Engine::Postgres => Box::new(PostgreSqlDialect {}),
    }
}

/// Parses `sql` in `engine`'s dialect.
pub fn parse(engine: Engine, sql: &str) -> Result<Vec<Statement>, String> {
    Parser::parse_sql(dialect(engine).as_ref(), sql).map_err(|e| e.to_string())
}

/// Classifies `sql` for `engine`.
pub fn classify(engine: Engine, sql: &str) -> Classification {
    match parse(engine, sql) {
        Ok(statements) if statements.is_empty() => Classification {
            kind: StatementKind::Unknown,
            statements: 0,
            parse_error: Some("no statement".to_owned()),
            kinds: Vec::new(),
        },
        Ok(statements) => {
            let kinds: Vec<StatementKind> = statements.iter().map(statement_kind).collect();
            Classification {
                kind: kinds
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(StatementKind::Unknown),
                statements: statements.len(),
                parse_error: None,
                kinds,
            }
        }
        Err(e) => Classification {
            kind: StatementKind::Unknown,
            statements: 0,
            parse_error: Some(e),
            kinds: Vec::new(),
        },
    }
}

/// The kind of one parsed statement.
pub fn statement_kind(statement: &Statement) -> StatementKind {
    match statement {
        Statement::Query(query) => query_kind(query),
        Statement::Explain {
            analyze, statement, ..
        } => {
            // `EXPLAIN ANALYZE` runs the statement.
            if *analyze {
                statement_kind(statement)
            } else {
                StatementKind::Read
            }
        }
        Statement::ExplainTable { .. }
        | Statement::ShowFunctions { .. }
        | Statement::ShowVariable { .. }
        | Statement::ShowStatus { .. }
        | Statement::ShowVariables { .. }
        | Statement::ShowCreate { .. }
        | Statement::ShowColumns { .. }
        | Statement::ShowCatalogs { .. }
        | Statement::ShowDatabases { .. }
        | Statement::ShowSchemas { .. }
        | Statement::ShowTables { .. }
        | Statement::ShowViews { .. }
        | Statement::ShowCollation { .. }
        | Statement::ShowCharset(_)
        | Statement::ShowObjects(_) => StatementKind::Read,
        // `PRAGMA x = y` and `PRAGMA x(y)` set something, except the
        // introspection pragmas that take a table or index name; a few
        // value-less pragmas do work (`PRAGMA optimize`).
        Statement::Pragma { name, value, is_eq } => {
            let name = name.to_string().to_ascii_lowercase();
            let name = name.rsplit('.').next().unwrap_or_default();
            let reads_with_arg = matches!(
                name,
                "table_info"
                    | "table_xinfo"
                    | "table_list"
                    | "index_list"
                    | "index_info"
                    | "index_xinfo"
                    | "foreign_key_list"
                    | "foreign_key_check"
                    | "integrity_check"
                    | "quick_check"
            );
            let works = matches!(
                name,
                "optimize" | "wal_checkpoint" | "shrink_memory" | "incremental_vacuum"
            );
            if *is_eq || (value.is_some() && !reads_with_arg) || works {
                StatementKind::Write
            } else {
                StatementKind::Read
            }
        }
        Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)
        | Statement::Merge(_)
        | Statement::Copy { .. }
        | Statement::LoadData { .. } => StatementKind::Write,
        other => {
            // DDL has dozens of variants that grow with every sqlparser
            // release; the statement's leading keyword is stable.
            let text = other.to_string();
            let first = text
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            match first.as_str() {
                "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "RENAME" | "COMMENT" => {
                    StatementKind::Ddl
                }
                _ => StatementKind::Unknown,
            }
        }
    }
}

fn query_kind(query: &sqlparser::ast::Query) -> StatementKind {
    let mut kind = StatementKind::Read;
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            kind = kind.max(query_kind(&cte.query));
        }
    }
    // Row locks (`FOR UPDATE`, `FOR SHARE`) are writes as far as the
    // database is concerned: a read-only transaction refuses them.
    if !query.locks.is_empty() {
        kind = kind.max(StatementKind::Write);
    }
    kind.max(set_expr_kind(&query.body))
}

fn set_expr_kind(body: &SetExpr) -> StatementKind {
    match body {
        // `SELECT ... INTO new_table` creates a table.
        SetExpr::Select(select) if select.into.is_some() => StatementKind::Ddl,
        SetExpr::Select(_) | SetExpr::Values(_) | SetExpr::Table(_) => StatementKind::Read,
        SetExpr::Query(query) => query_kind(query),
        SetExpr::SetOperation { left, right, .. } => set_expr_kind(left).max(set_expr_kind(right)),
        SetExpr::Insert(s) | SetExpr::Update(s) | SetExpr::Delete(s) | SetExpr::Merge(s) => {
            statement_kind(s).max(StatementKind::Write)
        }
        #[allow(unreachable_patterns)]
        _ => StatementKind::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(sql: &str) -> StatementKind {
        classify(Engine::Postgres, sql).kind
    }

    #[test]
    fn reads() {
        assert_eq!(kind("SELECT 1"), StatementKind::Read);
        assert_eq!(
            kind("SELECT a FROM t JOIN u ON t.id = u.t WHERE a > 1 ORDER BY a"),
            StatementKind::Read
        );
        assert_eq!(
            kind("WITH x AS (SELECT 1) SELECT * FROM x"),
            StatementKind::Read
        );
        assert_eq!(kind("SELECT 1 UNION SELECT 2"), StatementKind::Read);
        assert_eq!(kind("EXPLAIN SELECT 1"), StatementKind::Read);
        assert_eq!(kind("VALUES (1), (2)"), StatementKind::Read);
        assert_eq!(kind("SHOW search_path"), StatementKind::Read);
    }

    #[test]
    fn writes() {
        assert_eq!(kind("INSERT INTO t VALUES (1)"), StatementKind::Write);
        assert_eq!(kind("UPDATE t SET a = 1"), StatementKind::Write);
        assert_eq!(kind("DELETE FROM t"), StatementKind::Write);
        assert_eq!(
            kind("WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone"),
            StatementKind::Write
        );
        assert_eq!(kind("SELECT * FROM t FOR UPDATE"), StatementKind::Write);
        assert_eq!(
            kind("EXPLAIN ANALYZE DELETE FROM t"),
            StatementKind::Write,
            "EXPLAIN ANALYZE runs the statement"
        );
    }

    #[test]
    fn ddl() {
        assert_eq!(kind("CREATE TABLE t (a int)"), StatementKind::Ddl);
        assert_eq!(kind("DROP TABLE t"), StatementKind::Ddl);
        assert_eq!(kind("ALTER TABLE t ADD COLUMN b int"), StatementKind::Ddl);
        assert_eq!(kind("TRUNCATE t"), StatementKind::Ddl);
        assert_eq!(kind("CREATE INDEX i ON t (a)"), StatementKind::Ddl);
        assert_eq!(kind("SELECT * INTO copy FROM t"), StatementKind::Ddl);
    }

    #[test]
    fn unknown() {
        assert_eq!(kind("BEGIN"), StatementKind::Unknown);
        assert_eq!(kind("SET search_path = x"), StatementKind::Unknown);
        assert_eq!(kind("GRANT ALL ON t TO bob"), StatementKind::Unknown);
        assert_eq!(kind("this is not sql"), StatementKind::Unknown);
        assert_eq!(kind(""), StatementKind::Unknown);
        let c = classify(Engine::Postgres, "SELEC 1");
        assert!(c.parse_error.is_some());
    }

    #[test]
    fn scripts_take_the_worst_statement() {
        let c = classify(Engine::Postgres, "SELECT 1; DROP TABLE t; SELECT 2");
        assert_eq!(c.kind, StatementKind::Ddl);
        assert_eq!(c.statements, 3);
        assert_eq!(
            c.kinds,
            vec![StatementKind::Read, StatementKind::Ddl, StatementKind::Read]
        );
        assert_eq!(
            kind("SELECT 1; COMMIT"),
            StatementKind::Unknown,
            "a transaction statement makes the script unknown"
        );
    }

    #[test]
    fn sqlite_pragmas() {
        let k = |sql| classify(Engine::Sqlite, sql).kind;
        assert_eq!(k("PRAGMA table_info('t')"), StatementKind::Read);
        assert_eq!(k("PRAGMA user_version"), StatementKind::Read);
        assert_eq!(k("PRAGMA journal_mode = 'wal'"), StatementKind::Write);
        assert_eq!(k("PRAGMA journal_mode('wal')"), StatementKind::Write);
        assert_eq!(k("PRAGMA optimize"), StatementKind::Write);
        // sqlparser only takes strings and numbers as pragma values; what
        // it can't parse is unknown, which asks.
        assert_eq!(k("PRAGMA journal_mode = WAL"), StatementKind::Unknown);
        assert_eq!(k("SELECT * FROM t LIMIT 3"), StatementKind::Read);
    }
}
