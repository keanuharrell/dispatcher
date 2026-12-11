//! The playground's view model (ARCHITECTURE.md §8d), kept free of GPUI so
//! it can be unit-tested: one column per run, filled from `PromptRun*`
//! events while the run streams, then from the finished run record.

use dispatcher_ai::RunRecord;
use dispatcher_core::events::Event;
use serde_json::Value;

/// One run's column.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunView {
    /// The model asked for, as typed (`anthropic:claude-opus-5-5`).
    pub requested: String,
    /// Known once `PromptRunStarted` arrives (compare) or at once (run).
    pub run_id: Option<String>,
    /// Streamed text, then the record's text.
    pub text: String,
    /// Tool calls seen while streaming: name and input.
    pub live_tool_calls: Vec<(String, Value)>,
    pub done: bool,
    pub ok: Option<bool>,
    pub stop_reason: Option<String>,
    pub error: Option<String>,
    pub record: Option<RunRecord>,
}

impl RunView {
    fn new(requested: &str, run_id: Option<String>) -> Self {
        Self {
            requested: requested.to_owned(),
            run_id,
            ..Self::default()
        }
    }

    /// `end_turn · 812 ms · ttft 240 ms · 30 in / 7 out` once finished.
    pub fn stats(&self) -> Option<String> {
        let record = self.record.as_ref()?;
        let mut parts = vec![
            record.stop_reason.clone(),
            format!("{} ms", record.latency_ms),
        ];
        if let Some(ttft) = record.ttft_ms {
            parts.push(format!("ttft {ttft} ms"));
        }
        parts.push(format!(
            "{} in / {} out",
            record.usage.input_tokens, record.usage.output_tokens
        ));
        if record.usage.cache_read_input_tokens > 0 {
            parts.push(format!("{} cached", record.usage.cache_read_input_tokens));
        }
        Some(parts.join(" · "))
    }
}

/// The runs on screen: one (`prompt.run`) or several (`prompt.compare`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Runs {
    /// The compare's group id; `None` for a single run.
    pub group: Option<String>,
    pub views: Vec<RunView>,
}

/// `claude-opus-5-5` for `anthropic:claude-opus-5-5`.
fn bare_model(model: &str) -> &str {
    for prefix in ["anthropic:", "openai_compat:", "openai:"] {
        if let Some(rest) = model.strip_prefix(prefix) {
            return rest;
        }
    }
    model
}

impl Runs {
    /// A single run with a known id.
    pub fn single(run_id: &str, model: &str) -> Self {
        Self {
            group: None,
            views: vec![RunView::new(model, Some(run_id.to_owned()))],
        }
    }

    /// A comparison: one column per model, ids learned from events.
    pub fn group(group: &str, models: &[String]) -> Self {
        Self {
            group: Some(group.to_owned()),
            views: models.iter().map(|m| RunView::new(m, None)).collect(),
        }
    }

    pub fn running(&self) -> bool {
        self.views.iter().any(|v| !v.done)
    }

    fn view_mut(&mut self, run_id: &str) -> Option<&mut RunView> {
        self.views
            .iter_mut()
            .find(|v| v.run_id.as_deref() == Some(run_id))
    }

    /// Applies an event; returns whether anything changed.
    pub fn apply(&mut self, event: &Event) -> bool {
        match event {
            Event::PromptRunStarted {
                run_id,
                group: Some(group),
                model,
                ..
            } if self.group.as_deref() == Some(group.as_str()) => {
                if self.view_mut(run_id).is_some() {
                    return false;
                }
                let slot = self
                    .views
                    .iter()
                    .position(|v| v.run_id.is_none() && bare_model(&v.requested) == model)
                    .or_else(|| self.views.iter().position(|v| v.run_id.is_none()));
                match slot {
                    Some(ix) => {
                        self.views[ix].run_id = Some(run_id.clone());
                        true
                    }
                    None => false,
                }
            }
            Event::PromptRunDelta { run_id, text } => match self.view_mut(run_id) {
                Some(view) => {
                    view.text.push_str(text);
                    true
                }
                None => false,
            },
            Event::PromptRunToolCall {
                run_id,
                name,
                input,
                ..
            } => match self.view_mut(run_id) {
                Some(view) => {
                    view.live_tool_calls.push((name.clone(), input.clone()));
                    true
                }
                None => false,
            },
            Event::PromptRunFinished {
                run_id,
                ok,
                stop_reason,
                ..
            } => match self.view_mut(run_id) {
                Some(view) => {
                    view.done = true;
                    view.ok = Some(*ok);
                    view.stop_reason = Some(stop_reason.clone());
                    true
                }
                None => false,
            },
            _ => false,
        }
    }

    /// The finished record of a run (from the action's output).
    pub fn finish(&mut self, record: RunRecord) {
        let slot = match self.view_mut(&record.run_id) {
            Some(_) => self
                .views
                .iter()
                .position(|v| v.run_id.as_deref() == Some(record.run_id.as_str())),
            None => self
                .views
                .iter()
                .position(|v| v.run_id.is_none() && bare_model(&v.requested) == record.model),
        };
        let Some(ix) = slot else {
            return;
        };
        let view = &mut self.views[ix];
        view.run_id = Some(record.run_id.clone());
        view.text = record.text.clone();
        view.done = true;
        view.ok = Some(record.ok);
        view.stop_reason = Some(record.stop_reason.clone());
        view.error = record.error.as_ref().map(|e| e.message.clone());
        view.record = Some(record);
    }

    /// The action failed as a whole: every unfinished column shows `message`.
    pub fn fail(&mut self, message: &str) {
        for view in self.views.iter_mut().filter(|v| !v.done) {
            view.done = true;
            view.ok = Some(false);
            view.error = Some(message.to_owned());
        }
    }
}

/// `NAME=VALUE` lines (blank lines and `#` comments skipped).
pub fn parse_vars(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match line.split_once('=') {
            Some((name, value)) if !name.trim().is_empty() => {
                out.push((name.trim().to_owned(), value.trim().to_owned()));
            }
            _ => return Err(format!("line {}: expected NAME=VALUE", i + 1)),
        }
    }
    Ok(out)
}

/// Models separated by commas or whitespace.
pub fn parse_models(text: &str) -> Vec<String> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use dispatcher_agent::provider::Usage;
    use serde_json::json;

    use super::*;

    fn record(run_id: &str, model: &str, text: &str) -> RunRecord {
        RunRecord {
            run_id: run_id.into(),
            group: None,
            prompt_id: Some("p".into()),
            workspace_id: None,
            provider: "anthropic".into(),
            model: model.into(),
            model_used: Some(model.into()),
            started_ms: 0,
            latency_ms: 812,
            ttft_ms: Some(240),
            stop_reason: "end_turn".into(),
            ok: true,
            error: None,
            usage: Usage {
                input_tokens: 30,
                output_tokens: 7,
                ..Usage::default()
            },
            text: text.into(),
            thinking: vec![],
            turns: vec![],
            tool_calls: vec![],
        }
    }

    #[test]
    fn a_single_run_streams_then_settles_on_the_record() {
        let mut runs = Runs::single("r1", "claude-opus-5-5");
        assert!(runs.running());
        assert!(runs.apply(&Event::PromptRunDelta {
            run_id: "r1".into(),
            text: "Hel".into()
        }));
        assert!(!runs.apply(&Event::PromptRunDelta {
            run_id: "other".into(),
            text: "x".into()
        }));
        runs.apply(&Event::PromptRunToolCall {
            run_id: "r1".into(),
            call_id: "c".into(),
            name: "lookup".into(),
            input: json!({"id": 1}),
        });
        assert_eq!(runs.views[0].text, "Hel");
        assert_eq!(runs.views[0].live_tool_calls[0].0, "lookup");
        runs.finish(record("r1", "claude-opus-5-5", "Hello"));
        assert!(!runs.running());
        assert_eq!(runs.views[0].text, "Hello");
        assert_eq!(
            runs.views[0].stats().unwrap(),
            "end_turn · 812 ms · ttft 240 ms · 30 in / 7 out"
        );
    }

    #[test]
    fn compare_columns_learn_their_run_ids_from_events() {
        let models = vec![
            "claude-haiku-5-5".into(),
            "anthropic:claude-opus-5-5".into(),
        ];
        let mut runs = Runs::group("g", &models);
        let started = |run_id: &str, model: &str| Event::PromptRunStarted {
            run_id: run_id.into(),
            group: Some("g".into()),
            prompt_id: None,
            provider: "anthropic".into(),
            model: model.into(),
        };
        // Out of order: the opus run starts first.
        assert!(runs.apply(&started("b", "claude-opus-5-5")));
        assert!(runs.apply(&started("a", "claude-haiku-5-5")));
        assert_eq!(runs.views[0].run_id.as_deref(), Some("a"));
        assert_eq!(runs.views[1].run_id.as_deref(), Some("b"));
        // Another group's events are ignored.
        assert!(!runs.apply(&Event::PromptRunStarted {
            run_id: "z".into(),
            group: Some("other".into()),
            prompt_id: None,
            provider: "anthropic".into(),
            model: "claude-haiku-5-5".into(),
        }));
        runs.apply(&Event::PromptRunDelta {
            run_id: "b".into(),
            text: "opus".into(),
        });
        assert_eq!(runs.views[1].text, "opus");
        runs.apply(&Event::PromptRunFinished {
            run_id: "a".into(),
            group: Some("g".into()),
            ok: false,
            stop_reason: "error".into(),
        });
        assert_eq!(runs.views[0].ok, Some(false));
        assert!(runs.running());
        runs.finish(record("b", "claude-opus-5-5", "opus!"));
        assert!(!runs.running());
    }

    #[test]
    fn a_failed_action_marks_unfinished_columns() {
        let mut runs = Runs::group("g", &["m1".into(), "m2".into()]);
        runs.fail("missing variables: x");
        assert!(!runs.running());
        assert_eq!(runs.views[1].error.as_deref(), Some("missing variables: x"));
    }

    #[test]
    fn parses_vars_and_models() {
        assert_eq!(
            parse_vars("a=1\n\n# note\n b = two words \n").unwrap(),
            vec![("a".into(), "1".into()), ("b".into(), "two words".into())]
        );
        assert!(parse_vars("oops").is_err());
        assert_eq!(
            parse_models("claude-haiku-5-5, claude-opus-5-5\nllama3.2"),
            vec!["claude-haiku-5-5", "claude-opus-5-5", "llama3.2"]
        );
    }
}
