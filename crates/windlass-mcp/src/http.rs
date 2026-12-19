//! The streamable HTTP transport, served by the daemon on a loopback
//! address (ARCHITECTURE.md §8b).
//!
//! rmcp's `StreamableHttpService` (one [`McpServer`] per session,
//! over the in-process backend) is mounted at [`MCP_PATH`] behind a guard
//! that:
//! 1. rejects a request whose `Origin` header is present and not a loopback
//!    origin (`http(s)://localhost`, `127.0.0.1` or `[::1]`, any port) with
//!    403, against DNS rebinding;
//! 2. requires `Authorization: Bearer <token>`, else 401.
//!
//! rmcp itself also rejects a `Host` header that isn't a loopback name.
//! Binding to a non-loopback address is refused ([`check_loopback`]).

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;
use windlass_protocol::{Backend, WireEvent};

use crate::product::McpProduct;
use crate::server::McpServer;

/// The endpoint path.
pub const MCP_PATH: &str = "/mcp";

/// Refuses non-loopback addresses: the endpoint is for local clients only.
pub fn check_loopback(addr: SocketAddr) -> Result<(), String> {
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(format!(
            "the MCP HTTP endpoint only binds to loopback addresses (127.0.0.1 or ::1), not {addr}"
        ))
    }
}

/// The endpoint URL for a bound address, e.g. `http://127.0.0.1:7377/mcp`.
pub fn url(addr: SocketAddr) -> String {
    format!("http://{addr}{MCP_PATH}")
}

/// The router: the MCP service at [`MCP_PATH`], behind the origin and token
/// guard. Every session is an [`McpServer`] for `product` whose calls go to
/// `backend` in-process.
pub fn router<E: WireEvent>(
    product: Arc<McpProduct>,
    backend: Arc<dyn Backend<Event = E>>,
    token: impl Into<String>,
) -> Router {
    app(
        product,
        backend,
        token.into(),
        StreamableHttpServerConfig::default(),
    )
}

fn app<E: WireEvent>(
    product: Arc<McpProduct>,
    backend: Arc<dyn Backend<Event = E>>,
    token: String,
    config: StreamableHttpServerConfig,
) -> Router {
    let service = StreamableHttpService::new(
        move || {
            Ok(McpServer::in_process(
                Arc::clone(&product),
                Arc::clone(&backend),
            ))
        },
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let token: Arc<str> = token.into();
    Router::new()
        .route_service(MCP_PATH, service)
        .layer(middleware::from_fn_with_state(token, guard))
}

/// Serves the endpoint on `listener` until `shutdown` resolves; open
/// sessions and streams are then closed.
pub async fn serve<E: WireEvent>(
    product: Arc<McpProduct>,
    listener: TcpListener,
    backend: Arc<dyn Backend<Event = E>>,
    token: impl Into<String>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let config = StreamableHttpServerConfig::default();
    let sessions = config.cancellation_token.clone();
    let app = app(product, backend, token.into(), config);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.await;
            sessions.cancel();
        })
        .await
}

async fn guard(State(token): State<Arc<str>>, request: Request, next: Next) -> Response {
    if let Some(origin) = request.headers().get(header::ORIGIN)
        && !origin_allowed(origin)
    {
        return (StatusCode::FORBIDDEN, "forbidden origin\n").into_response();
    }
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    if !presented.is_some_and(|t| constant_time_eq(t.as_bytes(), token.as_bytes())) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "missing or invalid bearer token\n",
        )
            .into_response();
    }
    next.run(request).await
}

/// Whether an `Origin` is a loopback origin: `http` or `https`, host
/// `localhost`, `127.0.0.1` or `[::1]`, any port.
pub fn origin_allowed(origin: &HeaderValue) -> bool {
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let host = if rest.starts_with('[') {
        match rest.find(']') {
            Some(end) => {
                let (host, after) = rest.split_at(end + 1);
                if !port_ok(after) {
                    return false;
                }
                host
            }
            None => return false,
        }
    } else {
        match rest.split_once(':') {
            Some((host, port)) => {
                if !port_ok(&format!(":{port}")) {
                    return false;
                }
                host
            }
            None => rest,
        }
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "[::1]"
    )
}

/// `""` or `:<digits>`.
fn port_ok(s: &str) -> bool {
    s.is_empty()
        || s.strip_prefix(':')
            .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn origins() {
        let ok = |s: &str| origin_allowed(&HeaderValue::from_str(s).unwrap());
        assert!(ok("http://localhost"));
        assert!(ok("http://localhost:3000"));
        assert!(ok("http://127.0.0.1:7377"));
        assert!(ok("https://LOCALHOST"));
        assert!(ok("http://[::1]:80"));
        assert!(!ok("http://evil.com"));
        assert!(!ok("http://localhost.evil.com"));
        assert!(!ok("http://127.0.0.1.nip.io"));
        assert!(!ok("http://localhost:abc"));
        assert!(!ok("null"));
        assert!(!ok("file://"));
    }

    #[test]
    fn loopback_only() {
        assert!(check_loopback("127.0.0.1:0".parse().unwrap()).is_ok());
        assert!(check_loopback("[::1]:7377".parse().unwrap()).is_ok());
        assert!(check_loopback("0.0.0.0:7377".parse().unwrap()).is_err());
        assert!(check_loopback("192.168.1.2:7377".parse().unwrap()).is_err());
    }

    #[test]
    fn compares_tokens() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
}
