//! Eval assertions (ARCHITECTURE.md §8c).

use std::sync::Arc;

use dispatcher_agent::provider::{Provider, ProviderEvent, ProviderRequest, Usage};
use futures::stream::StreamExt;
use serde_json::Value;

use crate::model::Assertion;
use crate::record::{AssertionResult, RunRecord};

/// The judge's instructions. Stable, so it caches.
pub const JUDGE_SYSTEM: &str = "\
You grade the output of another model against a rubric. \
Answer with PASS or FAIL alone on the first line, then one short sentence explaining why. \
Judge only what the rubric asks; ignore style unless the rubric mentions it.";

fn result(kind: &str, passed: bool, message: Option<String>) -> AssertionResult {
    AssertionResult {
        kind: kind.to_owned(),
        passed,
        message,
    }
}

fn fold(text: &str, case_sensitive: bool) -> String {
    if case_sensitive {
        text.to_owned()
    } else {
        text.to_lowercase()
    }
}

/// The JSON in `text`: the whole text, else the first ```json (or ```)
/// fenced block.
pub fn extract_json(text: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str(text.trim()) {
        return Some(v);
    }
    let start = text.find("```")?;
    let after = &text[start + 3..];
    let body_start = after.find('\n')? + 1;
    let body = &after[body_start..];
    let end = body.find("```")?;
    serde_json::from_str(body[..end].trim()).ok()
}

/// Whether `actual` contains everything in `expected` (objects: every key,
/// recursively; other values: equal).
pub fn json_subset(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(e), Value::Object(a)) => e
            .iter()
            .all(|(k, v)| a.get(k).is_some_and(|av| json_subset(v, av))),
        _ => expected == actual,
    }
}

/// Checks every assertion except `llm_judge` (which needs a model call;
/// `None` for it).
pub fn check(assertion: &Assertion, record: &RunRecord) -> Option<AssertionResult> {
    let text = record.text.as_str();
    let kind = assertion.kind();
    Some(match assertion {
        Assertion::Contains {
            value,
            case_sensitive,
        } => {
            let cs = case_sensitive.unwrap_or(true);
            let ok = fold(text, cs).contains(&fold(value, cs));
            result(kind, ok, (!ok).then(|| format!("{value:?} not found")))
        }
        Assertion::NotContains {
            value,
            case_sensitive,
        } => {
            let cs = case_sensitive.unwrap_or(true);
            let ok = !fold(text, cs).contains(&fold(value, cs));
            result(kind, ok, (!ok).then(|| format!("{value:?} was found")))
        }
        Assertion::Equals {
            value,
            case_sensitive,
        } => {
            let cs = case_sensitive.unwrap_or(true);
            let ok = fold(text.trim(), cs) == fold(value.trim(), cs);
            result(
                kind,
                ok,
                (!ok).then(|| format!("expected {:?}", value.trim())),
            )
        }
        Assertion::Regex { pattern } => match regex::Regex::new(pattern) {
            Ok(re) => {
                let ok = re.is_match(text);
                result(kind, ok, (!ok).then(|| format!("no match for /{pattern}/")))
            }
            Err(e) => result(kind, false, Some(format!("invalid pattern: {e}"))),
        },
        Assertion::JsonValid => {
            let ok = extract_json(text).is_some();
            result(kind, ok, (!ok).then(|| "the output is not JSON".to_owned()))
        }
        Assertion::JsonSchema { schema } => {
            let schema: Value = match serde_json::from_str(schema) {
                Ok(s) => s,
                Err(e) => return Some(result(kind, false, Some(format!("invalid schema: {e}")))),
            };
            let validator = match jsonschema::validator_for(&schema) {
                Ok(v) => v,
                Err(e) => return Some(result(kind, false, Some(format!("invalid schema: {e}")))),
            };
            match extract_json(text) {
                None => result(kind, false, Some("the output is not JSON".into())),
                Some(value) => {
                    let errors: Vec<String> = validator
                        .iter_errors(&value)
                        .take(3)
                        .map(|e| format!("{}: {e}", e.instance_path().as_str()))
                        .collect();
                    let ok = errors.is_empty();
                    result(kind, ok, (!ok).then(|| errors.join("; ")))
                }
            }
        }
        Assertion::ToolCalled {
            name,
            input_contains,
        } => {
            let ok = record.tool_calls.iter().any(|c| {
                c.name == *name
                    && input_contains
                        .as_ref()
                        .is_none_or(|expected| json_subset(expected, &c.input))
            });
            let called: Vec<&str> = record.tool_calls.iter().map(|c| c.name.as_str()).collect();
            result(
                kind,
                ok,
                (!ok).then(|| {
                    if called.is_empty() {
                        format!("{name} was not called (no tool calls)")
                    } else {
                        format!(
                            "{name} was not called as expected (called: {})",
                            called.join(", ")
                        )
                    }
                }),
            )
        }
        Assertion::LlmJudge { .. } => return None,
    })
}

/// Parses a judge's answer: the first non-empty line must start with PASS
/// or FAIL (markdown emphasis ignored). The rest is the reason.
pub fn parse_verdict(answer: &str) -> Option<(bool, String)> {
    let mut lines = answer.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    let head = first
        .trim_start_matches(['*', '#', '_', '`', ' '])
        .to_ascii_uppercase();
    let passed = if head.starts_with("PASS") {
        true
    } else if head.starts_with("FAIL") {
        false
    } else {
        return None;
    };
    let rest_of_first = first
        .trim_start_matches(['*', '#', '_', '`', ' '])
        .get(4..)
        .unwrap_or_default()
        .trim_start_matches(['*', '_', '`', ':', '.', '-', ' '])
        .trim();
    let mut reason: Vec<&str> = Vec::new();
    if !rest_of_first.is_empty() {
        reason.push(rest_of_first);
    }
    reason.extend(lines);
    Some((passed, reason.join(" ")))
}

/// Grades `text` against `rubric` with one model call.
pub async fn judge(
    provider: Arc<dyn Provider>,
    model: &str,
    rubric: &str,
    text: &str,
) -> (AssertionResult, Usage) {
    let prompt = format!(
        "<rubric>\n{rubric}\n</rubric>\n\n<output>\n{text}\n</output>\n\nDoes the output meet the rubric? First line: PASS or FAIL."
    );
    let mut request =
        ProviderRequest::new(model, JUDGE_SYSTEM, vec![provider.user_message(&prompt)]);
    request.max_tokens = Some(1024);
    request.effort = (provider.id() == "anthropic").then(|| "low".to_owned());
    let stream = match provider.stream(request).await {
        Ok(s) => s,
        Err(e) => {
            return (
                result("llm_judge", false, Some(format!("judge failed: {e}"))),
                Usage::default(),
            );
        }
    };
    let mut stream = stream;
    while let Some(event) = stream.next().await {
        match event {
            Ok(ProviderEvent::MessageStop { message, usage, .. }) => {
                return match parse_verdict(&message.text) {
                    Some((passed, reason)) => (
                        result("llm_judge", passed, Some(reason).filter(|r| !r.is_empty())),
                        usage,
                    ),
                    None => (
                        result(
                            "llm_judge",
                            false,
                            Some(format!(
                                "the judge didn't answer PASS or FAIL: {}",
                                message.text.chars().take(300).collect::<String>()
                            )),
                        ),
                        usage,
                    ),
                };
            }
            Ok(_) => {}
            Err(e) => {
                return (
                    result("llm_judge", false, Some(format!("judge failed: {e}"))),
                    Usage::default(),
                );
            }
        }
    }
    (
        result(
            "llm_judge",
            false,
            Some("judge failed: the stream ended early".into()),
        ),
        Usage::default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{ToolCallRecord, ToolSourceKind};
    use serde_json::json;

    fn record(text: &str) -> RunRecord {
        RunRecord {
            run_id: "r".into(),
            group: None,
            prompt_id: None,
            workspace_id: None,
            provider: "anthropic".into(),
            model: "m".into(),
            model_used: None,
            started_ms: 0,
            latency_ms: 0,
            ttft_ms: None,
            stop_reason: "end_turn".into(),
            ok: true,
            error: None,
            usage: Usage::default(),
            text: text.into(),
            thinking: vec![],
            turns: vec![],
            tool_calls: vec![],
        }
    }

    fn passes(a: Assertion, text: &str) -> bool {
        check(&a, &record(text)).unwrap().passed
    }

    #[test]
    fn text_assertions() {
        let contains = |v: &str, cs| Assertion::Contains {
            value: v.into(),
            case_sensitive: cs,
        };
        assert!(passes(contains("refund", None), "A refund request."));
        assert!(!passes(contains("Refund", None), "A refund request."));
        assert!(passes(contains("Refund", Some(false)), "A refund request."));
        assert!(passes(
            Assertion::NotContains {
                value: "sorry".into(),
                case_sensitive: Some(false)
            },
            "Done."
        ));
        assert!(!passes(
            Assertion::NotContains {
                value: "sorry".into(),
                case_sensitive: Some(false)
            },
            "Sorry!"
        ));
        assert!(passes(
            Assertion::Equals {
                value: "billing".into(),
                case_sensitive: Some(false)
            },
            "  Billing\n"
        ));
        assert!(!passes(
            Assertion::Equals {
                value: "billing".into(),
                case_sensitive: None
            },
            "Billing"
        ));
        assert!(passes(
            Assertion::Regex {
                pattern: r"^\w+-\d{3}$".into()
            },
            "abc-123"
        ));
        let bad = check(
            &Assertion::Regex {
                pattern: "(".into(),
            },
            &record("x"),
        )
        .unwrap();
        assert!(!bad.passed);
        assert!(bad.message.unwrap().contains("invalid pattern"));
    }

    #[test]
    fn json_assertions() {
        assert!(passes(Assertion::JsonValid, r#"{"a": 1}"#));
        assert!(passes(
            Assertion::JsonValid,
            "Here you go:\n```json\n{\"a\": 1}\n```\n"
        ));
        assert!(!passes(Assertion::JsonValid, "not json"));
        let schema = Assertion::JsonSchema {
            schema: r#"{"type":"object","properties":{"label":{"enum":["bug","refund"]}},"required":["label"]}"#.into(),
        };
        assert!(passes(schema.clone(), r#"{"label": "refund"}"#));
        let failed = check(&schema, &record(r#"{"label": "other"}"#)).unwrap();
        assert!(!failed.passed);
        assert!(failed.message.unwrap().contains("/label"));
        assert!(!passes(schema, "nope"));
    }

    #[test]
    fn tool_called() {
        let mut r = record("");
        r.tool_calls.push(ToolCallRecord {
            turn: 0,
            call_id: "c".into(),
            name: "lookup_order".into(),
            input: json!({"id": "42", "verbose": true}),
            source: ToolSourceKind::Mock,
            output: json!({}),
            is_error: false,
            duration_ms: Some(1),
        });
        let a = |input: Option<Value>| Assertion::ToolCalled {
            name: "lookup_order".into(),
            input_contains: input,
        };
        assert!(check(&a(None), &r).unwrap().passed);
        assert!(check(&a(Some(json!({"id": "42"}))), &r).unwrap().passed);
        assert!(!check(&a(Some(json!({"id": "7"}))), &r).unwrap().passed);
        assert!(
            !check(
                &Assertion::ToolCalled {
                    name: "other".into(),
                    input_contains: None
                },
                &r
            )
            .unwrap()
            .passed
        );
        assert!(
            check(
                &Assertion::LlmJudge {
                    rubric: "x".into(),
                    model: None
                },
                &r
            )
            .is_none()
        );
    }

    #[test]
    fn verdicts() {
        assert_eq!(
            parse_verdict("PASS\nIt is a refund."),
            Some((true, "It is a refund.".into()))
        );
        assert_eq!(
            parse_verdict("**FAIL**: wrong label"),
            Some((false, "wrong label".into()))
        );
        assert_eq!(parse_verdict("\n\npass"), Some((true, String::new())));
        assert_eq!(parse_verdict("Maybe"), None);
        assert_eq!(parse_verdict(""), None);
    }
}
