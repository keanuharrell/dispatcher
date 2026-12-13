//! The command palette (ARCHITECTURE.md §7): every registry action plus a few
//! UI-only commands, behind a fuzzy filter.
//!
//! The filtering and the input inference are pure functions; the view only
//! feeds them and renders gpui-component's `Command` list.

use dispatcher_core::action::{ActionSpec, SideEffect};
use gpui::{
    AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render,
    Styled as _, Window, div,
};
use serde_json::{Map, Value};

use crate::ui::{self, ActiveTheme as _, Command, CommandItem, CommandState, Sizable as _};

/// UI-only commands. They are not registry actions, so agents can't call them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiCommand {
    ToggleSidebar,
    FocusUrl,
    OpenWorkspace,
    ToggleAgentPanel,
    SetApiKey,
    /// `request.from_curl` with the clipboard's text.
    ImportCurlFromClipboard,
    OpenSettings,
    /// The environment editor window.
    EditEnvironments,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteCommand {
    /// A registry action, by id.
    Registry(String),
    Ui(UiCommand),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteEntry {
    pub title: String,
    /// The action id (or "ui"), shown next to the title and searched too.
    pub detail: String,
    /// "read", "write", "external" or "ui".
    pub effect: &'static str,
    pub command: PaletteCommand,
}

/// The palette's entries: UI commands first, then the registry's actions.
/// Without `show_agent` (the built-in agent is parked, ARCHITECTURE.md §14)
/// the agent's UI commands and `agent.*` actions are left out.
pub fn entries(specs: &[ActionSpec], show_agent: bool) -> Vec<PaletteEntry> {
    let ui = [
        ("Open Workspace…", UiCommand::OpenWorkspace),
        ("Settings…", UiCommand::OpenSettings),
        ("Edit Environments…", UiCommand::EditEnvironments),
        ("Toggle Sidebar", UiCommand::ToggleSidebar),
        ("Focus URL", UiCommand::FocusUrl),
        ("Toggle Agent Panel", UiCommand::ToggleAgentPanel),
        ("Set Anthropic API Key…", UiCommand::SetApiKey),
        (
            "Import cURL from Clipboard",
            UiCommand::ImportCurlFromClipboard,
        ),
    ]
    .into_iter()
    .filter(|(_, command)| {
        show_agent || !matches!(command, UiCommand::ToggleAgentPanel | UiCommand::SetApiKey)
    })
    .map(|(title, command)| PaletteEntry {
        title: title.to_owned(),
        detail: "ui".to_owned(),
        effect: "ui",
        command: PaletteCommand::Ui(command),
    });
    let registry = specs
        .iter()
        .filter(|spec| show_agent || !spec.id.as_str().starts_with("agent."))
        .map(|spec| PaletteEntry {
            title: spec.title.clone(),
            detail: spec.id.to_string(),
            effect: match spec.side_effect {
                SideEffect::Read => "read",
                SideEffect::Write => "write",
                SideEffect::External => "external",
            },
            command: PaletteCommand::Registry(spec.id.to_string()),
        });
    ui.chain(registry).collect()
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
pub fn filter(entries: &[PaletteEntry], query: &str) -> Vec<usize> {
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

/// What the UI knows when an action is invoked without input.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputContext {
    pub workspace: Option<String>,
    pub workspace_root: Option<String>,
    pub request_id: Option<String>,
    pub env: Option<String>,
    /// The host of the open request's URL, when it is literal: the
    /// `domain` of `browser.*` actions.
    pub domain: Option<String>,
}

/// The host of `url` when it is written out (no `{{variables}}` in it):
/// `https://App.example.com:8443/x` gives `app.example.com`.
pub fn literal_host(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.contains("{{") {
        return None;
    }
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if host.starts_with('[') {
        host.split_inclusive(']').next()?
    } else {
        host.split(':').next()?
    };
    (!host.is_empty() && url.contains("://")).then(|| host.to_ascii_lowercase())
}

/// An input inferred from context, and the required fields it lacks.
#[derive(Clone, Debug, PartialEq)]
pub struct Inferred {
    pub input: Map<String, Value>,
    pub missing: Vec<String>,
}

/// Fills the properties of `schema` that context answers: `workspace` and,
/// for `request.*` actions, `id`; `request_id`, `env`, `path` (the
/// workspace root), and for `browser.*` actions `domain` (the open
/// request's host). Required properties left unset are listed in `missing`.
pub fn infer_input(action: &str, schema: &Value, cx: &InputContext) -> Inferred {
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let required: Vec<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|r| {
            r.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let mut input = Map::new();
    for name in properties.keys() {
        let value = match name.as_str() {
            "workspace" => cx.workspace.clone(),
            "id" if action.starts_with("request.") => cx.request_id.clone(),
            "request_id" => cx.request_id.clone(),
            "env" => cx.env.clone(),
            "path" => cx.workspace_root.clone(),
            "domain" if action.starts_with("browser.") => cx.domain.clone(),
            _ => None,
        };
        if let Some(value) = value {
            input.insert(name.clone(), Value::String(value));
        }
    }
    let missing = required
        .into_iter()
        .filter(|name| !input.contains_key(name))
        .collect();
    Inferred { input, missing }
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
pub struct PaletteChosen(pub PaletteEntry);

pub struct Palette {
    entries: Vec<PaletteEntry>,
    query: String,
    filtered: Vec<usize>,
    state: Entity<CommandState>,
}

impl EventEmitter<PaletteChosen> for Palette {}

impl Palette {
    pub fn new(entries: Vec<PaletteEntry>, window: &mut Window, cx: &mut Context<Self>) -> Self {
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

impl Render for Palette {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let items = self.filtered.iter().filter_map(|ix| {
            let entry = self.entries.get(*ix)?.clone();
            Some(
                CommandItem::new()
                    .label(entry.title.clone())
                    .child(move |_, _| {
                        ui::h_flex()
                            .w_full()
                            .gap_2()
                            .text_sm()
                            .child(div().flex_1().truncate().child(entry.title.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(entry.detail.clone()),
                            )
                            .child(
                                div()
                                    .w(gpui::px(56.))
                                    .text_xs()
                                    .text_color(muted)
                                    .child(entry.effect),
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

    fn entry(title: &str, detail: &str) -> PaletteEntry {
        PaletteEntry {
            title: title.into(),
            detail: detail.into(),
            effect: "read",
            command: PaletteCommand::Registry(detail.into()),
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
    fn curl_entries() {
        let entries = entries(&[], true);
        let import = entries
            .iter()
            .find(|e| e.title == "Import cURL from Clipboard")
            .map(|e| e.command.clone());
        assert_eq!(
            import,
            Some(PaletteCommand::Ui(UiCommand::ImportCurlFromClipboard))
        );
        assert_eq!(
            filter(&entries, "curl")
                .first()
                .map(|ix| &entries[*ix].title),
            Some(&"Import cURL from Clipboard".to_owned())
        );
    }

    #[test]
    fn agent_entries_only_when_shown() {
        let has_agent = |show| {
            entries(&[], show)
                .iter()
                .any(|e| e.command == PaletteCommand::Ui(UiCommand::ToggleAgentPanel))
        };
        assert!(has_agent(true));
        assert!(!has_agent(false));
    }

    #[test]
    fn infers_workspace_and_selection() {
        let schema = json!({
            "type": "object",
            "properties": { "workspace": {}, "id": {}, "env": {}, "vars": {} },
            "required": ["id"],
        });
        let cx = InputContext {
            workspace: Some("acme".into()),
            request_id: Some("users/list".into()),
            env: Some("dev".into()),
            ..InputContext::default()
        };
        let inferred = infer_input("request.send", &schema, &cx);
        assert!(inferred.missing.is_empty());
        assert_eq!(
            Value::Object(inferred.input),
            json!({ "workspace": "acme", "id": "users/list", "env": "dev" })
        );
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
        let cx = InputContext {
            workspace: Some("acme".into()),
            ..InputContext::default()
        };
        let inferred = infer_input("request.create", &schema, &cx);
        assert_eq!(inferred.missing, ["name", "count", "patch"]);
        assert_eq!(
            skeleton(&schema, &inferred),
            json!({ "workspace": "acme", "name": "", "count": 0, "patch": {} })
        );
    }

    #[test]
    fn browser_domains_come_from_the_open_request() {
        assert_eq!(
            literal_host("https://App.example.com:8443/x?y").as_deref(),
            Some("app.example.com")
        );
        assert_eq!(literal_host("http://[::1]:8080/").as_deref(), Some("[::1]"));
        assert_eq!(literal_host("{{base_url}}/users"), None);
        assert_eq!(literal_host("https://{{host}}/users"), None);
        let schema = json!({ "properties": { "domain": {} }, "required": ["domain"] });
        let cx = InputContext {
            domain: Some("example.com".into()),
            ..InputContext::default()
        };
        assert!(
            infer_input("browser.in_page.allow", &schema, &cx)
                .missing
                .is_empty()
        );
        assert_eq!(infer_input("other.x", &schema, &cx).missing, ["domain"]);
    }

    #[test]
    fn id_is_only_inferred_for_request_actions() {
        let schema = json!({ "properties": { "id": {} }, "required": ["id"] });
        let cx = InputContext {
            request_id: Some("health".into()),
            ..InputContext::default()
        };
        assert!(infer_input("request.get", &schema, &cx).missing.is_empty());
        assert_eq!(infer_input("job.get", &schema, &cx).missing, ["id"]);
    }
}
