//! Talking to databases through `sqlx`: connecting, running scripts with a
//! row limit and a timeout, explaining, describing the schema.
//!
//! One connection per call: Quarry's CLI is one-shot and the spike has no
//! daemon, so there is no pool yet.
//!
//! Reads run read-only as defense in depth, whatever the classifier said:
//! - Postgres: the session starts with `default_transaction_read_only=on`
//!   and the script runs inside `BEGIN READ ONLY`.
//! - SQLite: the file is opened read-only and `PRAGMA query_only = ON`.
//!
//! Row limits stop the server, not only the client:
//! - Postgres reads run each statement through a cursor inside the
//!   read-only transaction (`DECLARE ... NO SCROLL CURSOR FOR <statement>`,
//!   then `FETCH FORWARD <rows left + 1>`), so the server produces at most
//!   one row past the limit. Writes (`INSERT ... RETURNING`) and the rare
//!   read script the splitter can't cut fall back to reading the stream and
//!   closing the connection at the limit.
//! - SQLite steps statements on a worker thread that hands rows over a
//!   small bounded channel and stops when the stream is dropped; the
//!   progress handler (below) interrupts it too.
//!
//! Timeouts: Postgres gets `statement_timeout` on the session plus a
//! client-side deadline. SQLite has no server to time out, so a progress
//! handler interrupts the statement at the deadline, for `run`, `explain`
//! and `describe` alike.

use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::stream::BoxStream;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgRow, PgSslMode, PgValueFormat};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqliteRow};
use sqlx::{
    AssertSqlSafe, Column, ConnectOptions, Connection as _, Either, Executor, Row, SqlSafeStr,
    TypeInfo, ValueRef,
};
use windlass_core::secrets::Secret;

use crate::classify;
use crate::schema::{self, TableInfo};
use crate::workspace::{Connection, Engine, Workspace};

/// Errors talking to a database. Messages never contain the password: the
/// connect path scrubs it from driver errors.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("connection {connection:?} is misconfigured: {message}")]
    Config { connection: String, message: String },
    #[error("cannot connect to {connection:?}: {message}")]
    Connect { connection: String, message: String },
    #[error("{0}")]
    Database(String),
    #[error("the statement did not finish within {0} ms")]
    Timeout(u64),
}

/// Row limit and timeout for one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub row_limit: u32,
    pub timeout: Duration,
}

/// An open connection.
#[derive(Debug)]
pub enum Db {
    Sqlite(SqliteConnection),
    Postgres(PgConnection),
}

/// One result column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResultColumn {
    pub name: String,
    /// The engine's type name (`INT4`, `TEXT`, ...); may be empty for
    /// expressions in SQLite.
    pub data_type: String,
}

/// The rows of one statement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResultSet {
    pub columns: Vec<ResultColumn>,
    /// Row values in column order: numbers, strings, booleans, JSON or
    /// null. BLOBs become `"<N bytes>"`.
    pub rows: Vec<Vec<Value>>,
}

/// What a script returned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunOutput {
    /// One entry per statement that returned rows.
    pub result_sets: Vec<ResultSet>,
    /// Rows changed by every statement together.
    pub rows_affected: u64,
    /// Whether the row limit cut the results short.
    pub truncated: bool,
    /// Rows returned in all result sets.
    pub row_count: u64,
}

/// A query plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Plan {
    /// Postgres: the `EXPLAIN (FORMAT JSON)` document. SQLite: the
    /// `EXPLAIN QUERY PLAN` rows (`id`, `parent`, `detail`).
    pub plan: Value,
    /// The plan as text, indented.
    pub text: String,
}

/// Opens `connection`. `password` comes from the secret store.
pub async fn connect(
    workspace: &Workspace,
    connection: &Connection,
    password: Option<&Secret>,
    read_only: bool,
    limits: Limits,
) -> Result<Db, EngineError> {
    let name = connection.name.clone();
    let config = |message: &str| EngineError::Config {
        connection: name.clone(),
        message: message.to_owned(),
    };
    let fail = |e: sqlx::Error| EngineError::Connect {
        connection: name.clone(),
        message: scrub(&e.to_string(), password),
    };
    let timeout_ms = millis(limits.timeout);
    let connecting = async {
        match connection.file.engine {
            Engine::Sqlite => {
                let path = workspace
                    .sqlite_path(connection)
                    .ok_or_else(|| config("a SQLite connection needs `path`"))?;
                let options = if path.as_os_str() == ":memory:" {
                    SqliteConnectOptions::from_str("sqlite::memory:").map_err(fail)?
                } else {
                    SqliteConnectOptions::new()
                        .filename(&path)
                        .read_only(read_only)
                        .create_if_missing(!read_only)
                };
                let options = options.pragma("query_only", if read_only { "ON" } else { "OFF" });
                let conn = options.connect().await.map_err(fail)?;
                Ok(Db::Sqlite(conn))
            }
            Engine::Postgres => {
                let file = &connection.file;
                let mut options = PgConnectOptions::new_without_pgpass()
                    .application_name("quarry")
                    .options([("statement_timeout", timeout_ms.to_string())]);
                if read_only {
                    options = options.options([("default_transaction_read_only", "on")]);
                }
                if let Some(host) = &file.host {
                    options = options.host(host);
                }
                if let Some(port) = file.port {
                    options = options.port(port);
                }
                if let Some(db) = &file.database {
                    options = options.database(db);
                }
                if let Some(user) = &file.user {
                    options = options.username(user);
                }
                if let Some(password) = password {
                    options = options.password(password.expose());
                }
                if let Some(mode) = &file.sslmode {
                    let mode = PgSslMode::from_str(mode)
                        .map_err(|_| config(&format!("unknown sslmode {mode:?}")))?;
                    options = options.ssl_mode(mode);
                }
                let conn = options.connect().await.map_err(fail)?;
                Ok(Db::Postgres(conn))
            }
        }
    };
    tokio::time::timeout(limits.timeout, connecting)
        .await
        .map_err(|_| EngineError::Timeout(timeout_ms))?
}

impl Db {
    /// The server's version string.
    pub async fn server_version(&mut self) -> Result<String, EngineError> {
        match self {
            Self::Sqlite(conn) => sqlx::query_scalar::<_, String>("SELECT sqlite_version()")
                .fetch_one(&mut *conn)
                .await
                .map_err(db_error),
            Self::Postgres(conn) => sqlx::query_scalar::<_, String>("SELECT version()")
                .fetch_one(&mut *conn)
                .await
                .map_err(db_error),
        }
    }

    /// Runs `sql` (one or more statements). With `read_only`, Postgres
    /// runs it inside `BEGIN READ ONLY` ... `ROLLBACK`, each query through
    /// a cursor that fetches no more than the row limit (plus one, to
    /// report `truncated`).
    pub async fn run(
        &mut self,
        sql: &str,
        read_only: bool,
        limits: Limits,
    ) -> Result<RunOutput, EngineError> {
        let started = Instant::now();
        let interrupt = self.arm_interrupt(limits.timeout).await?;
        let work = async {
            match self {
                Self::Sqlite(conn) => {
                    let stream =
                        sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).fetch_many(&mut *conn);
                    let mut out =
                        collect(stream, limits.row_limit, sqlite_row, |r| r.rows_affected())
                            .await?;
                    if read_only && out.result_sets.is_empty() {
                        out.result_sets = empty_result(conn.prepare(sql_str(sql)).await.ok());
                    }
                    Ok(out)
                }
                Self::Postgres(conn) => {
                    if read_only && let Some(pieces) = pg_read_pieces(sql) {
                        return pg_read(conn, &pieces, limits.row_limit).await;
                    }
                    if read_only {
                        conn.execute("BEGIN READ ONLY").await.map_err(db_error)?;
                    }
                    let stream =
                        sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).fetch_many(&mut *conn);
                    let mut out =
                        collect(stream, limits.row_limit, pg_row, |r| r.rows_affected()).await?;
                    if out.truncated {
                        // The stream was dropped mid-result: the connection
                        // is unusable, and closing it rolls back.
                        return Ok(out);
                    }
                    if read_only {
                        conn.execute("ROLLBACK").await.map_err(db_error)?;
                        if out.result_sets.is_empty() {
                            out.result_sets = empty_result(conn.prepare(sql_str(sql)).await.ok());
                        }
                    }
                    Ok(out)
                }
            }
        };
        let result = tokio::time::timeout(limits.timeout, work).await;
        drop(interrupt);
        deadline_result(result, started, limits)
    }

    /// Describes the schema (`schema.describe`) within the timeout.
    pub async fn describe(
        &mut self,
        filter: &schema::Filter,
        limits: Limits,
    ) -> Result<Vec<TableInfo>, EngineError> {
        let started = Instant::now();
        let interrupt = self.arm_interrupt(limits.timeout).await?;
        let result = tokio::time::timeout(limits.timeout, schema::describe(self, filter)).await;
        drop(interrupt);
        deadline_result(result, started, limits)
    }

    /// SQLite runs statements on a worker thread that dropping the future
    /// doesn't stop: a progress handler interrupts it at the deadline or
    /// once the returned guard is dropped. Postgres needs none (the
    /// session's `statement_timeout`).
    async fn arm_interrupt(&mut self, timeout: Duration) -> Result<Option<Interrupt>, EngineError> {
        match self {
            Self::Sqlite(conn) => arm_sqlite_interrupt(conn, timeout).await.map(Some),
            Self::Postgres(_) => Ok(None),
        }
    }

    /// The plan of one statement (already validated and re-serialized by
    /// the caller). Never executes it.
    pub async fn explain(&mut self, statement: &str, limits: Limits) -> Result<Plan, EngineError> {
        let started = Instant::now();
        let interrupt = self.arm_interrupt(limits.timeout).await?;
        let work = async {
            match self {
                Self::Sqlite(conn) => {
                    let rows = sqlite_plan_rows(conn, statement).await?;
                    Ok(sqlite_plan(&rows))
                }
                Self::Postgres(conn) => {
                    conn.execute("BEGIN READ ONLY").await.map_err(db_error)?;
                    let json: Value = sqlx::query_scalar::<_, sqlx::types::Json<Value>>(sql_str(
                        &format!("EXPLAIN (FORMAT JSON) {statement}"),
                    ))
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(db_error)?
                    .0;
                    let lines: Vec<String> =
                        sqlx::query_scalar(sql_str(&format!("EXPLAIN {statement}")))
                            .fetch_all(&mut *conn)
                            .await
                            .map_err(db_error)?;
                    conn.execute("ROLLBACK").await.map_err(db_error)?;
                    Ok(Plan {
                        plan: json,
                        text: lines.join("\n"),
                    })
                }
            }
        };
        let result = tokio::time::timeout(limits.timeout, work).await;
        drop(interrupt);
        deadline_result(result, started, limits)
    }

    /// Closes the connection, ignoring errors (it may be mid-result).
    pub async fn close(self) {
        match self {
            Self::Sqlite(conn) => {
                let _ = conn.close().await;
            }
            Self::Postgres(conn) => {
                let _ = conn.close().await;
            }
        }
    }
}

/// Sets when the run's future is dropped (timeout or cancellation), which
/// stops SQLite at its next progress check.
struct Interrupt(Arc<AtomicBool>);

impl Drop for Interrupt {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// The result of work run under `limits.timeout`: the client-side deadline
/// or SQLite's interrupt at the deadline are [`EngineError::Timeout`].
fn deadline_result<T>(
    result: Result<Result<T, EngineError>, tokio::time::error::Elapsed>,
    started: Instant,
    limits: Limits,
) -> Result<T, EngineError> {
    let timeout_ms = millis(limits.timeout);
    match result {
        Err(_) => Err(EngineError::Timeout(timeout_ms)),
        // SQLite's progress handler stopped it at the deadline.
        Ok(Err(EngineError::Database(m)))
            if m.contains("interrupted") && started.elapsed() >= limits.timeout =>
        {
            Err(EngineError::Timeout(timeout_ms))
        }
        Ok(result) => result,
    }
}

/// Installs the SQLite progress handler (see [`Db::arm_interrupt`]).
async fn arm_sqlite_interrupt(
    conn: &mut SqliteConnection,
    timeout: Duration,
) -> Result<Interrupt, EngineError> {
    let stop = Arc::new(AtomicBool::new(false));
    let deadline = Instant::now() + timeout;
    let flag = Arc::clone(&stop);
    conn.lock_handle()
        .await
        .map_err(db_error)?
        .set_progress_handler(1_000, move || {
            !flag.load(Ordering::Relaxed) && Instant::now() < deadline
        });
    Ok(Interrupt(stop))
}

/// One statement of a Postgres read script: its text, and whether it is a
/// query a cursor can run (`SELECT`, `VALUES`, `TABLE`, `WITH ... SELECT`).
struct Piece<'a> {
    text: &'a str,
    cursor: bool,
}

/// `sql` cut into statements, each checked to parse as exactly one; `None`
/// if the cut disagrees with the parser (the caller then runs the script
/// whole).
fn pg_read_pieces(sql: &str) -> Option<Vec<Piece<'_>>> {
    let texts = classify::split_statements(Engine::Postgres, sql)?;
    if texts.is_empty() {
        return None;
    }
    texts
        .into_iter()
        .map(|text| {
            let parsed = classify::parse(Engine::Postgres, text).ok()?;
            let [statement] = parsed.as_slice() else {
                return None;
            };
            Some(Piece {
                text,
                cursor: matches!(statement, sqlparser::ast::Statement::Query(_)),
            })
        })
        .collect()
}

/// Runs a read script statement by statement in a read-only transaction,
/// queries through cursors, so the server stops at the row limit.
async fn pg_read(
    conn: &mut PgConnection,
    pieces: &[Piece<'_>],
    row_limit: u32,
) -> Result<RunOutput, EngineError> {
    conn.execute("BEGIN READ ONLY").await.map_err(db_error)?;
    let mut out = RunOutput {
        result_sets: Vec::new(),
        rows_affected: 0,
        truncated: false,
        row_count: 0,
    };
    for (i, piece) in pieces.iter().enumerate() {
        let left =
            u32::try_from(u64::from(row_limit).saturating_sub(out.row_count)).unwrap_or(u32::MAX);
        let part = if piece.cursor {
            let name = format!("quarry_cursor_{i}");
            conn.execute(sql_str(&format!(
                "DECLARE {name} NO SCROLL CURSOR FOR {}",
                piece.text
            )))
            .await
            .map_err(db_error)?;
            // One row past the limit tells `collect` to report truncation.
            let fetch = format!("FETCH FORWARD {} FROM {name}", u64::from(left) + 1);
            let stream = sqlx::raw_sql(AssertSqlSafe(fetch)).fetch_many(&mut *conn);
            let part = collect(stream, left, pg_row, |_| 0).await?;
            if !part.truncated {
                conn.execute(sql_str(&format!("CLOSE {name}")))
                    .await
                    .map_err(db_error)?;
            }
            part
        } else {
            // `SHOW`, `EXPLAIN`: small results, read from the stream.
            let stream = sqlx::raw_sql(AssertSqlSafe(piece.text.to_owned())).fetch_many(&mut *conn);
            collect(stream, left, pg_row, |_| 0).await?
        };
        out.row_count += part.row_count;
        out.result_sets.extend(part.result_sets);
        if part.truncated {
            // The rest of the script doesn't run; closing the connection
            // rolls the transaction back.
            out.truncated = true;
            return Ok(out);
        }
    }
    conn.execute("ROLLBACK").await.map_err(db_error)?;
    if out.result_sets.is_empty()
        && let [piece] = pieces
    {
        out.result_sets = empty_result(conn.prepare(sql_str(piece.text)).await.ok());
    }
    Ok(out)
}

async fn sqlite_plan_rows(
    conn: &mut SqliteConnection,
    statement: &str,
) -> Result<Vec<(i64, i64, String)>, EngineError> {
    let rows = sqlx::raw_sql(AssertSqlSafe(format!("EXPLAIN QUERY PLAN {statement}")))
        .fetch_all(&mut *conn)
        .await
        .map_err(db_error)?;
    rows.iter()
        .map(|row| {
            Ok((
                row.try_get::<i64, _>(0).map_err(db_error)?,
                row.try_get::<i64, _>(1).map_err(db_error)?,
                row.try_get::<String, _>(3).map_err(db_error)?,
            ))
        })
        .collect()
}

fn sqlite_plan(rows: &[(i64, i64, String)]) -> Plan {
    let plan = rows
        .iter()
        .map(|(id, parent, detail)| serde_json::json!({ "id": id, "parent": parent, "detail": detail }))
        .collect();
    // Indent each row under its parent.
    let mut depth: std::collections::HashMap<i64, usize> = std::collections::HashMap::new();
    let mut text = String::from("QUERY PLAN");
    for (id, parent, detail) in rows {
        let d = depth.get(parent).map_or(0, |d| d + 1);
        depth.insert(*id, d);
        text.push('\n');
        text.push_str(&"   ".repeat(d));
        text.push_str("`--");
        text.push_str(detail);
    }
    Plan {
        plan: Value::Array(plan),
        text,
    }
}

fn sql_str(sql: &str) -> sqlx::SqlStr {
    AssertSqlSafe(sql.to_owned()).into_sql_str()
}

/// The columns of a statement that returned no rows, from its prepared form.
fn empty_result<S: sqlx::Statement>(statement: Option<S>) -> Vec<ResultSet> {
    let Some(statement) = statement else {
        return Vec::new();
    };
    let columns: Vec<ResultColumn> = statement
        .columns()
        .iter()
        .map(|c| ResultColumn {
            name: c.name().to_owned(),
            data_type: c.type_info().name().to_owned(),
        })
        .collect();
    if columns.is_empty() {
        Vec::new()
    } else {
        vec![ResultSet {
            columns,
            rows: Vec::new(),
        }]
    }
}

/// Drains a `fetch_many` stream into result sets, stopping after
/// `row_limit` rows.
async fn collect<R: Row, Q>(
    mut stream: BoxStream<'_, Result<Either<Q, R>, sqlx::Error>>,
    row_limit: u32,
    convert: fn(&R) -> Vec<Value>,
    affected: fn(&Q) -> u64,
) -> Result<RunOutput, EngineError> {
    let mut out = RunOutput {
        result_sets: Vec::new(),
        rows_affected: 0,
        truncated: false,
        row_count: 0,
    };
    // Rows of the current statement, until its `QueryResult` arrives.
    let mut current: Option<ResultSet> = None;
    while let Some(item) = stream.next().await {
        match item.map_err(db_error)? {
            Either::Left(result) => {
                out.rows_affected += affected(&result);
                if let Some(set) = current.take() {
                    out.result_sets.push(set);
                }
            }
            Either::Right(row) => {
                if out.row_count >= u64::from(row_limit) {
                    out.truncated = true;
                    break;
                }
                let set = current.get_or_insert_with(|| ResultSet {
                    columns: row
                        .columns()
                        .iter()
                        .map(|c| ResultColumn {
                            name: c.name().to_owned(),
                            data_type: c.type_info().name().to_owned(),
                        })
                        .collect(),
                    rows: Vec::new(),
                });
                set.rows.push(convert(&row));
                out.row_count += 1;
            }
        }
    }
    if let Some(set) = current.take() {
        out.result_sets.push(set);
    }
    Ok(out)
}

fn sqlite_row(row: &SqliteRow) -> Vec<Value> {
    (0..row.len())
        .map(|i| {
            let Ok(raw) = row.try_get_raw(i) else {
                return Value::Null;
            };
            if raw.is_null() {
                return Value::Null;
            }
            let storage = raw.type_info().name().to_owned();
            match storage.as_str() {
                "INTEGER" | "BOOLEAN" => row
                    .try_get_unchecked::<i64, _>(i)
                    .map_or(Value::Null, Value::from),
                "REAL" => row
                    .try_get_unchecked::<f64, _>(i)
                    .map_or(Value::Null, float),
                "BLOB" => row
                    .try_get_unchecked::<Vec<u8>, _>(i)
                    .map_or(Value::Null, |b| {
                        Value::String(format!("<{} bytes>", b.len()))
                    }),
                _ => row
                    .try_get_unchecked::<String, _>(i)
                    .map_or(Value::Null, Value::String),
            }
        })
        .collect()
}

fn pg_row(row: &PgRow) -> Vec<Value> {
    (0..row.len())
        .map(|i| {
            let Ok(raw) = row.try_get_raw(i) else {
                return Value::Null;
            };
            if raw.is_null() {
                return Value::Null;
            }
            if raw.format() != PgValueFormat::Text {
                return Value::String("<binary>".to_owned());
            }
            let Ok(text) = raw.as_str() else {
                return Value::Null;
            };
            let ty = row.columns()[i].type_info().name().to_owned();
            match ty.as_str() {
                "BOOL" => Value::Bool(text == "t"),
                "INT2" | "INT4" | "INT8" | "OID" => text
                    .parse::<i64>()
                    .map_or_else(|_| Value::String(text.to_owned()), Value::from),
                "FLOAT4" | "FLOAT8" => text
                    .parse::<f64>()
                    .map_or_else(|_| Value::String(text.to_owned()), float),
                "JSON" | "JSONB" => {
                    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
                }
                // NUMERIC stays a string: JSON numbers would lose precision.
                _ => Value::String(text.to_owned()),
            }
        })
        .collect()
}

fn float(f: f64) -> Value {
    Number::from_f64(f).map_or_else(|| Value::String(f.to_string()), Value::Number)
}

fn db_error(e: sqlx::Error) -> EngineError {
    match e {
        sqlx::Error::Database(db) => EngineError::Database(db.message().to_owned()),
        other => EngineError::Database(other.to_string()),
    }
}

/// Removes the password from a driver message, in case a driver echoes a
/// connection string back.
fn scrub(message: &str, password: Option<&Secret>) -> String {
    match password {
        Some(p) if !p.expose().is_empty() => message.replace(p.expose(), "••••"),
        _ => message.to_owned(),
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Milliseconds since `start`.
pub fn elapsed_ms(start: Instant) -> u64 {
    millis(start.elapsed())
}
