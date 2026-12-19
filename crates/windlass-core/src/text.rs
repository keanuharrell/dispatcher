//! Text shown to people in prompts and errors: escaping what callers and
//! files control, and naming callers and side effects.

use crate::action::{Caller, SideEffect};

/// Escapes control and bidirectional-formatting characters (so a prompt
/// can't be rewritten by what it shows) and cuts `text` to `max`
/// characters.
pub fn sanitize(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    for c in text.chars() {
        let piece = if c.is_control() || is_bidi(c) || is_invisible(c) {
            format!("\\u{{{:x}}}", c as u32)
        } else {
            c.to_string()
        };
        count += piece.chars().count();
        if count > max {
            out.push('…');
            return out;
        }
        out.push_str(&piece);
    }
    out
}

/// Characters that render as nothing (or as a line break) and could hide
/// or split text: line and paragraph separators, zero-width characters,
/// word joiner, BOM, soft hyphen.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}' | '\u{2028}' | '\u{2029}' | '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}'
    )
}

fn is_bidi(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `MCP client "claude-code"`, `Agent session "s1"`. Names are the
/// caller's own (an MCP client declares its name), so they are escaped and
/// cut for display. A product names its own windows through
/// [`Product::caller_label`](crate::Product::caller_label).
pub fn caller_label(caller: &Caller) -> String {
    let clean = |s: &str| sanitize(s, 60);
    match caller {
        Caller::Agent { session } => format!("Agent session {:?}", clean(session)),
        Caller::Mcp { client } => format!("MCP client {:?}", clean(client)),
        Caller::Ui { client } => format!("Window {:?}", clean(client)),
        Caller::Cli { client } => format!("CLI {:?}", clean(client)),
        Caller::AgentCli { harness } => format!("{} (via the CLI)", harness_name(harness)),
    }
}

/// A harness id as people call it: `claude-code` is `Claude Code`. Ids
/// we don't know are shown escaped and cut, in quotes.
pub fn harness_name(harness: &str) -> String {
    match harness {
        "claude-code" => "Claude Code".to_owned(),
        "codex" => "Codex".to_owned(),
        "grok" => "Grok Build".to_owned(),
        "cursor" => "Cursor".to_owned(),
        "gemini-cli" => "Gemini CLI".to_owned(),
        "copilot" => "GitHub Copilot".to_owned(),
        "opencode" => "OpenCode".to_owned(),
        "amp" => "Amp".to_owned(),
        "goose" => "Goose".to_owned(),
        "agent" => "A coding agent".to_owned(),
        other => format!("Agent {:?}", sanitize(other, 40)),
    }
}

/// The side effect's word, for prompts.
pub fn effect_word(effect: SideEffect) -> &'static str {
    match effect {
        SideEffect::Read => "read",
        SideEffect::Write => "write",
        SideEffect::External => "external",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_escapes_and_cuts() {
        assert_eq!(sanitize("a\nb\u{202e}c", 100), "a\\u{a}b\\u{202e}c");
        assert_eq!(sanitize("abcdef", 3), "abc…");
        assert_eq!(sanitize("zero\u{200b}width", 100), "zero\\u{200b}width");
    }

    #[test]
    fn callers_are_labelled() {
        assert_eq!(
            caller_label(&Caller::Mcp {
                client: "claude-code".into()
            }),
            "MCP client \"claude-code\""
        );
        assert_eq!(
            caller_label(&Caller::AgentCli {
                harness: "codex".into()
            }),
            "Codex (via the CLI)"
        );
        assert_eq!(harness_name("x\u{7}"), "Agent \"x\\\\u{7}\"");
    }
}
