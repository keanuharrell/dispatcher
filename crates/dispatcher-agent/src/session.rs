//! Agent sessions: one JSONL transcript per session.
//!
//! `<sessions dir>/<id>.jsonl`, one [`Record`] per line, appended as the run
//! goes (so a cancelled run keeps everything up to the cancel). The first
//! line is `meta`. `user`, `assistant` and `tool_results` records carry the
//! provider-native message(s) in `native` (replayed verbatim on the next
//! run) next to a normalized view for UIs.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::Usage;

/// Format version in the `meta` record.
pub const FORMAT_VERSION: u32 = 1;

/// A tool call as shown to users.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ViewToolCall {
    pub call_id: String,
    /// The action id (`workspace.list`), or the raw tool name if unknown.
    pub action: String,
    /// Redacted input.
    pub input: Value,
}

/// A tool result as shown to users.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ViewToolResult {
    pub call_id: String,
    pub action: String,
    pub ok: bool,
    pub summary: String,
}

/// One line of a transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    Meta {
        v: u32,
        id: String,
        created_ms: u64,
        /// `anthropic` or `openai_compat`; native messages are in its format.
        provider: String,
        title: String,
    },
    User {
        ts: u64,
        text: String,
        native: Value,
    },
    Assistant {
        ts: u64,
        /// `None` when the turn is not replayed (a refusal).
        native: Option<Value>,
        text: String,
        #[serde(default)]
        thinking: Vec<String>,
        #[serde(default)]
        tool_calls: Vec<ViewToolCall>,
        stop_reason: String,
        #[serde(default)]
        usage: Usage,
        #[serde(default)]
        model: Option<String>,
    },
    ToolResults {
        ts: u64,
        native: Vec<Value>,
        results: Vec<ViewToolResult>,
    },
    /// End of one `agent.run`.
    RunEnd {
        ts: u64,
        stop_reason: String,
        #[serde(default)]
        error: Option<String>,
    },
}

/// Errors reading or writing sessions.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("invalid session id {0:?}: use 1-64 letters, digits, '-' or '_'")]
    InvalidId(String),
    #[error("session {0} not found")]
    NotFound(String),
    #[error("session {id} belongs to provider {existing}, not {requested}")]
    ProviderMismatch {
        id: String,
        existing: String,
        requested: String,
    },
    #[error("session {id} is corrupt: {message}")]
    Corrupt { id: String, message: String },
    #[error("session storage: {0}")]
    Io(#[from] io::Error),
}

/// Unix milliseconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The sessions directory.
#[derive(Debug, Clone)]
pub struct SessionStore {
    dir: PathBuf,
}

impl SessionStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.jsonl"))
    }

    /// Loads session `id`, or creates it (with a fresh id when `None`).
    pub fn open_or_create(
        &self,
        id: Option<&str>,
        provider: &str,
        first_prompt: &str,
    ) -> Result<Session, SessionError> {
        if let Some(id) = id {
            if !valid_id(id) {
                return Err(SessionError::InvalidId(id.to_owned()));
            }
            if self.path(id).exists() {
                let session = self.load(id)?;
                if session.provider != provider {
                    return Err(SessionError::ProviderMismatch {
                        id: id.to_owned(),
                        existing: session.provider,
                        requested: provider.to_owned(),
                    });
                }
                return Ok(session);
            }
        }
        let id = id
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        fs::create_dir_all(&self.dir)?;
        let mut session = Session {
            id: id.clone(),
            path: self.path(&id),
            provider: provider.to_owned(),
            records: Vec::new(),
        };
        session.append(Record::Meta {
            v: FORMAT_VERSION,
            id,
            created_ms: now_ms(),
            provider: provider.to_owned(),
            title: title_of(first_prompt),
        })?;
        Ok(session)
    }

    /// Loads an existing session.
    pub fn load(&self, id: &str) -> Result<Session, SessionError> {
        if !valid_id(id) {
            return Err(SessionError::InvalidId(id.to_owned()));
        }
        let path = self.path(id);
        let file = match fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(SessionError::NotFound(id.to_owned()));
            }
            Err(e) => return Err(e.into()),
        };
        let mut records = Vec::new();
        for (n, line) in BufReader::new(file).lines().enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Record>(&line) {
                Ok(r) => records.push(r),
                // A torn last line (crash mid-write) is skipped.
                Err(e) => {
                    tracing::warn!(session = id, line = n + 1, error = %e, "skipping a bad transcript line")
                }
            }
        }
        let provider = match records.first() {
            Some(Record::Meta { provider, .. }) => provider.clone(),
            _ => {
                return Err(SessionError::Corrupt {
                    id: id.to_owned(),
                    message: "no meta record".into(),
                });
            }
        };
        Ok(Session {
            id: id.to_owned(),
            path,
            provider,
            records,
        })
    }

    /// Every session, most recently updated first.
    pub fn list(&self) -> Vec<SessionSummary> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<SessionSummary> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let id = name.strip_suffix(".jsonl")?.to_owned();
                self.load(&id).ok().map(|s| s.summary())
            })
            .collect();
        out.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
        out
    }
}

fn title_of(prompt: &str) -> String {
    let line = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= 80 {
        line
    } else {
        format!("{}…", line.chars().take(79).collect::<String>())
    }
}

/// A session listing entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionSummary {
    pub id: String,
    /// The first prompt, truncated.
    pub title: String,
    pub provider: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// Total token usage of every model call in the session.
    pub usage: Usage,
    /// Number of user prompts.
    pub turns: u32,
}

/// One transcript entry for UIs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ViewEntry {
    User {
        ts: u64,
        text: String,
    },
    Assistant {
        ts: u64,
        text: String,
        /// Progress updates written between tool calls.
        thinking: Vec<String>,
        tool_calls: Vec<ViewToolCall>,
        stop_reason: String,
        model: Option<String>,
    },
    ToolResult {
        ts: u64,
        call_id: String,
        action: String,
        ok: bool,
        summary: String,
    },
    RunEnd {
        ts: u64,
        stop_reason: String,
        error: Option<String>,
    },
}

/// The normalized transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionView {
    #[serde(flatten)]
    pub summary: SessionSummary,
    pub entries: Vec<ViewEntry>,
}

/// An open session.
#[derive(Debug)]
pub struct Session {
    id: String,
    path: PathBuf,
    provider: String,
    records: Vec<Record>,
}

impl Session {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn records(&self) -> &[Record] {
        &self.records
    }

    /// Appends `record` to the file (one line, flushed) and to memory.
    pub fn append(&mut self, record: Record) -> io::Result<()> {
        let mut line = serde_json::to_string(&record).map_err(io::Error::other)?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(line.as_bytes())?;
        file.flush()?;
        self.records.push(record);
        Ok(())
    }

    /// The provider-native history, oldest first.
    pub fn history(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for record in &self.records {
            match record {
                Record::User { native, .. } => out.push(native.clone()),
                Record::Assistant {
                    native: Some(native),
                    ..
                } => out.push(native.clone()),
                Record::ToolResults { native, .. } => out.extend(native.iter().cloned()),
                _ => {}
            }
        }
        out
    }

    /// Tool calls of the last replayed assistant turn that never got
    /// results (the run was cancelled or crashed while they ran).
    pub fn dangling_tool_calls(&self) -> Vec<ViewToolCall> {
        for record in self.records.iter().rev() {
            match record {
                Record::ToolResults { .. } | Record::User { .. } => return Vec::new(),
                Record::Assistant {
                    native: Some(_),
                    tool_calls,
                    ..
                } => return tool_calls.clone(),
                _ => {}
            }
        }
        Vec::new()
    }

    pub fn usage(&self) -> Usage {
        let mut total = Usage::default();
        for record in &self.records {
            if let Record::Assistant { usage, .. } = record {
                total.add(usage);
            }
        }
        total
    }

    pub fn summary(&self) -> SessionSummary {
        let (title, created_ms) = match self.records.first() {
            Some(Record::Meta {
                title, created_ms, ..
            }) => (title.clone(), *created_ms),
            _ => (String::new(), 0),
        };
        let updated_ms = self
            .records
            .iter()
            .map(|r| match r {
                Record::Meta { created_ms, .. } => *created_ms,
                Record::User { ts, .. }
                | Record::Assistant { ts, .. }
                | Record::ToolResults { ts, .. }
                | Record::RunEnd { ts, .. } => *ts,
            })
            .max()
            .unwrap_or(created_ms);
        let turns = self
            .records
            .iter()
            .filter(|r| matches!(r, Record::User { .. }))
            .count();
        SessionSummary {
            id: self.id.clone(),
            title,
            provider: self.provider.clone(),
            created_ms,
            updated_ms,
            usage: self.usage(),
            turns: u32::try_from(turns).unwrap_or(u32::MAX),
        }
    }

    pub fn view(&self) -> SessionView {
        let entries = self
            .records
            .iter()
            .flat_map(|r| -> Vec<ViewEntry> {
                match r {
                    Record::Meta { .. } => Vec::new(),
                    Record::User { ts, text, .. } => vec![ViewEntry::User {
                        ts: *ts,
                        text: text.clone(),
                    }],
                    Record::Assistant {
                        ts,
                        text,
                        thinking,
                        tool_calls,
                        stop_reason,
                        model,
                        ..
                    } => vec![ViewEntry::Assistant {
                        ts: *ts,
                        text: text.clone(),
                        thinking: thinking.clone(),
                        tool_calls: tool_calls.clone(),
                        stop_reason: stop_reason.clone(),
                        model: model.clone(),
                    }],
                    Record::ToolResults { ts, results, .. } => results
                        .iter()
                        .map(|r| ViewEntry::ToolResult {
                            ts: *ts,
                            call_id: r.call_id.clone(),
                            action: r.action.clone(),
                            ok: r.ok,
                            summary: r.summary.clone(),
                        })
                        .collect(),
                    Record::RunEnd {
                        ts,
                        stop_reason,
                        error,
                    } => vec![ViewEntry::RunEnd {
                        ts: *ts,
                        stop_reason: stop_reason.clone(),
                        error: error.clone(),
                    }],
                }
            })
            .collect();
        SessionView {
            summary: self.summary(),
            entries,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trips_and_lists() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let mut s = store
            .open_or_create(None, "anthropic", "  List   the workspaces ")
            .unwrap();
        s.append(Record::User {
            ts: 5,
            text: "List".into(),
            native: json!({"role": "user", "content": "List"}),
        })
        .unwrap();
        s.append(Record::Assistant {
            ts: 6,
            native: Some(json!({"role": "assistant", "content": []})),
            text: "ok".into(),
            thinking: vec![],
            tool_calls: vec![],
            stop_reason: "end_turn".into(),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 2,
                ..Usage::default()
            },
            model: None,
        })
        .unwrap();
        let loaded = store.load(s.id()).unwrap();
        assert_eq!(loaded.history().len(), 2);
        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "List the workspaces");
        assert_eq!(list[0].usage.input_tokens, 10);
        assert_eq!(list[0].turns, 1);
        assert!(matches!(
            store.open_or_create(Some(s.id()), "openai_compat", "x"),
            Err(SessionError::ProviderMismatch { .. })
        ));
        assert!(matches!(
            store.load("../etc"),
            Err(SessionError::InvalidId(_))
        ));
    }
}
