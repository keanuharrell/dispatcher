//! What the Settings window reads, as plain data: action outputs it decodes
//! (only the fields it shows), and pure helpers it is tested through. No
//! GPUI types.

use serde::Deserialize;

/// `browser.host.status`, the fields Settings shows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct HostStatus {
    pub supported: bool,
    pub can_install: bool,
    pub wrapper_path: Option<String>,
    pub wrapper_installed: bool,
    pub wrapper_exe: Option<String>,
    pub dispatch_exe: Option<String>,
    #[serde(default)]
    pub install_problem: Option<String>,
    pub browsers: Vec<HostBrowser>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct HostBrowser {
    pub browser: String,
    pub label: String,
    pub detected: bool,
    pub manifest_path: String,
    pub installed: bool,
    pub needs_repair: bool,
    #[serde(default)]
    pub problem: Option<String>,
}

impl HostBrowser {
    /// One word for the browser's row.
    pub fn state(&self) -> &'static str {
        match (self.installed, self.needs_repair, self.detected) {
            (true, true, _) => "needs repair",
            (true, false, _) => "installed",
            (false, _, true) => "not installed",
            (false, _, false) => "browser not found",
        }
    }
}

/// `browser.status`, the fields Settings shows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct BrowserStatus {
    pub connected: bool,
    #[serde(default)]
    pub peers: Vec<BrowserPeer>,
    #[serde(default)]
    pub hint: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct BrowserPeer {
    pub version: String,
    pub user_agent: String,
}

/// `browser.domains`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Domains {
    pub config_path: Option<String>,
    pub domains: Vec<DomainEntry>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct DomainEntry {
    pub domain: String,
    pub cookies: bool,
    pub in_page: bool,
    pub impersonate: bool,
    /// `ask` or `allow`.
    pub agents: String,
    #[serde(default)]
    pub page_auth: bool,
}

/// One per-domain permission Settings can revoke.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    /// Shown on the chip.
    pub label: &'static str,
    /// The action that revokes it.
    pub revoke: &'static str,
}

impl DomainEntry {
    /// The permissions this domain has, each with its revoke action.
    pub fn grants(&self) -> Vec<Grant> {
        let all = [
            (self.cookies, "cookie sync", "browser.cookies.revoke"),
            (self.in_page, "in-page sends", "browser.in_page.revoke"),
            (
                self.impersonate,
                "impersonation",
                "browser.impersonate.revoke",
            ),
            (
                self.agents == "allow",
                "agent access",
                "browser.agents.revoke",
            ),
            (self.page_auth, "page auth", "browser.page_auth.revoke"),
        ];
        all.into_iter()
            .filter(|(on, _, _)| *on)
            .map(|(_, label, revoke)| Grant { label, revoke })
            .collect()
    }
}

/// `mcp.servers`, the fields Settings shows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct McpServers {
    pub config_path: Option<String>,
    pub servers: Vec<McpServer>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct McpServer {
    pub name: String,
    #[serde(default)]
    pub kind: Option<String>,
    /// `disabled`, `connecting`, `ready` or `failed`.
    pub status: String,
    #[serde(default)]
    pub error: Option<String>,
    pub tool_count: usize,
}

/// The coding agents ("harnesses") Settings has config snippets for, with
/// the `dispatch mcp config --client` value each maps to. The CLI owns the
/// config formats; the app only shows what it prints.
pub const HARNESSES: [(&str, &str); 6] = [
    ("Claude Code", "claude-code"),
    ("Codex", "codex"),
    ("Grok Build", "grok"),
    ("Cursor", "cursor"),
    ("VS Code", "vscode"),
    ("Other (JSON)", "generic"),
];

/// `text` with every bearer token replaced by dots, for display. Copying
/// uses the original.
pub fn mask_bearer(text: &str) -> String {
    const MARK: &str = "Bearer ";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(MARK) {
        let (before, after) = rest.split_at(at + MARK.len());
        out.push_str(before);
        let end = after
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
            .unwrap_or(after.len());
        if end > 0 {
            out.push_str("••••••••");
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// `1h 2m`, `4m 5s`, `6s`.
pub fn uptime(ms: u64) -> String {
    let secs = ms / 1000;
    let (d, h, m, s) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60, secs % 60);
    match (d, h, m) {
        (0, 0, 0) => format!("{s}s"),
        (0, 0, _) => format!("{m}m {s}s"),
        (0, _, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

/// A caller as a short phrase: `Agent · <session>`, `MCP client · <name>`.
pub fn caller_label(caller: &dispatcher_core::action::Caller) -> String {
    use dispatcher_core::action::Caller;
    match caller {
        Caller::Agent { session } => format!("Agent · {session}"),
        Caller::Mcp { client } => format!("MCP client · {client}"),
        Caller::Ui { client } => format!("App · {client}"),
        Caller::Cli { client } => format!("CLI · {client}"),
        Caller::AgentCli { harness } => format!(
            "{} · via the CLI",
            dispatcher_core::policy::harness_name(harness)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_bearer_tokens_only() {
        let snippet = "claude mcp add --transport http dispatcher http://127.0.0.1:7377/mcp --header 'Authorization: Bearer abc123'\n\n{\"headers\": {\"Authorization\": \"Bearer abc123\"}}";
        let masked = mask_bearer(snippet);
        assert!(!masked.contains("abc123"), "{masked}");
        assert_eq!(masked.matches("Bearer ••••••••").count(), 2);
        assert!(masked.contains("http://127.0.0.1:7377/mcp"));
        assert_eq!(mask_bearer("no token here"), "no token here");
    }

    #[test]
    fn domain_grants_map_to_revoke_actions() {
        let entry = DomainEntry {
            domain: "app.test".into(),
            cookies: true,
            agents: "allow".into(),
            ..DomainEntry::default()
        };
        let grants = entry.grants();
        assert_eq!(
            grants.iter().map(|g| g.revoke).collect::<Vec<_>>(),
            ["browser.cookies.revoke", "browser.agents.revoke"]
        );
    }

    #[test]
    fn formats_uptime() {
        assert_eq!(uptime(6_000), "6s");
        assert_eq!(uptime(245_000), "4m 5s");
        assert_eq!(uptime(3_723_000), "1h 2m");
        assert_eq!(uptime(90_000_000), "1d 1h");
    }

    #[test]
    fn host_browser_states() {
        let mut b = HostBrowser {
            detected: true,
            ..HostBrowser::default()
        };
        assert_eq!(b.state(), "not installed");
        b.installed = true;
        assert_eq!(b.state(), "installed");
        b.needs_repair = true;
        assert_eq!(b.state(), "needs repair");
    }
}
