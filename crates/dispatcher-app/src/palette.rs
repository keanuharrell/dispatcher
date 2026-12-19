//! The command palette (ARCHITECTURE.md §7): every registry action plus a few
//! UI-only commands, behind a fuzzy filter.
//!
//! The palette itself (view, filtering, the input skeleton) is the Windlass
//! shell's ([`windlass_ui::palette`]); this module gives it Dispatcher's
//! entries and infers action inputs from what the window shows.

use dispatcher_core::action::ActionSpec;
use serde_json::{Map, Value};

pub use windlass_ui::palette::{Inferred, skeleton};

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

/// A palette row running a [`PaletteCommand`].
pub type PaletteEntry = windlass_ui::palette::PaletteEntry<PaletteCommand>;

/// The palette view, over [`PaletteCommand`]s.
pub type Palette = windlass_ui::palette::Palette<PaletteCommand>;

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
    .map(|(title, command)| PaletteEntry::ui(title, PaletteCommand::Ui(command)));
    let registry = specs
        .iter()
        .filter(|spec| show_agent || !spec.id.as_str().starts_with("agent."))
        .map(|spec| PaletteEntry::action(spec, PaletteCommand::Registry(spec.id.to_string())));
    ui.chain(registry).collect()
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

#[cfg(test)]
mod tests {
    use serde_json::json;
    use windlass_ui::palette::filter;

    use super::*;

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
