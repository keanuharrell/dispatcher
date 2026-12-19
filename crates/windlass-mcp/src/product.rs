//! [`McpProduct`]: everything product-specific the MCP server and client
//! need, passed in by the product. Nothing else in the server, the HTTP
//! endpoint or the client names a product.
//!
//! Names and paths come from the product's [`AppIdentity`], the one value
//! the protocol and the daemon also take:
//!
//! - the `serverInfo` / `clientInfo`: [`mcp_server_name`](AppIdentity::mcp_server_name),
//!   [`version`](AppIdentity::version), and [`display_name`](AppIdentity::display_name)
//!   as the title ([`implementation`]);
//! - the MCP client's server list: `$<PREFIX>_MCP_CONFIG`, else
//!   `<user config dir>/<config_dir>/mcp.toml` ([`config_path`]);
//! - secrets in that list: keychain service `<keychain_service>:mcp`, or
//!   the variable `<PREFIX>_SECRET_<NAME>`.

use std::ffi::OsString;
use std::path::PathBuf;

use rmcp::model::Implementation;
use windlass_protocol::AppIdentity;

use crate::tools::{Text, ToolCatalog};

/// The MCP client's config file name, in the product's config directory.
pub const CONFIG_FILE: &str = "mcp.toml";

/// Who `identity` is to MCP: the `serverInfo` its MCP server sends, and the
/// `clientInfo` its MCP client sends to external servers.
pub fn implementation(identity: &AppIdentity) -> Implementation {
    Implementation::new(identity.mcp_server_name, identity.version)
        .with_title(identity.display_name)
}

/// The variable that overrides where the MCP client's config file is:
/// `<PREFIX>_MCP_CONFIG`.
pub fn config_env(identity: &AppIdentity) -> String {
    identity.env_var("MCP_CONFIG")
}

/// The MCP client's config file, from this process's environment and
/// `dirs::config_dir` (`~/Library/Application Support` on macOS,
/// `~/.config` on Linux): see [`config_path_with`]. `None` without a
/// config dir.
pub fn config_path(identity: &AppIdentity) -> Option<PathBuf> {
    config_path_with(identity, |name| std::env::var_os(name), dirs::config_dir())
}

/// The MCP client's config file: the path in [`config_env`] if it is set
/// and not empty, else `<config dir>/<config_dir>/mcp.toml`.
pub fn config_path_with(
    identity: &AppIdentity,
    env: impl Fn(&str) -> Option<OsString>,
    config_dir: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(path) = env(&config_env(identity)).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    config_dir.map(|d| d.join(identity.config_dir).join(CONFIG_FILE))
}

/// A product's MCP configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpProduct {
    /// Names, version and paths (see the module docs).
    pub identity: AppIdentity,
    /// The server instructions: the workflow, which tool descriptions leave
    /// out to stay short.
    pub instructions: Text,
    /// Tool groups, hidden actions and schema tweaks.
    pub tools: ToolCatalog,
    /// Where to answer approvals, added to an `approval_required` tool
    /// error as its `hint:` line (the product's
    /// [`Product::APPROVAL_HINT`](windlass_core::Product::APPROVAL_HINT)).
    pub approval_hint: Text,
}

impl McpProduct {
    /// [`implementation`] of the product's identity.
    pub fn implementation(&self) -> Implementation {
        implementation(&self.identity)
    }

    /// [`config_path`] of the product's identity.
    pub fn config_path(&self) -> Option<PathBuf> {
        config_path(&self.identity)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    const NOTES: AppIdentity =
        AppIdentity::new("notes", "Notes", "NOTES", "0.1.0").with_config_dir("notes-app");

    #[test]
    fn config_path_from_env_else_config_dir() {
        let dir = Some(PathBuf::from("/cfg"));
        assert_eq!(config_env(&NOTES), "NOTES_MCP_CONFIG");
        assert_eq!(
            config_path_with(&NOTES, |_| None, dir.clone()),
            Some(PathBuf::from("/cfg/notes-app/mcp.toml"))
        );
        assert_eq!(
            config_path_with(&NOTES, |_| Some(OsString::new()), dir.clone()),
            Some(PathBuf::from("/cfg/notes-app/mcp.toml")),
            "an empty variable is unset"
        );
        assert_eq!(
            config_path_with(
                &NOTES,
                |name| (name == "NOTES_MCP_CONFIG").then(|| "/x/m.toml".into()),
                dir
            ),
            Some(PathBuf::from("/x/m.toml"))
        );
        assert_eq!(config_path_with(&NOTES, |_| None, None), None);
    }

    #[test]
    fn identity_as_implementation() {
        let info = implementation(&NOTES.with_mcp_server_name("notes-mcp"));
        assert_eq!(info.name, "notes-mcp");
        assert_eq!(info.version, "0.1.0");
        assert_eq!(info.title.as_deref(), Some("Notes"));
    }
}
