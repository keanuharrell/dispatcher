//! The command palette: entries behind a fuzzy filter.
//!
//! The app gives the entries: usually every registry action
//! ([`PaletteEntry::action`]) plus a few UI-only commands of its own, which
//! agents can't call. `C` is the app's command type; the palette hands the
//! chosen entry back in [`PaletteChosen`].
//!
//! The filtering and the input skeleton are pure functions; the view only
//! feeds them and renders gpui-component's `Command` list.

use gpui::{
    AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render,
    Styled as _, Window, div,
};
use serde_json::{Map, Value};
use windlass_core::{action::ActionSpec, text::effect_word};

use crate::ui::{self, ActiveTheme as _, Command, CommandItem, CommandState, Sizable as _};

/// One palette row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteEntry<C> {
    pub title: String,
    /// The action id (or "ui"), shown next to the title and searched too.
    pub detail: String,
    /// "read", "write", "external" or "ui".
    pub effect: &'static str,
    pub command: C,
}

impl<C> PaletteEntry<C> {
    /// The entry of a registry action: its title, id and side effect.
    pub fn action(spec: &ActionSpec, command: C) -> Self {
        Self {
            title: spec.title.clone(),
            detail: spec.id.to_string(),
            effect: effect_word(spec.side_effect),
            command,
        }
    }

    /// A UI-only command (not a registry action).
    pub fn ui(title: impl Into<String>, command: C) -> Self {
        Self {
            title: title.into(),
            detail: "ui".to_owned(),
            effect: "ui",
            command,
        }
    }
}

/// Scores `text` against `query` as a case-insensitive subsequence match:
/// `None` if some query character is missing. Consecutive matches and
/// matches at word starts score higher. An empty query matches everything.
pub fn fuzzy_score(query: &str, text: &str) -> Option<i64> {
    let text: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    let mut score = 0i64;
    let mut pos = 0usize;
    let mut prev: Option<usize> = None;
    for q in query.chars().flat_map(char::to_lowercase) {
        if q.is_whitespace() {
            continue;
        }
        let found = text[pos..].iter().position(|c| *c == q)? + pos;
        score += 1;
        if prev.is_some_and(|p| p + 1 == found) {
            score += 5;
        }
        if found == 0 || !text[found - 1].is_alphanumeric() {
            score += 3;
        }
        // Earlier matches rank a little higher.
        score -= i64::try_from(found - pos).unwrap_or(i64::MAX).min(3);
        prev = Some(found);
        pos = found + 1;
    }
    Some(score)
}

/// Indices of the entries matching `query`, best first; ties keep their
/// order.
pub fn filter<C>(entries: &[PaletteEntry<C>], query: &str) -> Vec<usize> {
    let mut scored: Vec<(i64, usize)> = entries
        .iter()
        .enumerate()
        .filter_map(|(ix, e)| {
            let title = fuzzy_score(query, &e.title);
            let detail = fuzzy_score(query, &e.detail);
            title.max(detail).map(|score| (score, ix))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, ix)| ix).collect()
}

/// An input inferred from what the app knows, and the required fields it
/// lacks.
#[derive(Clone, Debug, PartialEq)]
pub struct Inferred {
    pub input: Map<String, Value>,
    pub missing: Vec<String>,
}

/// The JSON the input dialog starts with: the inferred fields plus a
/// placeholder of the right type for every missing required field.
pub fn skeleton(schema: &Value, inferred: &Inferred) -> Value {
    let mut input = inferred.input.clone();
    for name in &inferred.missing {
        let ty = schema
            .pointer(&format!("/properties/{name}/type"))
            .map(|t| match t {
                // `["string", "null"]` and the like: the first non-null type.
                Value::Array(types) => types
                    .iter()
                    .filter_map(Value::as_str)
                    .find(|t| *t != "null")
                    .unwrap_or("null")
                    .to_owned(),
                other => other.as_str().unwrap_or("null").to_owned(),
            });
        let placeholder = match ty.as_deref() {
            Some("string") => Value::String(String::new()),
            Some("integer" | "number") => Value::from(0),
            Some("boolean") => Value::Bool(false),
            Some("array") => Value::Array(Vec::new()),
            Some("object") => Value::Object(Map::new()),
            _ => Value::Null,
        };
        input.insert(name.clone(), placeholder);
    }
    Value::Object(input)
}

/// Emitted when the user confirms an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteChosen<C>(pub PaletteEntry<C>);

pub struct Palette<C> {
    entries: Vec<PaletteEntry<C>>,
    query: String,
    filtered: Vec<usize>,
    state: Entity<CommandState>,
}

impl<C: Clone + 'static> EventEmitter<PaletteChosen<C>> for Palette<C> {}

impl<C> std::fmt::Debug for Palette<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Palette")
            .field("entries", &self.entries.len())
            .field("query", &self.query)
            .finish_non_exhaustive()
    }
}

impl<C: Clone + 'static> Palette<C> {
    pub fn new(entries: Vec<PaletteEntry<C>>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filtered = filter(&entries, "");
        Self {
            entries,
            query: String::new(),
            filtered,
            state: cx.new(|cx| CommandState::new(window, cx)),
        }
    }

    pub fn state(&self) -> &Entity<CommandState> {
        &self.state
    }

    fn set_query(&mut self, query: &str, cx: &mut Context<Self>) {
        query.clone_into(&mut self.query);
        self.filtered = filter(&self.entries, query);
        cx.notify();
    }
}

impl<C: Clone + 'static> Render for Palette<C> {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let items = self.filtered.iter().filter_map(|ix| {
            let entry = self.entries.get(*ix)?;
            let (title, detail, effect) = (entry.title.clone(), entry.detail.clone(), entry.effect);
            Some(
                CommandItem::new()
                    .label(entry.title.clone())
                    .child(move |_, _| {
                        ui::h_flex()
                            .w_full()
                            .gap_2()
                            .text_sm()
                            .child(div().flex_1().truncate().child(title.clone()))
                            .child(div().text_xs().text_color(muted).child(detail.clone()))
                            .child(
                                div()
                                    .w(gpui::px(56.))
                                    .text_xs()
                                    .text_color(muted)
                                    .child(effect),
                            )
                    }),
            )
        });
        let query_owner = cx.weak_entity();
        let confirm_owner = cx.weak_entity();
        Command::new(&self.state)
            .large()
            .bordered(false)
            .filterable(false)
            .placeholder("Run an action…")
            .on_query(move |query, _, cx| {
                query_owner
                    .update(cx, |this, cx| this.set_query(query, cx))
                    .ok();
            })
            .on_confirm(move |ix, _, cx| {
                confirm_owner
                    .update(cx, |this, cx| {
                        let entry = this
                            .filtered
                            .get(ix.row)
                            .and_then(|i| this.entries.get(*i))
                            .cloned();
                        if let Some(entry) = entry {
                            cx.emit(PaletteChosen(entry));
                        }
                    })
                    .ok();
            })
            .items(items)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn entry(title: &str, detail: &str) -> PaletteEntry<String> {
        PaletteEntry {
            title: title.into(),
            detail: detail.into(),
            effect: "read",
            command: detail.into(),
        }
    }

    #[test]
    fn fuzzy_matches_subsequences_case_insensitively() {
        assert!(fuzzy_score("sr", "Send Request").is_some());
        assert!(fuzzy_score("SEND", "send request").is_some());
        assert!(fuzzy_score("xyz", "Send Request").is_none());
        assert_eq!(fuzzy_score("", "anything"), Some(0));
        // Word starts and runs beat scattered letters.
        let start = fuzzy_score("req", "Send Request").unwrap_or_default();
        let scattered = fuzzy_score("req", "rope eq").unwrap_or_default();
        assert!(start > scattered, "{start} vs {scattered}");
    }

    #[test]
    fn filter_ranks_and_searches_ids() {
        let entries = vec![
            entry("Open Workspace", "workspace.open"),
            entry("Send Request", "request.send"),
            entry("Get Response", "response.get"),
        ];
        assert_eq!(filter(&entries, ""), [0, 1, 2]);
        assert_eq!(filter(&entries, "send"), [1]);
        assert_eq!(filter(&entries, "response.g"), [2]);
        assert_eq!(filter(&entries, "zzz"), Vec::<usize>::new());
        // "re" matches all three; the word-start match wins.
        assert_eq!(filter(&entries, "res").first(), Some(&2));
    }

    #[test]
    fn missing_fields_get_a_typed_skeleton() {
        let schema = json!({
            "type": "object",
            "properties": {
                "workspace": { "type": ["string", "null"] },
                "name": { "type": "string" },
                "count": { "type": "integer" },
                "patch": { "type": "object" },
            },
            "required": ["name", "count", "patch"],
        });
        let inferred = Inferred {
            input: json!({ "workspace": "acme" })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            missing: vec!["name".into(), "count".into(), "patch".into()],
        };
        assert_eq!(
            skeleton(&schema, &inferred),
            json!({ "workspace": "acme", "name": "", "count": 0, "patch": {} })
        );
    }
}
