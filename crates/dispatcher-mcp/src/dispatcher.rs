//! **Dispatcher's preset**: the [`McpProduct`] that makes `windlass-mcp`
//! Dispatcher's MCP server and client, exactly as `dispatch mcp` has always
//! been.
//!
//! - [`product`]: Dispatcher's [`AppIdentity`] ([`DISPATCHER`]: server
//!   name, version, title, `mcp.toml`'s location, secret naming),
//!   [`INSTRUCTIONS`], the approval hint; the tool groups `core`, `extra`,
//!   `browser` and `mcp-servers`; the hidden actions.
//! - [`ToolGroup`] / [`ToolGroups`]: the groups as types, for `--tools`.
//! - [`default_config_path`], [`HTTP_ADDR`].

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use dispatcher_core::action::APPROVAL_HINT;
#[cfg(doc)]
use dispatcher_protocol::AppIdentity;
use dispatcher_protocol::DISPATCHER;
use windlass_mcp::{GroupSet, HiddenActions, McpProduct, Text, ToolCatalog, ToolGroupDef};

/// The default tools: enough to find, write and send requests, one call
/// per request.
pub const CORE_TOOLS: &[&str] = &[
    "workspace.list",
    "workspace.open",
    "request.get",
    "request.create",
    "request.update",
    "request.from_curl",
    "request.send",
    "response.get",
];

/// Action id prefixes never offered as tools, besides the kernel's
/// ([`KERNEL_HIDDEN_PREFIXES`](windlass_mcp::tools::KERNEL_HIDDEN_PREFIXES): `approval.*`, `secret.*`): `agent.*` (the
/// built-in agent is for the app; an MCP client is already an agent).
pub const EXCLUDED_PREFIXES: &[&str] = &["agent."];

/// Actions denied to every agent and MCP client by the policy (the browser
/// module's user-only consent actions and raw captures, and changing the approval rules), so
/// never listed. Besides these, every `*.allow` action is a consent only the
/// user may give. `policy.rules` and `policy.test` are reads, in `extra`.
pub const USER_ONLY_ACTIONS: &[&str] = &[
    "browser.captures",
    "browser.host.install",
    "browser.host.uninstall",
    "policy.add",
    "policy.remove",
];

/// Arguments only the user's own clients may use, left out of the tool's
/// schema: `response.get`'s `reveal_secrets` (honoured for `Ui` callers
/// only).
pub const HIDDEN_ARGUMENTS: &[(&str, &str)] = &[("response.get", "reveal_secrets")];

/// Arguments whose description names another tool's argument with the
/// same shape ("Same shape as request.update's `patch`").
pub const SHAPE_BY_REFERENCE: &[(&str, &str)] = &[("request.send", "overrides")];

/// The server instructions: the workflow, which tool descriptions leave out
/// to stay short.
pub const INSTRUCTIONS: &str = "Dispatcher sends HTTP requests for you and keeps saved ones as TOML files in a \
workspace (a directory with dispatcher.toml). To test an API, call request.send once per request: with `request` \
({method, url, headers?, body?}, sent without saving) or with `id` (a saved request; workspace.open returns the \
tree of ids). It returns status, headers and the body (first 32 KiB; when `body_truncated`, page with \
response.get and `offset`). {{variables}} in requests come from `vars`, the environment (`env`) and keychain \
secrets, whose values you never see. Save requests with request.from_curl, or request.create (name, method, \
url) then request.update (headers, query, body); request.create picks the id, so use the one it returns. Writes and sends wait for the user's approval in the Dispatcher app or `dispatch approvals \
watch`; a denied or unanswered approval is a tool error, so ask the user. More tools (imports, browser bridge, \
MCP servers) are opt-in: `dispatch mcp --tools core,extra,browser,mcp-servers` or `--tools all`.";

/// Overrides `mcp.toml`'s location (tests, scripts): [`DISPATCHER`]'s
/// [`config_env`](windlass_mcp::config_env).
pub const CONFIG_PATH_ENV: &str = "DISPATCHER_MCP_CONFIG";

/// The daemon's MCP HTTP endpoint address: `127.0.0.1:7377`.
pub const HTTP_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7377);

fn texts(items: &[&'static str]) -> Vec<Text> {
    items.iter().map(|s| Text::Borrowed(s)).collect()
}

fn pairs(items: &[(&'static str, &'static str)]) -> Vec<(Text, Text)> {
    items
        .iter()
        .map(|(a, b)| (Text::Borrowed(a), Text::Borrowed(b)))
        .collect()
}

static PRODUCT: LazyLock<Arc<McpProduct>> = LazyLock::new(|| {
    let mut hidden = HiddenActions::default();
    hidden.prefixes.extend(texts(EXCLUDED_PREFIXES));
    hidden.suffixes.push(".allow".into());
    hidden.ids.extend(texts(USER_ONLY_ACTIONS));
    let groups = ToolGroup::ALL
        .into_iter()
        .map(|group| {
            let def = ToolGroupDef::new(group.name());
            match group {
                ToolGroup::Core => def.ids(CORE_TOOLS.iter().copied()),
                ToolGroup::Extra => def,
                ToolGroup::Browser => def.prefixes(["browser."]),
                ToolGroup::McpServers => def.prefixes(["mcp."]),
            }
        })
        .collect();
    Arc::new(McpProduct {
        identity: DISPATCHER,
        instructions: INSTRUCTIONS.into(),
        tools: ToolCatalog {
            groups,
            fallback: ToolGroup::Extra.index(),
            default: ToolGroups::CORE.0,
            example: "core,browser".into(),
            hidden,
            hidden_arguments: pairs(HIDDEN_ARGUMENTS),
            shape_by_reference: pairs(SHAPE_BY_REFERENCE),
        },
        approval_hint: APPROVAL_HINT.into(),
    })
});

/// Dispatcher's [`McpProduct`].
pub fn product() -> Arc<McpProduct> {
    Arc::clone(&PRODUCT)
}

/// Dispatcher's tool catalog.
pub fn catalog() -> &'static ToolCatalog {
    &PRODUCT.tools
}

/// `$DISPATCHER_MCP_CONFIG`, else `<config dir>/dispatcher/mcp.toml`
/// (`~/Library/Application Support/dispatcher/mcp.toml` on macOS,
/// `~/.config/dispatcher/mcp.toml` on Linux). `None` without a config dir.
pub fn default_config_path() -> Option<PathBuf> {
    PRODUCT.config_path()
}

/// A set of related tools, chosen with `--tools`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolGroup {
    /// [`CORE_TOOLS`] (the default).
    Core,
    /// Every other workspace action: workspace.create, request.delete,
    /// imports and exports, transport.list, ... (and actions of modules
    /// that name no group).
    Extra,
    /// `browser.*`: the browser bridge (captures, cookies, in-page sends).
    Browser,
    /// `mcp.*`: Dispatcher's own external MCP servers.
    McpServers,
}

impl ToolGroup {
    /// Every group, in display order (also their index in [`catalog`]).
    pub const ALL: [Self; 4] = [Self::Core, Self::Extra, Self::Browser, Self::McpServers];

    /// The name used in `--tools`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Extra => "extra",
            Self::Browser => "browser",
            Self::McpServers => "mcp-servers",
        }
    }

    /// The group an action belongs to.
    pub fn of(id: &str) -> Self {
        Self::ALL
            .get(catalog().group_of(id))
            .copied()
            .unwrap_or(Self::Extra)
    }

    /// The group's index in [`catalog`]'s groups.
    pub const fn index(self) -> usize {
        self as usize
    }
}

/// The tool groups an MCP server offers. Parsed from a comma-separated
/// list of group names, or `all`; the default is `core`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ToolGroups(GroupSet);

impl Default for ToolGroups {
    fn default() -> Self {
        Self::CORE
    }
}

impl ToolGroups {
    /// Only [`ToolGroup::Core`].
    pub const CORE: Self = Self(GroupSet::of(ToolGroup::Core.index()));
    /// Every group.
    pub const ALL: Self = Self(
        GroupSet::of(ToolGroup::Core.index())
            .with(ToolGroup::Extra.index())
            .with(ToolGroup::Browser.index())
            .with(ToolGroup::McpServers.index()),
    );

    /// Whether `group` is in the set.
    pub fn contains(self, group: ToolGroup) -> bool {
        self.0.contains(group.index())
    }

    /// Whether the action `id` is offered: not hidden, and in one of the
    /// groups.
    pub fn offers(self, id: &str) -> bool {
        catalog().offers(self.0, id)
    }

    /// The set with `group` added.
    #[must_use]
    pub fn with(self, group: ToolGroup) -> Self {
        Self(self.0.with(group.index()))
    }
}

impl From<ToolGroups> for GroupSet {
    fn from(groups: ToolGroups) -> Self {
        groups.0
    }
}

impl fmt::Display for ToolGroups {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&catalog().format(self.0))
    }
}

impl FromStr for ToolGroups {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        catalog().parse(s).map(Self)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use dispatcher_core::action::{ActionError, ActionId, ActionSpec, SideEffect};
    use serde_json::json;

    use super::*;

    fn never_offered(id: &str) -> bool {
        catalog().hidden.hides(id)
    }

    #[test]
    fn identity_and_client_config() {
        let product = product();
        let info = product.implementation();
        assert_eq!(info.name, "dispatcher");
        assert_eq!(info.title.as_deref(), Some("Dispatcher"));
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(product.instructions, INSTRUCTIONS);
        assert_eq!(product.approval_hint, APPROVAL_HINT);
        assert_eq!(windlass_mcp::config_env(&product.identity), CONFIG_PATH_ENV);
        assert_eq!(
            windlass_mcp::config_path_with(&product.identity, |_| None, Some(PathBuf::from("/c"))),
            Some(PathBuf::from("/c/dispatcher/mcp.toml"))
        );
        assert_eq!(
            windlass_mcp::config_path_with(
                &product.identity,
                |name| (name == "DISPATCHER_MCP_CONFIG").then(|| "/m.toml".into()),
                Some(PathBuf::from("/c"))
            ),
            Some(PathBuf::from("/m.toml"))
        );
    }

    /// The `clientInfo` external servers see in `initialize`.
    #[test]
    fn the_client_introduces_itself_as_dispatcher() {
        let options = windlass_mcp::client::McpClientOptions::new(&product());
        assert_eq!(options.client_info, DISPATCHER);
        let info = windlass_mcp::product::implementation(&options.client_info);
        assert_eq!(info.name, "dispatcher");
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(info.title.as_deref(), Some("Dispatcher"));
    }

    /// Secrets in `mcp.toml` are Dispatcher's keychain entries and
    /// `DISPATCHER_SECRET_*` variables.
    #[test]
    fn mcp_secrets_are_named_for_dispatcher() {
        use dispatcher_core::secrets::{MemorySecretStore, SecretKeyExt};
        use windlass_mcp::client::{ServerConfig, secret_key};

        assert_eq!(secret_key("docs").service(), "dispatcher:mcp");
        assert_eq!(secret_key("docs").account(), "secrets/docs");
        let mut server = ServerConfig::stdio("x", Vec::new());
        server
            .env
            .insert("GITHUB_TOKEN".into(), "{{secret:github_token}}".into());
        let err = server
            .resolve(Some(&MemorySecretStore::new()), &DISPATCHER)
            .unwrap_err();
        assert!(err.contains("dispatcher:mcp"), "{err}");
        assert!(err.contains("secrets/github_token"), "{err}");
        assert!(err.contains("DISPATCHER_SECRET_GITHUB_TOKEN"), "{err}");
    }

    /// `mcp.servers` and `mcp.reload` describe Dispatcher's config path.
    #[test]
    fn mcp_server_outputs_name_dispatchers_config_dir() {
        let mut builder = dispatcher_core::action::Registry::builder();
        windlass_mcp::client::register(
            &mut builder,
            windlass_mcp::client::McpClientOptions::new(&product()),
        )
        .unwrap();
        let registry = builder.build();
        for id in ["mcp.servers", "mcp.reload"] {
            let spec = registry.spec(id).unwrap();
            assert_eq!(
                spec.output_schema["properties"]["config_path"]["description"],
                "The config file, `<config dir>/dispatcher/mcp.toml` by default.",
                "{id}"
            );
        }
    }

    fn tool_for(spec: &ActionSpec) -> rmcp::model::Tool {
        catalog().tool_for(spec)
    }

    fn spec(id: &str, side_effect: SideEffect) -> ActionSpec {
        ActionSpec {
            id: ActionId::new(id).unwrap(),
            title: "Do It".into(),
            description: "Does it.".into(),
            side_effect,
            long_running: false,
            input_schema: json!({ "type": "object", "properties": { "x": { "type": "string" } } }),
            output_schema: json!({ "type": "object" }),
        }
    }

    #[test]
    fn annotates_by_side_effect() {
        let read = tool_for(&spec("request.get", SideEffect::Read));
        let a = read.annotations.unwrap();
        assert_eq!(a.read_only_hint, Some(true));
        assert_eq!(read.description.as_deref(), Some("Does it."));
        assert!(read.output_schema.is_none());

        let write = tool_for(&spec("request.update", SideEffect::Write));
        let a = write.annotations.unwrap();
        assert_eq!(a.read_only_hint, Some(false));
        assert_eq!(a.destructive_hint, Some(false));
        assert_eq!(
            write.description.as_deref(),
            Some("Does it. Needs the user's approval.")
        );

        let delete = tool_for(&spec("request.delete", SideEffect::Write));
        assert_eq!(delete.annotations.unwrap().destructive_hint, Some(true));

        let send = tool_for(&spec("request.send", SideEffect::External));
        assert_eq!(send.annotations.unwrap().open_world_hint, Some(true));
    }

    #[test]
    fn hides_ui_only_arguments() {
        let mut s = spec("response.get", SideEffect::Read);
        s.input_schema = json!({ "type": "object", "properties": {
            "response_id": { "type": "string" },
            "reveal_secrets": { "type": "boolean" }
        } });
        let tool = tool_for(&s);
        assert!(
            tool.input_schema["properties"]
                .get("reveal_secrets")
                .is_none()
        );
        assert!(tool.input_schema["properties"].get("response_id").is_some());
    }

    #[test]
    fn approval_errors_say_how_to_approve() {
        let result = windlass_mcp::tools::error_result(
            &ActionError::approval_required("send it?"),
            &product().approval_hint,
        );
        let text = serde_json::to_value(&result.content[0]).unwrap();
        let text = text["text"].as_str().unwrap();
        assert!(text.contains("dispatch approvals watch"), "{text}");
    }

    #[test]
    fn group_indexes_match_the_catalog() {
        for group in ToolGroup::ALL {
            assert_eq!(catalog().groups[group.index()].name, group.name());
        }
        assert_eq!(GroupSet::from(ToolGroups::ALL), catalog().all());
        assert_eq!(catalog().default, GroupSet::from(ToolGroups::default()));
    }

    #[test]
    fn never_offers_what_mcp_clients_cannot_use() {
        assert!(never_offered("approval.respond"));
        assert!(never_offered("agent.run"));
        assert!(never_offered("secret.set"));
        assert!(never_offered("secret.delete"));
        // Changing the approval rules is the user's; reading and testing
        // them is an extra.
        assert!(never_offered("policy.add"));
        assert!(never_offered("policy.remove"));
        assert!(!never_offered("policy.rules"));
        assert!(!never_offered("policy.test"));
        assert_eq!(ToolGroup::of("policy.rules"), ToolGroup::Extra);
        assert_eq!(ToolGroup::of("policy.test"), ToolGroup::Extra);
        assert!(never_offered("browser.cookies.allow"));
        assert!(never_offered("browser.agents.allow"));
        assert!(never_offered("browser.host.install"));
        assert!(
            !never_offered("secrets.list"),
            "prefix match is per segment"
        );
        assert!(!never_offered("request.send"));
        assert!(!never_offered("agents.list"));
        assert!(!never_offered("browser.cookies.revoke"));
        assert!(!ToolGroups::ALL.offers("browser.cookies.allow"));
    }

    #[test]
    fn groups_parse_and_partition_actions() {
        assert_eq!(ToolGroups::default(), ToolGroups::CORE);
        assert_eq!("all".parse::<ToolGroups>().unwrap(), ToolGroups::ALL);
        let some: ToolGroups = "core, browser".parse().unwrap();
        assert_eq!(some.to_string(), "core,browser");
        assert_eq!(ToolGroups::ALL.to_string(), "all");
        assert_eq!(
            "core,extra,browser,mcp-servers"
                .parse::<ToolGroups>()
                .unwrap(),
            ToolGroups::ALL
        );
        assert!(
            "nope"
                .parse::<ToolGroups>()
                .unwrap_err()
                .contains("core, extra")
        );
        assert!("".parse::<ToolGroups>().is_err());

        assert!(ToolGroups::CORE.offers("request.send"));
        assert!(!ToolGroups::CORE.offers("request.delete"));
        assert!(!ToolGroups::CORE.offers("browser.status"));
        assert!(some.offers("browser.status"));
        assert!(!some.offers("mcp.servers"));
        assert_eq!(ToolGroup::of("import.har"), ToolGroup::Extra);
        assert_eq!(
            ToolGroup::of("jobs.list"),
            ToolGroup::Extra,
            "unknown: extra, never core"
        );
        assert_eq!(ToolGroup::of("mcp.github.search"), ToolGroup::McpServers);
    }
}
