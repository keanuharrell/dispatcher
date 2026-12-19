//! The Quarry workspace: a directory, usually in git.
//!
//! ```text
//! quarry.toml                 id, name, [defaults]
//! connections/<name>.toml     engine, host, port, database, user, path, tags
//! queries/**/*.sql            saved queries
//! ```
//!
//! Connection files never hold passwords: those live in the secret store,
//! under the workspace id and the connection name ([`password_key`]).

use std::fs;
use std::path::{Component, Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use windlass_core::secrets::SecretKey;

/// The workspace manifest's file name.
pub const MANIFEST_FILE: &str = "quarry.toml";
/// Where connection files live, relative to the root.
pub const CONNECTIONS_DIR: &str = "connections";
/// Where saved queries live, relative to the root.
pub const QUERIES_DIR: &str = "queries";
/// The secret-key "environment" every connection password is stored under.
pub const PASSWORD_SCOPE: &str = "connections";

/// Rows returned by `query.run` unless the input asks for another limit.
pub const DEFAULT_ROW_LIMIT: u32 = 500;
/// The largest row limit an input may ask for.
pub const MAX_ROW_LIMIT: u32 = 10_000;
/// How long a statement may run unless the input says otherwise.
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// Errors reading or writing a workspace.
#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("no {MANIFEST_FILE} in {0} or any parent directory")]
    NotFound(PathBuf),
    #[error("{MANIFEST_FILE} already exists in {0}")]
    Exists(PathBuf),
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot write {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path} is not valid: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("no connection named {0:?}")]
    NoConnection(String),
    #[error("no saved query named {0:?}")]
    NoQuery(String),
    #[error("a connection named {0:?} already exists; edit connections/{0}.toml by hand")]
    ConnectionExists(String),
    #[error("a saved query named {0:?} already exists; pass overwrite to replace it")]
    QueryExists(String),
    #[error("invalid name {0:?}: use letters, digits, `-`, `_` and `/` (queries only)")]
    InvalidName(String),
    #[error("the workspace {0:?} is not an absolute path")]
    NotAbsolute(PathBuf),
    #[error(
        "no workspace given: pass `workspace`, the absolute path of the directory holding \
         {MANIFEST_FILE} (the CLI and `quarry mcp` send the one around their current directory)"
    )]
    NoneGiven,
}

/// `quarry.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Manifest {
    /// Stable id; keys the workspace's passwords in the secret store.
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub defaults: Defaults,
}

/// `[defaults]` of `quarry.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Defaults {
    #[serde(default = "default_row_limit")]
    pub row_limit: u32,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            row_limit: DEFAULT_ROW_LIMIT,
            timeout_ms: DEFAULT_TIMEOUT_MS,
        }
    }
}

fn default_row_limit() -> u32 {
    DEFAULT_ROW_LIMIT
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

/// A database engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    Sqlite,
    Postgres,
}

impl Engine {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
        }
    }
}

/// `connections/<name>.toml`. The name is the file stem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConnectionFile {
    pub engine: Engine,
    /// Postgres: server host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Postgres: server port (default 5432).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Postgres: database name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Postgres: user name. For connections agents use, a read-only
    /// database role is recommended (crate README, "Safety, in layers"):
    /// what the database refuses, no approval can let through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// SQLite: the database file, relative to the workspace root (or
    /// absolute); `:memory:` for a throwaway database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Postgres: `disable`, `prefer` (default), `require`, `verify-ca`,
    /// `verify-full`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sslmode: Option<String>,
    /// Free-form labels. `prod` makes every agent call on this connection
    /// ask first.
    #[serde(default)]
    pub tags: Vec<String>,
}

/// A connection with its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    pub name: String,
    pub file: ConnectionFile,
}

impl Connection {
    /// Whether the connection carries `tag` (case-insensitive).
    pub fn has_tag(&self, tag: &str) -> bool {
        self.file.tags.iter().any(|t| t.eq_ignore_ascii_case(tag))
    }

    pub fn is_prod(&self) -> bool {
        self.has_tag("prod") || self.has_tag("production")
    }
}

/// An open workspace: its root and manifest. Everything else is read from
/// disk when needed, so edits made by hand or by git apply at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    root: PathBuf,
    manifest: Manifest,
}

impl Workspace {
    /// Opens the workspace whose `quarry.toml` is in `root`.
    pub fn open(root: &Path) -> Result<Self, WorkspaceError> {
        let path = root.join(MANIFEST_FILE);
        if !path.is_file() {
            return Err(WorkspaceError::NotFound(root.to_path_buf()));
        }
        let manifest: Manifest = read_toml(&path)?;
        Ok(Self {
            root: root.to_path_buf(),
            manifest,
        })
    }

    /// Opens the workspace containing `start` (walking up).
    pub fn find(start: &Path) -> Result<Self, WorkspaceError> {
        find_root(start)
            .ok_or_else(|| WorkspaceError::NotFound(start.to_path_buf()))
            .and_then(|root| Self::open(&root))
    }

    /// Creates a workspace in `root` (which may exist, without a manifest).
    pub fn init(root: &Path, name: Option<&str>) -> Result<Self, WorkspaceError> {
        let manifest_path = root.join(MANIFEST_FILE);
        if manifest_path.exists() {
            return Err(WorkspaceError::Exists(root.to_path_buf()));
        }
        let name = name.map(str::to_owned).unwrap_or_else(|| {
            root.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "quarry".to_owned())
        });
        for dir in [
            root.to_path_buf(),
            root.join(CONNECTIONS_DIR),
            root.join(QUERIES_DIR),
        ] {
            fs::create_dir_all(&dir).map_err(|source| WorkspaceError::Write {
                path: dir.clone(),
                source,
            })?;
        }
        let manifest = Manifest {
            id: uuid::Uuid::new_v4().simple().to_string(),
            name,
            defaults: Defaults::default(),
        };
        let text = format!(
            "# Quarry workspace. Connections live in connections/, saved queries in queries/.\n\
             # Passwords are never stored here: `quarry connection password <name>`.\n\
             id = {}\nname = {}\n\n[defaults]\nrow_limit = {}\ntimeout_ms = {}\n",
            toml_string(&manifest.id),
            toml_string(&manifest.name),
            manifest.defaults.row_limit,
            manifest.defaults.timeout_ms
        );
        fs::write(&manifest_path, text).map_err(|source| WorkspaceError::Write {
            path: manifest_path.clone(),
            source,
        })?;
        Ok(Self {
            root: root.to_path_buf(),
            manifest,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Every connection, sorted by name. A file that doesn't parse is an
    /// error: silently skipping it could hide a `prod` tag.
    pub fn connections(&self) -> Result<Vec<Connection>, WorkspaceError> {
        let dir = self.root.join(CONNECTIONS_DIR);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => return Err(WorkspaceError::Read { path: dir, source }),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| WorkspaceError::Read {
                path: dir.clone(),
                source,
            })?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            out.push(Connection {
                name: name.to_owned(),
                file: read_toml(&path)?,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// The connection called `name`.
    pub fn connection(&self, name: &str) -> Result<Connection, WorkspaceError> {
        check_name(name, false)?;
        let path = self.root.join(CONNECTIONS_DIR).join(format!("{name}.toml"));
        if !path.is_file() {
            return Err(WorkspaceError::NoConnection(name.to_owned()));
        }
        Ok(Connection {
            name: name.to_owned(),
            file: read_toml(&path)?,
        })
    }

    /// Writes `connections/<name>.toml` (new connections; the CLI's `init`
    /// and tests use it).
    pub fn write_connection(
        &self,
        name: &str,
        file: &ConnectionFile,
    ) -> Result<PathBuf, WorkspaceError> {
        check_name(name, false)?;
        let dir = self.root.join(CONNECTIONS_DIR);
        fs::create_dir_all(&dir).map_err(|source| WorkspaceError::Write {
            path: dir.clone(),
            source,
        })?;
        let path = dir.join(format!("{name}.toml"));
        let text = toml::to_string(file).map_err(|e| WorkspaceError::Parse {
            path: path.clone(),
            message: e.to_string(),
        })?;
        fs::write(&path, text).map_err(|source| WorkspaceError::Write {
            path: path.clone(),
            source,
        })?;
        Ok(path)
    }

    /// Creates `connections/<name>.toml`; fails if it exists. A
    /// connection file never holds a password.
    pub fn add_connection(
        &self,
        name: &str,
        file: &ConnectionFile,
    ) -> Result<PathBuf, WorkspaceError> {
        check_name(name, false)?;
        let dir = self.root.join(CONNECTIONS_DIR);
        let path = dir.join(format!("{name}.toml"));
        let text = toml::to_string(file).map_err(|e| WorkspaceError::Parse {
            path: path.clone(),
            message: e.to_string(),
        })?;
        let text =
            format!("# Never put a password here: `quarry connection password {name}`.\n{text}");
        write_new(&dir, &path, &text, || {
            WorkspaceError::ConnectionExists(name.to_owned())
        })?;
        Ok(path)
    }

    /// Writes `queries/<name>.sql` (subfolders allowed). Without
    /// `overwrite`, an existing query is an error.
    pub fn save_query(
        &self,
        name: &str,
        sql: &str,
        overwrite: bool,
    ) -> Result<PathBuf, WorkspaceError> {
        let name = name.strip_suffix(".sql").unwrap_or(name);
        check_name(name, true)?;
        let path = self.root.join(QUERIES_DIR).join(format!("{name}.sql"));
        let dir = path.parent().unwrap_or(&self.root).to_path_buf();
        let mut text = sql.trim_end().to_owned();
        text.push('\n');
        if overwrite {
            fs::create_dir_all(&dir).map_err(|source| WorkspaceError::Write {
                path: dir.clone(),
                source,
            })?;
            fs::write(&path, text).map_err(|source| WorkspaceError::Write {
                path: path.clone(),
                source,
            })?;
        } else {
            write_new(&dir, &path, &text, || {
                WorkspaceError::QueryExists(name.to_owned())
            })?;
        }
        Ok(path)
    }

    /// Every saved query under `queries/` (or under `queries/<folder>/`),
    /// sorted by name.
    pub fn saved_queries(&self, folder: Option<&str>) -> Result<Vec<SavedQuery>, WorkspaceError> {
        let queries = self.root.join(QUERIES_DIR);
        let start = match folder {
            Some(folder) => {
                let folder = folder.trim_end_matches('/');
                check_name(folder, true)?;
                queries.join(folder)
            }
            None => queries.clone(),
        };
        let mut out = Vec::new();
        let mut dirs = vec![start];
        while let Some(dir) = dirs.pop() {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(source) => return Err(WorkspaceError::Read { path: dir, source }),
            };
            for entry in entries {
                let entry = entry.map_err(|source| WorkspaceError::Read {
                    path: dir.clone(),
                    source,
                })?;
                let path = entry.path();
                let hidden = entry.file_name().to_string_lossy().starts_with('.');
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                // Symlinks are skipped: saved queries stay inside queries/.
                if hidden || kind.is_symlink() {
                    continue;
                }
                if kind.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("sql") {
                    continue;
                }
                let Ok(rel) = path.strip_prefix(&queries) else {
                    continue;
                };
                let Some(rel) = rel.to_str() else {
                    continue;
                };
                let rel = rel.replace('\\', "/");
                let Some(name) = rel.strip_suffix(".sql") else {
                    continue;
                };
                if check_name(name, true).is_err() {
                    continue;
                }
                let text = fs::read_to_string(&path).map_err(|source| WorkspaceError::Read {
                    path: path.clone(),
                    source,
                })?;
                out.push(SavedQuery {
                    name: name.to_owned(),
                    path: format!("{QUERIES_DIR}/{rel}"),
                    description: description(&text),
                });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// The text of the saved query `name` (`queries/<name>.sql`; the
    /// `.sql` suffix is optional). Names can't leave `queries/`.
    pub fn saved_query(&self, name: &str) -> Result<String, WorkspaceError> {
        let name = name.strip_suffix(".sql").unwrap_or(name);
        check_name(name, true)?;
        let path = self.root.join(QUERIES_DIR).join(format!("{name}.sql"));
        if !path.is_file() {
            return Err(WorkspaceError::NoQuery(name.to_owned()));
        }
        fs::read_to_string(&path).map_err(|source| WorkspaceError::Read { path, source })
    }

    /// The saved query name of `path`, if it is a `.sql` file inside
    /// `queries/`.
    pub fn query_name_of(&self, path: &Path) -> Option<String> {
        let queries = fs::canonicalize(self.root.join(QUERIES_DIR)).ok()?;
        let path = fs::canonicalize(path).ok()?;
        let rel = path.strip_prefix(&queries).ok()?;
        let text = rel.to_str()?.replace('\\', "/");
        text.strip_suffix(".sql").map(str::to_owned)
    }

    /// The secret-store key of a connection's password.
    pub fn password_key(&self, connection: &str) -> SecretKey {
        SecretKey::new(self.manifest.id.clone(), PASSWORD_SCOPE, connection)
    }

    /// A SQLite connection's database path, resolved against the root.
    pub fn sqlite_path(&self, connection: &Connection) -> Option<PathBuf> {
        let path = connection.file.path.as_deref()?;
        if path == ":memory:" {
            return Some(PathBuf::from(path));
        }
        let path = Path::new(path);
        Some(if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        })
    }
}

/// A saved query, as `query.list` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SavedQuery {
    /// The name `query.run` takes (`reports/top`).
    pub name: String,
    /// The file, relative to the workspace root.
    pub path: String,
    /// The leading `--` comment lines, joined; absent if there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The leading `--` comment block of a saved query.
fn description(sql: &str) -> Option<String> {
    let lines: Vec<&str> = sql
        .lines()
        .map(str::trim)
        .take_while(|l| l.starts_with("--"))
        .map(|l| l.trim_start_matches('-').trim())
        .filter(|l| !l.is_empty())
        .collect();
    (!lines.is_empty()).then(|| lines.join(" "))
}

/// Creates `path` (and `dir`) with `text`, failing with `exists()` if the
/// file is already there. `create_new` makes the check and the write one
/// step.
fn write_new(
    dir: &Path,
    path: &Path,
    text: &str,
    exists: impl FnOnce() -> WorkspaceError,
) -> Result<(), WorkspaceError> {
    use std::io::Write;
    fs::create_dir_all(dir).map_err(|source| WorkspaceError::Write {
        path: dir.to_path_buf(),
        source,
    })?;
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(exists()),
        Err(source) => {
            return Err(WorkspaceError::Write {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    file.write_all(text.as_bytes())
        .map_err(|source| WorkspaceError::Write {
            path: path.to_path_buf(),
            source,
        })
}

/// The directory holding `quarry.toml`, from `start` upward.
pub fn find_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|dir| dir.join(MANIFEST_FILE).is_file())
        .map(Path::to_path_buf)
}

/// Names are plain: no `..`, no absolute paths, no hidden files.
fn check_name(name: &str, allow_slash: bool) -> Result<(), WorkspaceError> {
    let bad = || WorkspaceError::InvalidName(name.to_owned());
    if name.is_empty() || name.starts_with('/') || name.ends_with('/') {
        return Err(bad());
    }
    let ok_chars = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || (allow_slash && c == '/'));
    if !ok_chars {
        return Err(bad());
    }
    if Path::new(name)
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(bad());
    }
    Ok(())
}

fn read_toml<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, WorkspaceError> {
    let text = fs::read_to_string(path).map_err(|source| WorkspaceError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str(&text).map_err(|e| WorkspaceError::Parse {
        path: path.to_path_buf(),
        message: e.to_string(),
    })
}

fn toml_string(s: &str) -> String {
    toml::Value::String(s.to_owned()).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_open_and_connections() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::init(dir.path(), Some("demo")).unwrap();
        assert!(matches!(
            Workspace::init(dir.path(), None),
            Err(WorkspaceError::Exists(_))
        ));
        ws.write_connection(
            "local",
            &ConnectionFile {
                engine: Engine::Sqlite,
                host: None,
                port: None,
                database: None,
                user: None,
                path: Some("app.db".into()),
                sslmode: None,
                tags: vec!["dev".into()],
            },
        )
        .unwrap();
        let sub = dir.path().join("queries");
        let again = Workspace::find(&sub).unwrap();
        assert_eq!(again.manifest(), ws.manifest());
        let conns = again.connections().unwrap();
        assert_eq!(conns.len(), 1);
        assert_eq!(conns[0].name, "local");
        assert!(!conns[0].is_prod());
        assert_eq!(
            again.sqlite_path(&conns[0]).unwrap(),
            dir.path().join("app.db")
        );
    }

    #[test]
    fn add_connection_and_save_queries() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::init(dir.path(), None).unwrap();
        let file = ConnectionFile {
            engine: Engine::Postgres,
            host: Some("db".into()),
            port: None,
            database: Some("app".into()),
            user: Some("ro".into()),
            path: None,
            sslmode: None,
            tags: vec!["prod".into()],
        };
        ws.add_connection("app", &file).unwrap();
        assert_eq!(ws.connection("app").unwrap().file, file);
        assert!(matches!(
            ws.add_connection("app", &file),
            Err(WorkspaceError::ConnectionExists(_))
        ));
        assert!(matches!(
            ws.add_connection("../app", &file),
            Err(WorkspaceError::InvalidName(_))
        ));

        ws.save_query("reports/top", "-- Top users\n-- by score\nSELECT 1", false)
            .unwrap();
        ws.save_query("a", "SELECT 2;", false).unwrap();
        assert!(matches!(
            ws.save_query("a.sql", "SELECT 3", false),
            Err(WorkspaceError::QueryExists(_))
        ));
        ws.save_query("a", "SELECT 3", true).unwrap();
        assert_eq!(ws.saved_query("a").unwrap(), "SELECT 3\n");
        fs::write(dir.path().join("queries/notes.txt"), "x").unwrap();
        let all = ws.saved_queries(None).unwrap();
        assert_eq!(
            all,
            vec![
                SavedQuery {
                    name: "a".into(),
                    path: "queries/a.sql".into(),
                    description: None
                },
                SavedQuery {
                    name: "reports/top".into(),
                    path: "queries/reports/top.sql".into(),
                    description: Some("Top users by score".into())
                },
            ]
        );
        assert_eq!(ws.saved_queries(Some("reports")).unwrap().len(), 1);
        assert!(ws.saved_queries(Some("missing")).unwrap().is_empty());
        assert!(matches!(
            ws.saved_queries(Some("../x")),
            Err(WorkspaceError::InvalidName(_))
        ));
    }

    #[test]
    fn saved_queries_stay_inside_queries() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::init(dir.path(), None).unwrap();
        fs::create_dir_all(dir.path().join("queries/reports")).unwrap();
        fs::write(dir.path().join("queries/reports/top.sql"), "SELECT 1").unwrap();
        assert_eq!(ws.saved_query("reports/top").unwrap(), "SELECT 1");
        assert_eq!(ws.saved_query("reports/top.sql").unwrap(), "SELECT 1");
        assert!(matches!(
            ws.saved_query("../quarry"),
            Err(WorkspaceError::InvalidName(_))
        ));
        assert!(matches!(
            ws.connection("../x"),
            Err(WorkspaceError::InvalidName(_))
        ));
        assert_eq!(
            ws.query_name_of(&dir.path().join("queries/reports/top.sql")),
            Some("reports/top".to_owned())
        );
    }
}
