//! Terminal plumbing for approval prompts: stdin lines as an async channel,
//! the inline approval prompt, and short renderings of callers and inputs.

use std::io::{BufRead, Write};

use anstyle::{AnsiColor, Style};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use windlass_core::action::{ActionError, ApprovalDecision, Caller, Invocation, PendingApproval};
use windlass_protocol::{Backend, WireEvent};

use crate::CliApp;

/// Lines of stdin, read on a background thread so a prompt can race other
/// events (a Ctrl-C, an approval answered elsewhere). Started on first use;
/// [`recv`](Self::recv) returns `None` at end of input.
#[derive(Debug, Default)]
pub struct StdinLines {
    rx: Option<mpsc::UnboundedReceiver<String>>,
    eof: bool,
}

impl StdinLines {
    pub fn new() -> Self {
        Self::default()
    }

    fn start(&mut self) -> &mut mpsc::UnboundedReceiver<String> {
        self.rx.get_or_insert_with(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            // Detached: the thread ends at EOF, or with the process (a
            // blocked read can't be interrupted).
            let _ = std::thread::Builder::new()
                .name("cli-stdin".into())
                .spawn(move || {
                    let stdin = std::io::stdin();
                    for line in stdin.lock().lines() {
                        let Ok(line) = line else { break };
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                });
            rx
        })
    }

    /// The next line (without its newline), or `None` at end of input.
    pub async fn recv(&mut self) -> Option<String> {
        if self.eof {
            return None;
        }
        let line = self.start().recv().await;
        self.eof = line.is_none();
        line
    }

    /// Drops lines typed ahead (before a prompt was shown).
    pub fn discard_pending(&mut self) {
        if let Some(rx) = &mut self.rx {
            while rx.try_recv().is_ok() {}
        }
    }

    pub fn at_eof(&self) -> bool {
        self.eof
    }
}

/// `agent:<session>`, `mcp:<client>`, `cli:<client>`, `ui:<client>` or
/// `agent-cli:<harness>`.
pub fn caller_label(caller: &Caller) -> String {
    windlass_core::policy::caller_text(caller)
}

/// `value` as one line of JSON, cut to about `max` characters.
pub fn short_json(value: &Value, max: usize) -> String {
    let text = match value {
        Value::Object(map) if map.is_empty() => return String::new(),
        Value::Null => return String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    shorten(&text, max)
}

/// `text` on one line, cut to `max` characters with `…`.
pub fn shorten(text: &str, max: usize) -> String {
    let one_line: String = text
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if one_line.chars().count() <= max {
        return one_line;
    }
    let mut cut: String = one_line.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

pub fn style(color: AnsiColor) -> Style {
    Style::new().fg_color(Some(color.into()))
}

pub fn dim() -> Style {
    Style::new().dimmed()
}

/// Prints the description of a pending approval and the question, on
/// stderr. A request shows the policy's prompt (method, URL, environment,
/// workspace and the rule that asked); other actions show the caller, the
/// action and its input:
/// `? MCP client "c" wants to send POST https://… Asked by builtin:ask: …`
/// then `Allow request.send? [y]es once / [s]ession for write requests to
/// api.example.com in prod / [n]o: `. Without `grantable` the session choice
/// isn't offered (it would count as once).
pub fn print_approval_prompt(p: &PendingApproval) {
    let mut err = anstream::stderr();
    let q = style(AnsiColor::Yellow).bold();
    let action = &p.action;
    if p.is_consent() {
        let _ = writeln!(err, "{q}?{q:#} {}", p.summary);
        let d = dim();
        let _ = writeln!(
            err,
            "  {d}only if you just clicked this in the extension's popup{d:#}"
        );
        let _ = write!(err, "{q}Confirm?{q:#} [y]es / [n]o: ");
        let _ = err.flush();
        return;
    }
    if p.context.as_ref().is_some_and(|c| c.target.is_some()) {
        let _ = writeln!(err, "{q}?{q:#} {}", p.summary);
    } else {
        let _ = writeln!(
            err,
            "{q}?{q:#} {} wants {action} {}",
            caller_label(&p.caller),
            short_json(&p.input, 160)
        );
        if let Some(context) = &p.context {
            let d = dim();
            let _ = writeln!(
                err,
                "  {d}asked by {}: {}{d:#}",
                context.rule, context.reason
            );
        }
    }
    let session = match (p.grantable, p.grant_scope.as_deref()) {
        (false, _) => String::new(),
        (true, None) => "[s]ession / ".to_owned(),
        (true, Some(scope)) => format!("[s]ession for {scope} / "),
    };
    let _ = write!(err, "{q}Allow {action}?{q:#} [y]es once / {session}[n]o: ");
    let _ = err.flush();
}

/// An answer to the approval prompt: `y`/`yes`, `s`/`session`, `n`/`no`.
pub fn parse_answer(line: &str) -> Option<ApprovalDecision> {
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" | "o" | "once" => Some(ApprovalDecision::AllowOnce),
        "s" | "session" => Some(ApprovalDecision::AllowSession),
        "n" | "no" | "d" | "deny" => Some(ApprovalDecision::Deny),
        _ => None,
    }
}

/// Invokes `action` with `input` as the CLI ([`CliApp::caller`]).
pub async fn invoke<E: WireEvent>(
    app: &CliApp,
    backend: &dyn Backend<Event = E>,
    action: &str,
    input: Value,
) -> Result<Value, ActionError> {
    backend
        .invoke(Invocation::new(action, input, app.caller()))
        .await
}

/// `approval.respond` as the CLI.
pub async fn respond<E: WireEvent>(
    app: &CliApp,
    backend: &dyn Backend<Event = E>,
    approval_id: &str,
    decision: ApprovalDecision,
    reason: Option<&str>,
) -> Result<Value, ActionError> {
    let mut input = json!({ "approval_id": approval_id, "decision": decision });
    if let Some(reason) = reason {
        input["reason"] = json!(reason);
    }
    invoke(app, backend, "approval.respond", input).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers() {
        assert_eq!(parse_answer("Y"), Some(ApprovalDecision::AllowOnce));
        assert_eq!(parse_answer(" s "), Some(ApprovalDecision::AllowSession));
        assert_eq!(parse_answer("no"), Some(ApprovalDecision::Deny));
        assert_eq!(parse_answer("maybe"), None);
    }

    #[test]
    fn shortens_on_char_boundaries() {
        assert_eq!(shorten("héllo wörld", 6), "héllo…");
        assert_eq!(shorten("a\nb", 10), "a b");
        assert_eq!(short_json(&json!({}), 10), "");
        assert_eq!(short_json(&json!({"a": 1}), 40), r#"{"a":1}"#);
    }
}
