//! [`BrowserPolicy`]: browser sessions always need the user's approval
//! unless a per-domain policy allows (ARCHITECTURE.md §8c, "Policy and
//! audit"; §9).

use std::fmt;
use std::sync::{Arc, OnceLock};

use dispatcher_core::action::{ActionSpec, ApprovalPolicy, Caller, Decision, Resolvers};
use dispatcher_core::policy::{
    RequestTarget, TargetCheck, TargetCheckExt, caller_label, resolve_send, sanitize,
};
use dispatcher_core::state::{CaptureStore, Workspaces};
use dispatcher_core::{CookieSource, RequestId, SendMode};
use serde_json::Value;

use crate::bridge::BrowserBridge;
use crate::browse::PAGE_ACTIONS;
use crate::cdp::session::host_of;
use crate::config::{AgentAccess, normalize_domain};

/// Consent actions only the user may run.
pub const USER_ONLY_ACTIONS: &[&str] = &[
    "browser.cookies.allow",
    "browser.in_page.allow",
    "browser.impersonate.allow",
    "browser.agents.allow",
    "browser.page_auth.allow",
    "browser.host.install",
    "browser.host.uninstall",
];

/// Reads only the user may run: raw captures can hold credentials the
/// masking doesn't recognize (a custom header, a token in a body or URL
/// path). Agents and MCP clients get `browser.capture.groups`, a summary
/// without header values, query values or bodies.
pub const USER_ONLY_READS: &[&str] = &["browser.captures"];

/// Browser actions that touch the browser session: always asked for agents
/// and MCP clients unless every domain involved allows agents.
pub const SESSION_ACTIONS: &[&str] = &[
    "browser.capture.start",
    "browser.capture.groups",
    "browser.capture.save",
    "browser.capture.import",
    "browser.cookies.sync",
];

/// Wraps the host's policy. `Ui` and `Cli` callers go straight to it; for
/// agents and MCP clients:
///
/// - [`USER_ONLY_ACTIONS`] are denied;
/// - [`SESSION_ACTIONS`], in-page `request.send` and `request.send` with
///   `cookies = "browser"` are asked (even when a user rule would allow
///   them), unless every domain they name has
///   `agents = "allow"`, which allows them;
/// - the agent browsing actions (`browser.navigate`, page actions,
///   `browser.eval`) are decided per host of the Dispatcher browser session
///   (ARCHITECTURE.md §8d), with scoped or non-grantable approvals.
///
/// A `deny` from the inner policy always wins.
pub struct BrowserPolicy {
    inner: Arc<dyn ApprovalPolicy>,
    bridge: Arc<BrowserBridge>,
    workspaces: OnceLock<Arc<Workspaces>>,
    captures: OnceLock<Arc<CaptureStore>>,
}

impl fmt::Debug for BrowserPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserPolicy").finish_non_exhaustive()
    }
}

/// What `request.send`'s saved request says.
struct Saved {
    mode: SendMode,
    cookies: CookieSource,
    url: String,
}

/// What the policy found out about an invocation.
enum Target {
    /// Not a browser-session action: the inner policy decides.
    Other,
    /// Touches the browser session on these hosts (`None`: unknown).
    Session(Option<Vec<String>>),
    /// A `request.send` that uses the browser session on these hosts
    /// (`None`: unknown). `vouched`: the host is a literal in the saved
    /// request file, or every byte of it came from the environment's own
    /// vars; only then may a per-site `agents = "allow"` skip the prompt.
    Send(Option<Vec<String>>, bool),
}

impl BrowserPolicy {
    pub fn new(inner: Arc<dyn ApprovalPolicy>, bridge: Arc<BrowserBridge>) -> Self {
        Self {
            inner,
            bridge,
            workspaces: OnceLock::new(),
            captures: OnceLock::new(),
        }
    }

    /// Lets the policy resolve `{{variables}}` a `run` captured, as
    /// request.send will (`resolve_send`'s run-var layer). Without it, a
    /// run-var-shaped host is unknown, so asked.
    pub fn with_captures(self, captures: Arc<CaptureStore>) -> Self {
        let _ = self.captures.set(captures);
        self
    }

    /// Lets the policy look up a request's mode and URL for `request.send`.
    /// Without it, in-page sends are only recognized by `overrides.mode`.
    pub fn with_workspaces(self, workspaces: Arc<Workspaces>) -> Self {
        let _ = self.workspaces.set(workspaces);
        self
    }

    fn target(&self, id: &str, input: &Value, resolved: Option<&RequestTarget>) -> Target {
        if id == "request.send" {
            return self.send_target(input, resolved);
        }
        if !SESSION_ACTIONS.contains(&id) {
            return Target::Other;
        }
        let mut hosts = Vec::new();
        if let Some(domain) = input.get("domain").and_then(Value::as_str) {
            hosts.push(domain.to_owned());
        }
        if let Some(site) = input.get("site").and_then(Value::as_str) {
            hosts.push(site.to_owned());
        }
        if let Some(domains) = input.get("domains").and_then(Value::as_array) {
            hosts.extend(domains.iter().filter_map(Value::as_str).map(str::to_owned));
        }
        // browser.capture.import's group keys: `GET https://host/path`.
        if let Some(groups) = input.get("groups").and_then(Value::as_array)
            && input.get("site").is_none()
        {
            for key in groups.iter().filter_map(Value::as_str) {
                match key
                    .split_once(' ')
                    .and_then(|(_, url)| url::Url::parse(url).ok())
                    .and_then(|u| u.host_str().map(str::to_owned))
                {
                    Some(host) => hosts.push(host),
                    None => return Target::Session(None),
                }
            }
        }
        if let Some(capture) = input.get("capture_id").and_then(Value::as_str) {
            match self
                .bridge
                .with_captures(|c| c.get(capture).map(|c| c.host.clone()))
            {
                Some(host) => hosts.push(host),
                None => return Target::Session(None),
            }
        }
        let hosts: Option<Vec<String>> = hosts.iter().map(|h| normalize_domain(h).ok()).collect();
        match hosts {
            // No domain named: every site.
            Some(hosts) if hosts.is_empty() => Target::Session(None),
            other => Target::Session(other),
        }
    }

    /// `request.send`: does the request (after `overrides`) use the browser
    /// session (in-page, or browser cookies), and on which host? A
    /// templated URL's host comes from the resolved target (`{{base_url}}`
    /// from the environment), when the inner policy worked it out.
    fn send_target(&self, input: &Value, resolved: Option<&RequestTarget>) -> Target {
        let overrides = input.get("overrides");
        let inline = input.get("request");
        let override_mode = overrides
            .and_then(|o| o.get("mode"))
            .and_then(|m| serde_json::from_value::<SendMode>(m.clone()).ok());
        let override_cookies = overrides
            .and_then(|o| o.get("cookies"))
            .and_then(|m| serde_json::from_value::<CookieSource>(m.clone()).ok());
        let override_url = overrides
            .and_then(|o| o.get("url"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        // An inline request is the caller's: its mode, cookies and URL count
        // like overrides.
        let inline_mode = inline
            .and_then(|r| r.get("mode"))
            .and_then(|m| serde_json::from_value::<SendMode>(m.clone()).ok());
        let inline_cookies = inline
            .and_then(|r| r.get("cookies"))
            .and_then(|m| serde_json::from_value::<CookieSource>(m.clone()).ok());
        let inline_url = inline
            .and_then(|r| r.get("url"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let saved = self.saved_request(input);
        let mode = override_mode
            .or(inline_mode)
            .or_else(|| saved.as_ref().map(|s| s.mode));
        let cookies = override_cookies
            .or(inline_cookies)
            .or_else(|| saved.as_ref().map(|s| s.cookies));
        let session = mode == Some(SendMode::InPage) || cookies == Some(CookieSource::Browser);
        if !session {
            // Unknown mode or cookies (request not loaded): the inner policy
            // decides, and request.send and the transport still enforce
            // consent per domain.
            return Target::Other;
        }
        let from_caller = override_url.is_some() || inline_url.is_some();
        let url = override_url.or(inline_url).or_else(|| saved.map(|s| s.url));
        let literal = url
            .as_deref()
            .filter(|u| !u.contains("{{"))
            .and_then(|u| url::Url::parse(u).ok())
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase));
        let (host, vouched) = match literal {
            Some(host) => (Some(host), !from_caller),
            None => match resolved {
                Some(t) => (
                    t.host.clone(),
                    !from_caller && t.host_from_environment && !t.host_from_caller,
                ),
                None => (None, false),
            },
        };
        Target::Send(host.map(|h| vec![h]), vouched)
    }

    fn saved_request(&self, input: &Value) -> Option<Saved> {
        let workspaces = self.workspaces.get()?;
        let id: RequestId = input.get("id")?.as_str()?.parse().ok()?;
        let selector = input.get("workspace").and_then(Value::as_str);
        let handle = workspaces.resolve(selector).ok()?;
        let ws = handle.read();
        let (request, _) = ws.request(&id)?;
        Some(Saved {
            mode: request.mode,
            cookies: request.cookies,
            url: request.url.clone(),
        })
    }

    /// The agent browsing actions (ARCHITECTURE.md §8d, "Policy"); `None`
    /// for other actions.
    fn browse(&self, who: &str, id: &str, input: &Value) -> Option<Decision> {
        let cdp = self.bridge.cdp();
        let selector = input.get("session").and_then(Value::as_str);
        let where_ = match cdp.get(selector) {
            Ok(s) => format!("Dispatcher browser session {}", s.id()),
            Err(_) => "the Dispatcher browser".to_owned(),
        };
        match id {
            "browser.navigate" => {
                let url = input.get("url").and_then(Value::as_str).unwrap_or_default();
                // Not a web URL: the handler refuses it.
                let host = host_of(url)?;
                if cdp.host_allowed(selector, &host) {
                    return Some(Decision::Allow);
                }
                Some(Decision::AskScoped {
                    prompt: format!(
                        "{who} wants to open {url} in {where_}. Allowing lets it read and act on \
                         {host} pages in that session."
                    ),
                    scope: Some(host),
                })
            }
            "browser.eval" => {
                let page = cdp
                    .get(selector)
                    .ok()
                    .map(|s| s.info().url)
                    .unwrap_or_default();
                let expression = input
                    .get("expression")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let short: String = expression.chars().take(300).collect();
                Some(Decision::AskScoped {
                    prompt: format!(
                        "{who} wants to run JavaScript in {where_} (page {page}): {short}"
                    ),
                    scope: None,
                })
            }
            id if PAGE_ACTIONS.contains(&id) => match cdp.page_access(selector) {
                // No session, or a blank page: nothing to protect; the
                // handler reports what's wrong.
                None => Some(Decision::Allow),
                Some((_, _, true)) => Some(Decision::Allow),
                Some((session, host, false)) => Some(Decision::Deny(format!(
                    "the page in browser session {session} is on {host}, which {who} has not been \
                     approved for: call browser.navigate with that page's URL to ask the user"
                ))),
            },
            _ => None,
        }
    }

    fn agents_allowed(&self, hosts: &[String]) -> bool {
        let config = self.bridge.config().get();
        !hosts.is_empty()
            && hosts
                .iter()
                .all(|h| config.settings_for_host(h).agents == AgentAccess::Allow)
    }
}

impl ApprovalPolicy for BrowserPolicy {
    fn check(&self, caller: &Caller, spec: &ActionSpec, input: &Value) -> Decision {
        self.check_with_target(caller, spec, input).0
    }

    fn check_with_target(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
    ) -> (Decision, TargetCheck) {
        let (inner, target) = self.inner.check_with_target(caller, spec, input);
        self.finish(caller, spec, input, inner, target)
    }

    fn decide(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
        target: TargetCheck,
    ) -> (Decision, TargetCheck) {
        let (inner, target) = self.inner.decide(caller, spec, input, target);
        self.finish(caller, spec, input, inner, target)
    }

    /// The inner policy's resolvers.
    fn resolvers(&self) -> Resolvers {
        self.inner.resolvers()
    }
}

impl BrowserPolicy {
    /// This policy's decision and target, given the inner policy's.
    fn finish(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
        inner: Decision,
        mut target: TargetCheck,
    ) -> (Decision, TargetCheck) {
        // The inner policy may not resolve requests (no workspaces): work
        // out the target here, from plain variables only, and hand it to
        // request.send as the one decided on (its re-check compares).
        if spec.id.as_str() == "request.send"
            && target.request().is_none_or(|t| t.host.is_none())
            && let Some(resolved) = self.workspaces.get().and_then(|ws| {
                resolve_send(Some(ws), self.captures.get().map(|c| &**c), input).target
            })
        {
            target = TargetCheck::Resolved(resolved.into());
        }
        (
            self.decide(caller, spec, input, inner, target.request()),
            target,
        )
    }
}

impl BrowserPolicy {
    /// This policy's decision, given the inner policy's.
    fn decide(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
        inner: Decision,
        resolved: Option<&RequestTarget>,
    ) -> Decision {
        let who = match caller {
            Caller::Ui { .. } | Caller::Cli { .. } => return inner,
            Caller::Agent { .. } | Caller::Mcp { .. } | Caller::AgentCli { .. } => {
                caller_label(caller)
            }
        };
        let id = spec.id.as_str();
        if USER_ONLY_READS.contains(&id) {
            return Decision::Deny(format!(
                "{who} cannot run {id}: raw captures can hold credentials, so only you can read \
                 them. Use browser.capture.groups (a summary without header values or bodies) and \
                 browser.capture.import to save requests"
            ));
        }
        if USER_ONLY_ACTIONS.contains(&id) {
            return Decision::Deny(format!(
                "{who} cannot run {id}: only you can grant browser access, with `dispatch browser` \
                 or in the Dispatcher app"
            ));
        }
        if matches!(inner, Decision::Deny(_)) {
            return inner;
        }
        if let Some(decision) = self.browse(&who, id, input) {
            return decision;
        }
        match self.target(id, input, resolved) {
            Target::Other => inner,
            Target::Session(Some(hosts)) if self.agents_allowed(&hosts) => Decision::Allow,
            Target::Send(Some(hosts), true) if self.agents_allowed(&hosts) => Decision::Allow,
            Target::Send(hosts, _) => send_prompt(&who, input, resolved, hosts.as_deref()),
            Target::Session(hosts) => {
                let place = match hosts {
                    Some(hosts) => hosts.join(", "),
                    None => "your browser".into(),
                };
                let saves = if matches!(id, "browser.capture.save" | "browser.capture.import") {
                    ". It saves what the browser sent (request bodies, query values and headers; \
                     credentials masked as {{variables}}) into workspace files"
                } else {
                    ""
                };
                Decision::Ask(format!(
                    "{who} wants to run {id} ({}) in your browser session on {place}{saves}",
                    spec.title
                ))
            }
        }
    }
}

/// The approval for a `request.send` that uses the browser session: what
/// is sent where, and that it goes with the user's browser session for the
/// site. "Allow for session" covers that host (and environment and method
/// class) only; an unknown host asks every time.
fn send_prompt(
    who: &str,
    input: &Value,
    resolved: Option<&RequestTarget>,
    hosts: Option<&[String]>,
) -> Decision {
    let in_page = input
        .pointer("/overrides/mode")
        .and_then(Value::as_str)
        .is_some_and(|m| m == "in_page");
    let site = hosts
        .and_then(|h| h.first().cloned())
        .unwrap_or_else(|| "a site not known before sending".to_owned());
    let what = match resolved {
        Some(t) => {
            let env = t
                .environment
                .as_deref()
                .map(|e| format!(" (environment {e})"))
                .unwrap_or_default();
            format!("send {} {}{env}", t.method, t.url)
        }
        None => match input.get("id").and_then(Value::as_str) {
            Some(id) => format!("send request {id}"),
            None => "send a request".to_owned(),
        },
    };
    let how = if in_page {
        "inside your browser tab".to_owned()
    } else {
        "with your browser cookies (synced to the keychain; added inside Dispatcher, never shown to \
         the agent)"
            .to_owned()
    };
    let prompt = sanitize(
        &format!("{who} wants to {what} using your browser session for {site}, {how}."),
        900,
    );
    let scope = match (hosts, resolved) {
        (Some(_), Some(t)) => Some(format!("browser session: {}", t.grant_scope())),
        (Some(h), None) => Some(format!("browser session: {}", h.join(", "))),
        (None, _) => None,
    };
    Decision::AskScoped { prompt, scope }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BrowserConfig, ConfigStore, DomainSettings};
    use dispatcher_core::action::{ActionId, AllowAll, SideEffect};
    use serde_json::json;

    fn spec(id: &str) -> ActionSpec {
        ActionSpec {
            id: ActionId::new(id).unwrap(),
            title: id.into(),
            description: String::new(),
            side_effect: SideEffect::External,
            long_running: false,
            input_schema: json!({"type": "object"}),
            output_schema: json!({}),
        }
    }

    fn policy() -> BrowserPolicy {
        let mut config = BrowserConfig::default();
        config.domains.insert(
            "trusted.dev".into(),
            DomainSettings {
                cookies: true,
                in_page: true,
                impersonate: true,
                agents: AgentAccess::Allow,
                page_auth: false,
            },
        );
        config.domains.insert(
            "bank.com".into(),
            DomainSettings {
                in_page: true,
                ..DomainSettings::default()
            },
        );
        let bridge = BrowserBridge::new(Arc::new(ConfigStore::fixed(config)));
        // AllowAll stands in for a user rule allowing everything.
        BrowserPolicy::new(Arc::new(AllowAll), bridge)
    }

    fn agent() -> Caller {
        Caller::Agent {
            session: "s".into(),
        }
    }

    #[test]
    fn consent_is_user_only() {
        let p = policy();
        for id in USER_ONLY_ACTIONS {
            assert!(matches!(
                p.check(&agent(), &spec(id), &json!({"domain": "trusted.dev"})),
                Decision::Deny(_)
            ));
            let ui = Caller::Ui { client: "w".into() };
            assert_eq!(p.check(&ui, &spec(id), &json!({})), Decision::Allow);
        }
    }

    #[test]
    fn session_actions_are_asked_unless_the_domain_allows_agents() {
        let p = policy();
        let mcp = Caller::Mcp { client: "c".into() };
        let ask = |input: Value| {
            matches!(
                p.check(&mcp, &spec("browser.cookies.sync"), &input),
                Decision::Ask(_)
            )
        };
        assert!(ask(json!({"domain": "bank.com"})));
        assert!(ask(json!({})), "no domain: every site");
        assert!(!ask(json!({"domain": "app.trusted.dev"})));
        assert_eq!(
            p.check(
                &mcp,
                &spec("browser.capture.start"),
                &json!({"domains": ["trusted.dev"]})
            ),
            Decision::Allow
        );
        assert!(matches!(
            p.check(
                &mcp,
                &spec("browser.capture.start"),
                &json!({"domains": ["trusted.dev", "bank.com"]})
            ),
            Decision::Ask(_)
        ));
        // Raw captures are the user's; agents get the grouped summary.
        let Decision::Deny(reason) = p.check(&mcp, &spec("browser.captures"), &json!({})) else {
            panic!("raw captures must be denied to agents");
        };
        assert!(reason.contains("browser.capture.groups"), "{reason}");
        let ui = Caller::Ui { client: "w".into() };
        assert_eq!(
            p.check(&ui, &spec("browser.captures"), &json!({})),
            Decision::Allow
        );
        // The endpoint summary still says which sites you use: asked per
        // site, unless the site allows agents.
        let groups = |input: Value| p.check(&mcp, &spec("browser.capture.groups"), &input);
        assert!(groups(json!({})).is_ask(), "no site: every site");
        assert!(groups(json!({"site": "bank.com"})).is_ask());
        assert_eq!(groups(json!({"site": "trusted.dev"})), Decision::Allow);
        // Importing is asked by the hosts of its site or group keys.
        let import = |input: Value| p.check(&mcp, &spec("browser.capture.import"), &input);
        let Decision::Ask(prompt) = import(json!({})) else {
            panic!("imports are asked");
        };
        assert!(prompt.contains("request bodies"), "{prompt}");
        assert!(matches!(
            import(json!({"site": "bank.com"})),
            Decision::Ask(_)
        ));
        assert_eq!(import(json!({"site": "app.trusted.dev"})), Decision::Allow);
        assert_eq!(
            import(json!({"groups": ["GET https://api.trusted.dev/v1/me"]})),
            Decision::Allow
        );
        assert!(matches!(
            import(
                json!({"groups": ["GET https://api.trusted.dev/v1/me", "GET https://bank.com/x"]})
            ),
            Decision::Ask(_)
        ));
        assert!(matches!(
            p.check(
                &mcp,
                &spec("browser.capture.save"),
                &json!({"capture_id": "c9"})
            ),
            Decision::Ask(_)
        ));
        // Not a session action: the inner policy decides.
        assert_eq!(
            p.check(&mcp, &spec("browser.status"), &json!({})),
            Decision::Allow
        );
    }

    #[test]
    fn in_page_sends_are_asked_by_host() {
        let p = policy();
        let send = |overrides: Value| {
            p.check(
                &agent(),
                &spec("request.send"),
                &json!({"id": "x", "overrides": overrides}),
            )
        };
        let in_page = send(json!({"mode": "in_page", "url": "https://bank.com/api"}));
        assert!(
            in_page
                .prompt()
                .unwrap()
                .contains("inside your browser tab"),
            "{in_page:?}"
        );
        // A host not known before sending: asked every time.
        assert_eq!(
            send(json!({"mode": "in_page", "url": "https://{{host}}/api"})),
            Decision::AskScoped {
                prompt: "Agent session \"s\" wants to send request x using your browser session for a site \
                         not known before sending, inside your browser tab."
                    .into(),
                scope: None
            }
        );
        // A host the caller typed never skips the prompt, even on a site
        // that allows agents.
        assert!(send(json!({"mode": "in_page", "url": "https://trusted.dev/api"})).is_ask());
        assert_eq!(send(json!({"mode": "direct"})), Decision::Allow, "inner");
    }

    #[test]
    fn browser_cookie_sends_are_asked_by_host() {
        let p = policy();
        let send = |overrides: Value| {
            p.check(
                &agent(),
                &spec("request.send"),
                &json!({"id": "x", "overrides": overrides}),
            )
        };
        let Decision::AskScoped { prompt, scope } =
            send(json!({"cookies": "browser", "url": "https://bank.com/api"}))
        else {
            panic!("browser-cookie sends must be asked");
        };
        assert!(
            prompt.contains("using your browser session for bank.com")
                && prompt.contains("browser cookies"),
            "{prompt}"
        );
        assert_eq!(scope.as_deref(), Some("browser session: bank.com"));
        assert!(
            send(json!({"mode": "impersonated", "cookies": "browser", "url": "https://bank.com/"}))
                .is_ask()
        );
        assert!(send(json!({"cookies": "browser", "url": "https://api.trusted.dev/"})).is_ask());
        assert_eq!(
            send(json!({"cookies": "none", "url": "https://bank.com/"})),
            Decision::Allow,
            "inner"
        );
        // Impersonation alone doesn't touch the browser session: the inner
        // policy decides (request.send checks the per-domain enablement).
        assert_eq!(
            send(json!({"mode": "impersonated", "url": "https://bank.com/"})),
            Decision::Allow
        );
    }

    fn target(host: &str, from_environment: bool, from_caller: bool) -> RequestTarget {
        serde_json::from_value(json!({
            "method": "GET",
            "url": format!("https://{host}/me"),
            "path": "/me",
            "host": host,
            "environment": "dev",
            "host_from_environment": from_environment,
            "host_from_caller": from_caller,
        }))
        .unwrap()
    }

    #[test]
    fn only_hosts_from_the_file_or_the_environment_skip_the_prompt() {
        let p = policy();
        let decide = |input: Value, t: &RequestTarget| {
            p.decide(
                &agent(),
                &spec("request.send"),
                &input,
                Decision::Allow,
                Some(t),
            )
        };
        let cookies = json!({"id": "x", "overrides": {"cookies": "browser"}});
        // {{base_url}} from the environment's own vars, on an allowed site.
        assert_eq!(
            decide(cookies.clone(), &target("api.trusted.dev", true, false)),
            Decision::Allow
        );
        // Shaped by the caller (`vars`, run vars), or not vouched for by
        // the environment: asked.
        assert!(decide(cookies.clone(), &target("api.trusted.dev", true, true)).is_ask());
        assert!(decide(cookies, &target("api.trusted.dev", false, false)).is_ask());
        // An inline request is the caller's.
        let inline =
            json!({"request": {"url": "https://api.trusted.dev/me", "cookies": "browser"}});
        assert!(decide(inline, &target("api.trusted.dev", false, true)).is_ask());
        let inline = json!({"request": {"url": "{{base_url}}/me", "mode": "in_page"}});
        assert!(decide(inline, &target("api.trusted.dev", true, false)).is_ask());
    }

    #[test]
    fn page_auth_and_impersonate_consent_do_not_allow_agents() {
        let mut config = BrowserConfig::default();
        config.domains.insert(
            "mail.example".into(),
            DomainSettings {
                cookies: true,
                in_page: true,
                impersonate: true,
                page_auth: true,
                ..DomainSettings::default()
            },
        );
        let bridge = BrowserBridge::new(Arc::new(ConfigStore::fixed(config)));
        let p = BrowserPolicy::new(Arc::new(AllowAll), bridge);
        let url = "https://mail.example/api";
        for overrides in [
            json!({"mode": "in_page", "url": url}),
            json!({"mode": "impersonated", "cookies": "browser", "url": url}),
            json!({"mode": "in_page", "cookies": "browser", "url": url}),
        ] {
            assert!(
                p.check(
                    &agent(),
                    &spec("request.send"),
                    &json!({"id": "x", "overrides": overrides})
                )
                .is_ask(),
                "{overrides}"
            );
        }
    }

    #[test]
    fn inner_denials_win() {
        struct DenyAll;
        impl ApprovalPolicy for DenyAll {
            fn check(&self, _: &Caller, _: &ActionSpec, _: &Value) -> Decision {
                Decision::Deny("no".into())
            }
        }
        let bridge = BrowserBridge::new(Arc::new(ConfigStore::fixed(BrowserConfig::default())));
        let p = BrowserPolicy::new(Arc::new(DenyAll), bridge);
        assert!(matches!(
            p.check(&agent(), &spec("browser.captures"), &json!({})),
            Decision::Deny(_)
        ));
    }
}
