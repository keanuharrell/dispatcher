//! **Dispatcher's preset**: the [`McpProduct`] that makes this crate
//! Dispatcher's MCP server and client, exactly as `dispatch mcp` has always
//! been. Everything Dispatcher-specific in the crate is here; the rest is
//! product-neutral. When the crate becomes `windlass-mcp`
//! (docs/plans/windlass.md, wave 2) this module moves to Dispatcher's side.
//!
//! - [`product`]: server name, version, title and [`INSTRUCTIONS`]; the
//!   tool groups `core`, `extra`, `browser` and `mcp-servers`; the hidden
//!   actions; `mcp.toml`'s location.
//! - [`ToolGroup`] / [`ToolGroups`]: the groups as types, for `--tools`.
//! - [`default_config_path`], [`HTTP_ADDR`].

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use crate::product::{ClientConfigLocation, McpIdentity, McpProduct};
use crate::tools::{GroupSet, HiddenActions, Text, ToolCatalog, ToolGroupDef};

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
/// ([`KERNEL_HIDDEN_PREFIXES`](crate::tools::KERNEL_HIDDEN_PREFIXES): `approval.*`, `secret.*`): `agent.*` (the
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

/// Overrides `mcp.toml`'s location (tests, scripts).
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
        identity: McpIdentity {
            name: "dispatcher".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            title: "Dispatcher".into(),
        },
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
        client_config: ClientConfigLocation {
            env: CONFIG_PATH_ENV.into(),
            dir: "dispatcher".into(),
            file: "mcp.toml".into(),
        },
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
    PRODUCT.client_config.resolve()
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

    use super::*;

    fn never_offered(id: &str) -> bool {
        catalog().hidden.hides(id)
    }

    #[test]
    fn identity_and_client_config() {
        let product = product();
        assert_eq!(product.identity.name, "dispatcher");
        assert_eq!(product.identity.title, "Dispatcher");
        assert_eq!(product.identity.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(product.instructions, INSTRUCTIONS);
        assert_eq!(
            product
                .client_config
                .resolve_with(|_| None, Some(PathBuf::from("/c"))),
            Some(PathBuf::from("/c/dispatcher/mcp.toml"))
        );
        assert_eq!(
            product.client_config.resolve_with(
                |name| (name == "DISPATCHER_MCP_CONFIG").then(|| "/m.toml".into()),
                Some(PathBuf::from("/c"))
            ),
            Some(PathBuf::from("/m.toml"))
        );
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
