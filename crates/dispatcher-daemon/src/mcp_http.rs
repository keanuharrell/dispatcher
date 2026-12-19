//! The daemon's MCP streamable HTTP endpoint (ARCHITECTURE.md §8b): its
//! settings and bearer token file. The server itself is
//! `dispatcher_mcp::http`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub use dispatcher_mcp::dispatcher::HTTP_ADDR as DEFAULT_MCP_HTTP_ADDR;

/// The token file's name, next to the socket.
pub const MCP_TOKEN_FILE: &str = "mcp-token";

/// Settings for the MCP HTTP endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct McpHttpConfig {
    /// Where to listen. Must be a loopback address; port 0 picks a free
    /// port (the bound address is logged as `mcp http listening`).
    pub bind: SocketAddr,
    /// The bearer token file, created (mode 0600) on first start.
    pub token_file: PathBuf,
}

impl McpHttpConfig {
    /// `bind`, with the token file next to `socket` ([`mcp_token_path`]).
    pub fn new(bind: SocketAddr, socket: &Path) -> Self {
        Self {
            bind,
            token_file: mcp_token_path(socket),
        }
    }
}

/// The token file for a daemon on `socket`: `mcp-token` in the socket's
/// directory.
pub fn mcp_token_path(socket: &Path) -> PathBuf {
    socket.with_file_name(MCP_TOKEN_FILE)
}

/// Reads the token from `path`, or creates the file with a new random token
/// (32 random bytes, hex) and mode 0600. An existing file with looser
/// permissions is tightened to 0600.
pub fn load_or_create_token(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Ok(token) if !token.trim().is_empty() => {
            let mode = fs::metadata(path)?.permissions().mode();
            if mode & 0o077 != 0 {
                fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            }
            return Ok(token.trim().to_owned());
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let token = new_token()?;
    // Write a temp file and rename it, so a reader never sees half a token.
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(token.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(token)
}

/// Reads an existing token; `None` if the file doesn't exist.
pub fn read_token(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(token) if !token.trim().is_empty() => Ok(Some(token.trim().to_owned())),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn new_token() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn creates_a_private_token_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = mcp_token_path(&dir.path().join("daemon.sock"));
        assert_eq!(path, dir.path().join("mcp-token"));
        assert_eq!(read_token(&path).unwrap(), None);

        let token = load_or_create_token(&path).unwrap();
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        assert_eq!(load_or_create_token(&path).unwrap(), token);
        assert_eq!(read_token(&path).unwrap(), Some(token));
    }

    #[test]
    fn tightens_loose_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-token");
        fs::write(&path, "abc\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(load_or_create_token(&path).unwrap(), "abc");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
