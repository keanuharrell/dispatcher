//! [`McpProduct`]: everything product-specific the MCP server and client
//! need, passed in by the product (Dispatcher's is
//! [`crate::dispatcher::product`]). Nothing else in the server, the HTTP
//! endpoint or the client names a product.

use std::ffi::OsString;
use std::path::PathBuf;

use rmcp::model::Implementation;

use crate::tools::{Text, ToolCatalog};

/// Who the product is to MCP: the `serverInfo` its MCP server sends, and
/// the `clientInfo` its MCP client sends to external servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpIdentity {
    /// A machine name, e.g. `dispatcher`.
    pub name: Text,
    pub version: Text,
    /// The display name, e.g. `Dispatcher`. Also used in errors ("Dispatcher
    /// is unavailable: ...").
    pub title: Text,
}

impl McpIdentity {
    /// As rmcp's `Implementation`.
    pub fn implementation(&self) -> Implementation {
        Implementation::new(self.name.as_ref(), self.version.as_ref())
            .with_title(self.title.as_ref())
    }
}

/// Where the MCP client's config file (`mcp.toml`) is: the path in
/// [`env`](Self::env) if it is set and not empty, else
/// `<config dir>/<dir>/<file>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfigLocation {
    /// The environment variable that overrides the path (tests, scripts),
    /// e.g. `DISPATCHER_MCP_CONFIG`.
    pub env: Text,
    /// The product's directory under the user's config dir, e.g.
    /// `dispatcher`.
    pub dir: Text,
    /// The file name, e.g. `mcp.toml`.
    pub file: Text,
}

impl ClientConfigLocation {
    /// The path, from this process's environment and `dirs::config_dir`
    /// (`~/Library/Application Support` on macOS, `~/.config` on Linux).
    /// `None` without a config dir.
    pub fn resolve(&self) -> Option<PathBuf> {
        self.resolve_with(|name| std::env::var_os(name), dirs::config_dir())
    }

    /// The path, given an environment lookup and the config dir.
    pub fn resolve_with(
        &self,
        env: impl Fn(&str) -> Option<OsString>,
        config_dir: Option<PathBuf>,
    ) -> Option<PathBuf> {
        if let Some(path) = env(&self.env).filter(|p| !p.is_empty()) {
            return Some(PathBuf::from(path));
        }
        config_dir.map(|d| d.join(self.dir.as_ref()).join(self.file.as_ref()))
    }
}

/// A product's MCP configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpProduct {
    /// `serverInfo` and `clientInfo`.
    pub identity: McpIdentity,
    /// The server instructions: the workflow, which tool descriptions leave
    /// out to stay short.
    pub instructions: Text,
    /// Tool groups, hidden actions and schema tweaks.
    pub tools: ToolCatalog,
    /// Where the MCP client's server list lives.
    pub client_config: ClientConfigLocation,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn location() -> ClientConfigLocation {
        ClientConfigLocation {
            env: "QUARRY_MCP_CONFIG".into(),
            dir: "quarry".into(),
            file: "mcp.toml".into(),
        }
    }

    #[test]
    fn config_path_from_env_else_config_dir() {
        let dir = Some(PathBuf::from("/cfg"));
        assert_eq!(
            location().resolve_with(|_| None, dir.clone()),
            Some(PathBuf::from("/cfg/quarry/mcp.toml"))
        );
        assert_eq!(
            location().resolve_with(|_| Some(OsString::new()), dir.clone()),
            Some(PathBuf::from("/cfg/quarry/mcp.toml")),
            "an empty variable is unset"
        );
        assert_eq!(
            location().resolve_with(
                |name| (name == "QUARRY_MCP_CONFIG").then(|| "/x/m.toml".into()),
                dir
            ),
            Some(PathBuf::from("/x/m.toml"))
        );
        assert_eq!(location().resolve_with(|_| None, None), None);
    }

    #[test]
    fn identity_as_implementation() {
        let identity = McpIdentity {
            name: "quarry".into(),
            version: "0.1.0".into(),
            title: "Quarry".into(),
        };
        let info = identity.implementation();
        assert_eq!(info.name, "quarry");
        assert_eq!(info.version, "0.1.0");
        assert_eq!(info.title.as_deref(), Some("Quarry"));
    }
}
