//! Statement classification: what a piece of SQL would do, decided before
//! it runs, so the approval policy can tell a read from a write.
//!
//! Each statement is parsed with `sqlparser` in the connection's dialect and
//! sorted into a [`StatementKind`]. A script with several statements gets
//! the most dangerous kind among them, and SQL that doesn't parse is
//! [`StatementKind::Unknown`]. Classification is the first line of defense;
//! reads also run in a read-only transaction ([`crate::engine`]), which
//! catches what the parser misjudges.
//!
//! ## Functions with side effects
//!
//! A `SELECT` can still do things: `SELECT pg_terminate_backend(42)` ends
//! another session, and a read-only transaction doesn't stop it. Every
//! function call in a statement (in expressions and in `FROM`) is checked
//! against [`DANGEROUS_FUNCTIONS`], a short list of built-in functions known
//! to act on the server, its files or other sessions; a statement that calls
//! one is [`StatementKind::Unknown`], so agents are asked every time, and
//! the names are reported in [`Classification::functions`].
//!
//! The list can't cover functions defined in the user's own schemas (any
//! of which may write), nor extensions it doesn't name. For those, the
//! defense is the read-only transaction plus the approval policy, and for
//! agents, a connection that logs in as a read-only database role (see
//! the crate README).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::ops::ControlFlow;

use sqlparser::ast::{Expr, ObjectName, SetExpr, Statement, TableFactor, Visit, Visitor};
use sqlparser::dialect::{Dialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Location, Token, Tokenizer};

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
    /// Functions with side effects the script calls (lowercase, as
    /// written); any makes it `unknown`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub functions: Vec<String>,
}

/// Built-in functions that act on the server, its files, other sessions or
/// sequences even inside a read-only transaction, or that run SQL the
/// classifier can't see. Matched on the unqualified, lowercased name, so
/// `pg_catalog.set_config` counts too. Entries ending in `*` are prefixes.
///
/// Postgres: sessions and the server (`pg_terminate_backend`,
/// `pg_cancel_backend`, `pg_reload_conf`, ...), settings (`set_config`),
/// files (`pg_read_file`, `pg_ls_dir`, `lo_import`, `lo_export`, adminpack's
/// `pg_file_*`), other databases (`dblink*`), sequences (`nextval`,
/// `setval`), advisory locks, notifications, replication slots, statistics
/// resets and SQL in strings (`query_to_xml`). SQLite: `load_extension` and
/// the CLI's file functions.
pub const DANGEROUS_FUNCTIONS: &[&str] = &[
    // Postgres: other sessions and the server.
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_log_backend_memory_contexts",
    "pg_promote",
    "pg_switch_wal",
    "pg_create_restore_point",
    "pg_backup_start",
    "pg_backup_stop",
    "pg_wal_replay_pause",
    "pg_wal_replay_resume",
    "pg_import_system_collations",
    "pg_stat_reset*",
    "pg_stat_statements_reset",
    // Settings.
    "set_config",
    // Files.
    "pg_read_file",
    "pg_read_binary_file",
    "pg_stat_file",
    "pg_ls_*",
    "pg_file_*",
    "lo_*",
    "loread",
    "lowrite",
    // Other databases.
    "dblink*",
    // Sequences: `nextval` advances one, `setval` sets it.
    "nextval",
    "setval",
    // Locks and notifications.
    "pg_advisory_*",
    "pg_try_advisory_*",
    "pg_notify",
    // Replication.
    "pg_create_logical_replication_slot",
    "pg_create_physical_replication_slot",
    "pg_drop_replication_slot",
    "pg_copy_logical_replication_slot",
    "pg_copy_physical_replication_slot",
    "pg_replication_slot_advance",
    "pg_logical_slot_get_*",
    "pg_logical_emit_message",
    "pg_replication_origin_*",
    // SQL in a string, which the classifier can't see.
    "query_to_xml",
    "query_to_xmlschema",
    "query_to_xml_and_xmlschema",
    "cursor_to_xml",
    // SQLite.
    "load_extension",
    "readfile",
    "writefile",
    "edit",
    "fts3_tokenizer",
];

/// Whether `name` (unqualified, any case) is in [`DANGEROUS_FUNCTIONS`].
pub fn is_dangerous_function(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    DANGEROUS_FUNCTIONS
        .iter()
        .any(|entry| match entry.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => name == *entry,
        })
}

/// The dangerous functions `statement` calls, in order, without repeats.
pub fn dangerous_functions(statement: &Statement) -> Vec<String> {
    struct Calls(Vec<String>);
    impl Calls {
        fn check(&mut self, name: &ObjectName) {
            // The last part: `pg_catalog.pg_read_file` is `pg_read_file`.
            let Some(last) = name.0.last() else {
                return;
            };
            let last = last.to_string();
            let last = last.trim_matches('"').to_ascii_lowercase();
            if is_dangerous_function(&last) && !self.0.contains(&last) {
                self.0.push(last);
            }
        }
    }
    impl Visitor for Calls {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if let Expr::Function(f) = expr {
                self.check(&f.name);
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            match factor {
                // `FROM dblink(...)`: a relation with arguments is a call.
                TableFactor::Table {
                    name,
                    args: Some(_),
                    ..
                }
                | TableFactor::Function { name, .. } => self.check(name),
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }
    let mut calls = Calls(Vec::new());
    let _ = statement.visit(&mut calls);
    calls.0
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
            functions: Vec::new(),
        },
        Ok(statements) => {
            let mut functions: Vec<String> = Vec::new();
            let kinds: Vec<StatementKind> = statements
                .iter()
                .map(|statement| {
                    let called = dangerous_functions(statement);
                    let kind = statement_kind(statement);
                    if called.is_empty() {
                        return kind;
                    }
                    for f in called {
                        if !functions.contains(&f) {
                            functions.push(f);
                        }
                    }
                    kind.max(StatementKind::Unknown)
                })
                .collect();
            Classification {
                kind: kinds
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(StatementKind::Unknown),
                statements: statements.len(),
                parse_error: None,
                kinds,
                functions,
            }
        }
        Err(e) => Classification {
            kind: StatementKind::Unknown,
            statements: 0,
            parse_error: Some(e),
            kinds: Vec::new(),
            functions: Vec::new(),
        },
    }
}

/// `sql` cut into its statements' texts, at the semicolons the tokenizer
/// sees between statements (not those in strings, quoted names or
/// comments). Pieces holding only whitespace and comments are dropped.
/// `None` if `sql` doesn't tokenize.
///
/// The engine uses it to run each statement of a read on its own, through
/// a cursor; it checks the count against [`parse`] first.
pub fn split_statements(engine: Engine, sql: &str) -> Option<Vec<&str>> {
    let dialect = dialect(engine);
    let tokens = Tokenizer::new(dialect.as_ref(), sql)
        .tokenize_with_location()
        .ok()?;
    let lines = line_starts(sql);
    let mut out = Vec::new();
    let mut start = 0;
    let mut has_code = false;
    for token in &tokens {
        match &token.token {
            Token::SemiColon => {
                let end = byte_offset(sql, &lines, token.span.start)?;
                if has_code {
                    out.push(sql.get(start..end)?.trim());
                }
                start = end + 1;
                has_code = false;
            }
            Token::Whitespace(_) | Token::EOF => {}
            _ => has_code = true,
        }
    }
    if has_code {
        out.push(sql.get(start..)?.trim());
    }
    Some(out)
}

/// The byte offset of each line's start.
pub(crate) fn line_starts(sql: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(sql.match_indices('\n').map(|(i, _)| i + 1))
        .collect()
}

/// The byte offset of a tokenizer location (1-based line, 1-based column
/// counted in characters).
pub(crate) fn byte_offset(sql: &str, lines: &[usize], at: Location) -> Option<usize> {
    let line_start = *lines.get(usize::try_from(at.line).ok()?.checked_sub(1)?)?;
    let column = usize::try_from(at.column).ok()?.checked_sub(1)?;
    let rest = sql.get(line_start..)?;
    match rest.char_indices().nth(column) {
        Some((i, _)) => Some(line_start + i),
        None => Some(sql.len()),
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
    fn side_effecting_functions_are_unknown() {
        for sql in [
            "SELECT pg_terminate_backend(42)",
            "SELECT pg_catalog.pg_cancel_backend(pid) FROM pg_stat_activity",
            "SELECT PG_RELOAD_CONF()",
            "SELECT set_config('search_path', 'x', false)",
            "SELECT lo_import('/etc/passwd')",
            "SELECT lo_export(1, '/tmp/x')",
            "SELECT pg_read_file('postgresql.conf')",
            "SELECT * FROM pg_ls_dir('.')",
            "SELECT * FROM dblink('dbname=x', 'DELETE FROM t') AS t(a int)",
            "SELECT nextval('s')",
            "SELECT setval('s', 1)",
            "SELECT pg_advisory_lock(1)",
            "SELECT pg_try_advisory_xact_lock(1)",
            "SELECT 1 WHERE pg_notify('c', 'x') IS NULL",
            "WITH x AS (SELECT pg_terminate_backend(1)) SELECT * FROM x",
            "SELECT (SELECT max(setval('s', 2)))",
            "SELECT query_to_xml('DELETE FROM t RETURNING *', true, false, '')",
            "SELECT \"pg_terminate_backend\"(1)",
        ] {
            let c = classify(Engine::Postgres, sql);
            assert_eq!(c.kind, StatementKind::Unknown, "{sql}");
            assert!(!c.functions.is_empty(), "{sql}");
        }
        let c = classify(
            Engine::Postgres,
            "SELECT 1; SELECT setval('s', 1), nextval('s')",
        );
        assert_eq!(c.kinds, vec![StatementKind::Read, StatementKind::Unknown]);
        assert_eq!(c.functions, vec!["setval", "nextval"]);
        assert_eq!(
            classify(Engine::Sqlite, "SELECT load_extension('x')").kind,
            StatementKind::Unknown
        );
        // Ordinary functions, and names that only start like a listed one.
        for sql in [
            "SELECT now(), lower('A'), count(*) FROM t",
            "SELECT currval('s'), lastval()",
            "SELECT * FROM generate_series(1, 3)",
            "SELECT nextval_report FROM t",
            "SELECT * FROM lo_table",
            "SELECT current_setting('search_path')",
        ] {
            let c = classify(Engine::Postgres, sql);
            assert_eq!(c.kind, StatementKind::Read, "{sql}");
            assert!(c.functions.is_empty(), "{sql}");
        }
        // A write that calls one stays at least unknown.
        assert_eq!(
            kind("INSERT INTO t VALUES (nextval('s'))"),
            StatementKind::Unknown
        );
    }

    #[test]
    fn splits_statements_at_real_semicolons() {
        let split = |sql| split_statements(Engine::Postgres, sql).unwrap();
        assert_eq!(split("SELECT 1"), vec!["SELECT 1"]);
        assert_eq!(split("SELECT 1;"), vec!["SELECT 1"]);
        assert_eq!(
            split("SELECT ';' AS a;\n  -- c;\n SELECT $$x;y$$ ; /* ; */ SELECT \"a;b\" FROM t"),
            vec![
                "SELECT ';' AS a",
                "-- c;\n SELECT $$x;y$$",
                "/* ; */ SELECT \"a;b\" FROM t"
            ]
        );
        assert_eq!(
            split("SELECT 'é';\nSELECT 'ü'"),
            vec!["SELECT 'é'", "SELECT 'ü'"]
        );
        assert_eq!(split(";; -- only a comment\n"), Vec::<&str>::new());
        assert!(split_statements(Engine::Postgres, "SELECT 'unterminated").is_none());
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
