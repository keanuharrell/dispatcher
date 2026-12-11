//! The agent transcript as a view model: agent events and stored sessions
//! reduced to the rows the agent panel draws (ARCHITECTURE.md §7).
//!
//! Pure: no GPUI types. Every mutation returns the first row it touched,
//! so the panel can re-measure only the tail of its list.

use dispatcher_agent::session::{SessionView, ViewEntry};
use dispatcher_core::action::ActionError;
use dispatcher_core::events::Event;
use serde_json::Value;

/// How long a tool card's input preview may get, in characters.
const PREVIEW_CHARS: usize = 90;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolState {
    Running,
    /// Parked until someone answers this approval.
    WaitingApproval(String),
    Done {
        ok: bool,
        summary: String,
    },
}

/// Why a run ended, when that is worth a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndNote {
    Refusal,
    MaxTokens,
    MaxIterations,
    Cancelled,
    /// No API key anywhere: show the setup steps.
    NoCredentials,
    /// The run failed; `kind` is `details.kind` when the agent gave one.
    Failed {
        kind: Option<String>,
        message: String,
    },
}

impl EndNote {
    /// The note for an `AgentFinished` stop reason; `None` for a normal end.
    pub fn from_stop_reason(stop_reason: &str) -> Option<Self> {
        match stop_reason {
            "refusal" => Some(Self::Refusal),
            "max_tokens" => Some(Self::MaxTokens),
            "max_iterations" => Some(Self::MaxIterations),
            "cancelled" => Some(Self::Cancelled),
            "error" => Some(Self::Failed {
                kind: None,
                message: "The run failed.".to_owned(),
            }),
            _ => None,
        }
    }

    /// The note for a failed `agent.run` job.
    pub fn from_error(error: &ActionError) -> Self {
        let kind = error
            .details
            .as_ref()
            .and_then(|d| d.get("kind"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        match (kind.as_deref(), error.code.as_str()) {
            (Some("no_credentials"), _) => Self::NoCredentials,
            (_, "cancelled") => Self::Cancelled,
            _ => Self::Failed {
                kind,
                message: error.message.clone(),
            },
        }
    }

    /// A headline for the row.
    pub fn title(&self) -> String {
        match self {
            Self::Refusal => "The model declined to continue (refusal).".to_owned(),
            Self::MaxTokens => "The answer hit the output token limit (max_tokens).".to_owned(),
            Self::MaxIterations => {
                "Stopped after the maximum number of steps (max_iterations).".to_owned()
            }
            Self::Cancelled => "Stopped.".to_owned(),
            Self::NoCredentials => "No Anthropic credentials found.".to_owned(),
            Self::Failed { kind, .. } => match kind.as_deref() {
                Some("authentication") => "The API rejected the key (authentication).".to_owned(),
                Some("rate_limited") => "Rate limited by the API.".to_owned(),
                Some("overloaded") => "The API is overloaded; try again shortly.".to_owned(),
                Some(kind) => format!("The run failed ({kind})."),
                None => "The run failed.".to_owned(),
            },
        }
    }

    /// Detail lines under the headline.
    pub fn lines(&self) -> Vec<String> {
        match self {
            Self::NoCredentials => vec![
                "1. Run `ant auth login` in a terminal (uses your Claude account), or".to_owned(),
                "2. set ANTHROPIC_API_KEY in the environment the daemon or app starts from, or"
                    .to_owned(),
                "3. store a key in the keychain with \"Set API key…\".".to_owned(),
            ],
            Self::Failed { message, .. } if message != "The run failed." => {
                vec![message.clone()]
            }
            _ => Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    User(String),
    /// Answer text, streamed.
    Assistant(String),
    /// A progress update, shown dim.
    Thinking(String),
    Tool {
        call_id: String,
        action: String,
        preview: String,
        state: ToolState,
    },
    End(EndNote),
}

/// One session's rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Transcript {
    pub rows: Vec<Row>,
}

impl Transcript {
    /// Rows for a stored session (`agent.session`).
    pub fn from_session(view: &SessionView) -> Self {
        let mut t = Self::default();
        for entry in &view.entries {
            match entry {
                ViewEntry::User { text, .. } => t.rows.push(Row::User(text.clone())),
                ViewEntry::Assistant {
                    text,
                    thinking,
                    tool_calls,
                    ..
                } => {
                    let thinking = thinking.join("");
                    if !thinking.trim().is_empty() {
                        t.rows.push(Row::Thinking(thinking.trim().to_owned()));
                    }
                    if !text.is_empty() {
                        t.rows.push(Row::Assistant(text.clone()));
                    }
                    for call in tool_calls {
                        t.rows.push(Row::Tool {
                            call_id: call.call_id.clone(),
                            action: call.action.clone(),
                            preview: preview(&call.input),
                            state: ToolState::Running,
                        });
                    }
                }
                ViewEntry::ToolResult {
                    call_id,
                    ok,
                    summary,
                    ..
                } => {
                    t.tool_done(call_id, *ok, summary);
                }
                ViewEntry::RunEnd {
                    stop_reason, error, ..
                } => {
                    let note = match error {
                        Some(message) if stop_reason == "error" => Some(EndNote::Failed {
                            kind: None,
                            message: message.clone(),
                        }),
                        _ => EndNote::from_stop_reason(stop_reason),
                    };
                    if let Some(note) = note {
                        t.rows.push(Row::End(note));
                    }
                }
            }
        }
        // A call without a result whose run went on to end (a `run_end` or
        // a later prompt) was interrupted. Calls of the last run, if it is
        // still going, stay running.
        let ended_after = |ix: usize, rows: &[Row]| {
            rows[ix + 1..]
                .iter()
                .any(|r| matches!(r, Row::End(_) | Row::User(_)))
        };
        for ix in 0..t.rows.len() {
            let interrupted = ended_after(ix, &t.rows);
            if let Row::Tool { state, .. } = &mut t.rows[ix]
                && *state == ToolState::Running
                && interrupted
            {
                *state = ToolState::Done {
                    ok: false,
                    summary: "not executed".to_owned(),
                };
            }
        }
        t
    }

    /// The user's prompt, shown before the run's events arrive.
    pub fn push_user(&mut self, text: &str) -> usize {
        self.rows.push(Row::User(text.to_owned()));
        self.rows.len() - 1
    }

    /// Applies one agent event for this session. Returns the first row
    /// changed, if any. Events of other sessions must be filtered out first.
    pub fn apply(&mut self, event: &Event) -> Option<usize> {
        match event {
            Event::AgentDelta { text, .. } => Some(self.append(text, false)),
            Event::AgentThinking { text, .. } => Some(self.append(text, true)),
            Event::AgentToolCall {
                call_id,
                action,
                input,
                ..
            } => {
                self.rows.push(Row::Tool {
                    call_id: call_id.clone(),
                    action: action.clone(),
                    preview: preview(input),
                    state: ToolState::Running,
                });
                Some(self.rows.len() - 1)
            }
            Event::AgentToolResult {
                call_id,
                ok,
                summary,
                ..
            } => self.tool_done(call_id, *ok, summary),
            Event::AgentFinished { stop_reason, .. } => {
                let note = EndNote::from_stop_reason(stop_reason)?;
                self.end(note)
            }
            _ => None,
        }
    }

    /// Marks the first running call of `action` as waiting for
    /// `approval_id`.
    pub fn approval_requested(&mut self, action: &str, approval_id: &str) -> Option<usize> {
        let ix = self.rows.iter().position(|row| {
            matches!(row, Row::Tool { action: a, state: ToolState::Running, .. } if a == action)
        })?;
        if let Some(Row::Tool { state, .. }) = self.rows.get_mut(ix) {
            *state = ToolState::WaitingApproval(approval_id.to_owned());
        }
        Some(ix)
    }

    /// The approval was answered: the call runs (or fails) on its own.
    pub fn approval_resolved(&mut self, approval_id: &str) -> Option<usize> {
        let ix = self.rows.iter().position(|row| {
            matches!(row, Row::Tool { state: ToolState::WaitingApproval(id), .. } if id == approval_id)
        })?;
        if let Some(Row::Tool { state, .. }) = self.rows.get_mut(ix) {
            *state = ToolState::Running;
        }
        Some(ix)
    }

    /// Records how a run ended. A generic failure row (from
    /// `AgentFinished { stop_reason: "error" }`) is replaced by the job's
    /// specific error, and a note is never shown twice in a row.
    pub fn end(&mut self, note: EndNote) -> Option<usize> {
        if let Some(Row::End(last)) = self.rows.last_mut() {
            let generic = matches!(last, EndNote::Failed { kind: None, message } if message == "The run failed.");
            if *last == note {
                return None;
            }
            if generic && matches!(note, EndNote::Failed { .. } | EndNote::NoCredentials) {
                *last = note;
                return Some(self.rows.len() - 1);
            }
        }
        self.rows.push(Row::End(note));
        Some(self.rows.len() - 1)
    }

    /// The final answer text of the last run, if any.
    #[cfg(test)]
    pub fn last_answer(&self) -> Option<&str> {
        self.rows.iter().rev().find_map(|row| match row {
            Row::Assistant(text) => Some(text.as_str()),
            _ => None,
        })
    }

    fn append(&mut self, text: &str, thinking: bool) -> usize {
        let last = self.rows.len().wrapping_sub(1);
        match self.rows.last_mut() {
            Some(Row::Assistant(existing)) if !thinking => existing.push_str(text),
            Some(Row::Thinking(existing)) if thinking => existing.push_str(text),
            _ => {
                self.rows.push(if thinking {
                    Row::Thinking(text.to_owned())
                } else {
                    Row::Assistant(text.to_owned())
                });
                return self.rows.len() - 1;
            }
        }
        last
    }

    fn tool_done(&mut self, call_id: &str, ok: bool, summary: &str) -> Option<usize> {
        let ix = self
            .rows
            .iter()
            .position(|row| matches!(row, Row::Tool { call_id: c, .. } if c == call_id))?;
        if let Some(Row::Tool { state, .. }) = self.rows.get_mut(ix) {
            *state = ToolState::Done {
                ok,
                summary: summary.to_owned(),
            };
        }
        Some(ix)
    }
}

/// A one-line preview of a tool input: compact JSON, cut short.
pub fn preview(input: &Value) -> String {
    let text = match input {
        Value::Object(map) if map.is_empty() => String::new(),
        other => other.to_string(),
    };
    if text.chars().count() > PREVIEW_CHARS {
        let cut: String = text.chars().take(PREVIEW_CHARS).collect();
        format!("{cut}…")
    } else {
        text
    }
}

/// The session an agent event belongs to.
pub fn event_session(event: &Event) -> Option<&str> {
    match event {
        Event::AgentDelta { session, .. }
        | Event::AgentThinking { session, .. }
        | Event::AgentToolCall { session, .. }
        | Event::AgentToolResult { session, .. }
        | Event::AgentFinished { session, .. } => Some(session),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use dispatcher_agent::session::{SessionSummary, ViewToolCall};
    use serde_json::json;

    use super::*;

    fn s() -> String {
        "s1".to_owned()
    }

    #[test]
    fn deltas_stream_into_one_answer_row() {
        let mut t = Transcript::default();
        t.push_user("hi");
        assert_eq!(
            t.apply(&Event::AgentThinking {
                session: s(),
                text: "Looking".into()
            }),
            Some(1)
        );
        t.apply(&Event::AgentThinking {
            session: s(),
            text: " around".into(),
        });
        t.apply(&Event::AgentDelta {
            session: s(),
            text: "Hel".into(),
        });
        assert_eq!(
            t.apply(&Event::AgentDelta {
                session: s(),
                text: "lo".into()
            }),
            Some(2)
        );
        assert_eq!(
            t.rows,
            [
                Row::User("hi".into()),
                Row::Thinking("Looking around".into()),
                Row::Assistant("Hello".into()),
            ]
        );
        assert_eq!(t.last_answer(), Some("Hello"));
    }

    #[test]
    fn tool_cards_wait_for_approval_then_finish() {
        let mut t = Transcript::default();
        t.apply(&Event::AgentToolCall {
            session: s(),
            call_id: "c1".into(),
            action: "request.create".into(),
            input: json!({ "name": "Agent Made" }),
        });
        assert_eq!(t.approval_requested("request.create", "a1"), Some(0));
        assert!(matches!(
            &t.rows[0],
            Row::Tool { state: ToolState::WaitingApproval(id), preview, .. }
                if id == "a1" && preview == r#"{"name":"Agent Made"}"#
        ));
        assert_eq!(t.approval_requested("request.create", "a2"), None);
        assert_eq!(t.approval_resolved("a1"), Some(0));
        t.apply(&Event::AgentToolResult {
            session: s(),
            call_id: "c1".into(),
            ok: true,
            summary: "created users/agent-made".into(),
        });
        assert_eq!(
            t.rows[0],
            Row::Tool {
                call_id: "c1".into(),
                action: "request.create".into(),
                preview: r#"{"name":"Agent Made"}"#.into(),
                state: ToolState::Done {
                    ok: true,
                    summary: "created users/agent-made".into()
                },
            }
        );
        // Text after a tool call starts a new answer row.
        t.apply(&Event::AgentDelta {
            session: s(),
            text: "Done.".into(),
        });
        assert_eq!(t.rows.len(), 2);
    }

    #[test]
    fn stop_reasons_become_distinct_notes() {
        for (reason, note) in [
            ("refusal", Some(EndNote::Refusal)),
            ("max_tokens", Some(EndNote::MaxTokens)),
            ("max_iterations", Some(EndNote::MaxIterations)),
            ("cancelled", Some(EndNote::Cancelled)),
            ("end_turn", None),
        ] {
            let mut t = Transcript::default();
            t.apply(&Event::AgentFinished {
                session: s(),
                stop_reason: reason.into(),
            });
            assert_eq!(t.rows.last().cloned(), note.map(Row::End), "{reason}");
        }
        assert_ne!(EndNote::Refusal.title(), EndNote::MaxTokens.title());
    }

    #[test]
    fn job_errors_replace_the_generic_failure() {
        let mut t = Transcript::default();
        t.apply(&Event::AgentFinished {
            session: s(),
            stop_reason: "error".into(),
        });
        let error = ActionError::failed("no credentials for anthropic")
            .with_details(json!({ "kind": "no_credentials" }));
        t.end(EndNote::from_error(&error));
        assert_eq!(t.rows, [Row::End(EndNote::NoCredentials)]);
        assert!(EndNote::NoCredentials.lines()[0].contains("ant auth login"));
        assert!(EndNote::NoCredentials.lines()[1].contains("ANTHROPIC_API_KEY"));

        let rate = ActionError::failed("slow down").with_details(json!({ "kind": "rate_limited" }));
        let note = EndNote::from_error(&rate);
        assert_eq!(note.title(), "Rate limited by the API.");
        assert_eq!(note.lines(), ["slow down"]);
        // The same note twice is shown once.
        let mut t = Transcript::default();
        t.end(EndNote::Cancelled);
        assert_eq!(t.end(EndNote::Cancelled), None);
    }

    #[test]
    fn stored_sessions_render_like_live_ones() {
        let summary = SessionSummary {
            id: "s1".into(),
            title: "make one".into(),
            provider: "anthropic".into(),
            created_ms: 0,
            updated_ms: 0,
            usage: Default::default(),
            turns: 1,
        };
        let view = SessionView {
            summary,
            entries: vec![
                ViewEntry::User {
                    ts: 1,
                    text: "make one".into(),
                },
                ViewEntry::Assistant {
                    ts: 2,
                    text: String::new(),
                    thinking: vec!["Creating it".into()],
                    tool_calls: vec![
                        ViewToolCall {
                            call_id: "c1".into(),
                            action: "request.create".into(),
                            input: json!({ "name": "x" }),
                        },
                        ViewToolCall {
                            call_id: "c2".into(),
                            action: "request.send".into(),
                            input: json!({}),
                        },
                    ],
                    stop_reason: "tool_use".into(),
                    model: None,
                },
                ViewEntry::ToolResult {
                    ts: 3,
                    call_id: "c1".into(),
                    action: "request.create".into(),
                    ok: false,
                    summary: "denied".into(),
                },
                ViewEntry::RunEnd {
                    ts: 4,
                    stop_reason: "max_iterations".into(),
                    error: None,
                },
            ],
        };
        let t = Transcript::from_session(&view);
        assert_eq!(t.rows[0], Row::User("make one".into()));
        assert_eq!(t.rows[1], Row::Thinking("Creating it".into()));
        assert!(matches!(
            &t.rows[2],
            Row::Tool { state: ToolState::Done { ok: false, summary }, .. } if summary == "denied"
        ));
        assert!(matches!(
            &t.rows[3],
            Row::Tool { state: ToolState::Done { ok: false, summary }, preview, .. }
                if summary == "not executed" && preview.is_empty()
        ));
        assert_eq!(t.rows[4], Row::End(EndNote::MaxIterations));
    }

    #[test]
    fn a_session_still_running_keeps_its_calls_running() {
        let view = SessionView {
            summary: SessionSummary {
                id: "s1".into(),
                title: "t".into(),
                provider: "anthropic".into(),
                created_ms: 0,
                updated_ms: 0,
                usage: Default::default(),
                turns: 1,
            },
            entries: vec![
                ViewEntry::User {
                    ts: 1,
                    text: "go".into(),
                },
                ViewEntry::Assistant {
                    ts: 2,
                    text: String::new(),
                    thinking: Vec::new(),
                    tool_calls: vec![ViewToolCall {
                        call_id: "c1".into(),
                        action: "request.create".into(),
                        input: json!({}),
                    }],
                    stop_reason: "tool_use".into(),
                    model: None,
                },
            ],
        };
        let mut t = Transcript::from_session(&view);
        assert!(matches!(
            &t.rows[1],
            Row::Tool {
                state: ToolState::Running,
                ..
            }
        ));
        // A pending approval found after loading marks it.
        assert_eq!(t.approval_requested("request.create", "a1"), Some(1));
    }

    #[test]
    fn previews_are_cut() {
        let long = json!({ "body": "x".repeat(200) });
        let p = preview(&long);
        assert!(p.ends_with('…'));
        assert_eq!(p.chars().count(), PREVIEW_CHARS + 1);
    }
}
