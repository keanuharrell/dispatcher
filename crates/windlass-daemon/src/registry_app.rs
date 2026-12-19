//! [`RegistryApp`]: the [`DaemonApp`] of an app whose daemon serves its
//! registry and nothing else (optionally MCP over HTTP too, with the
//! `mcp-http` feature), so the app writes no [`DaemonApp`](crate::DaemonApp)
//! of its own.

use std::sync::Arc;

use windlass_core::Product;
use windlass_core::action::Registry;
use windlass_protocol::{Backend, NoRuntime, RegistryBackend, WireEvent};

#[cfg(not(feature = "mcp-http"))]
use crate::DaemonApp;

/// Why a [`RegistryApp`] couldn't start.
#[derive(Debug, thiserror::Error)]
pub enum RegistryAppError {
    /// The MCP HTTP endpoint couldn't start (address, token file).
    #[error("MCP over HTTP: {0}")]
    McpHttp(String),
}

/// A ready [`DaemonApp`]: serves `registry` over a [`RegistryBackend`] (or
/// the backend given), and with [`with_mcp_http`](Self::with_mcp_http) the
/// MCP HTTP endpoint (bound before the socket, so a bad address or token
/// file fails the start; pins the daemon against replacement).
pub struct RegistryApp<P: Product> {
    registry: Arc<Registry<P>>,
    backend: Arc<dyn Backend<Event = P::Event>>,
    #[cfg(feature = "mcp-http")]
    mcp: Option<mcp::McpHttp>,
}

impl<P: Product> std::fmt::Debug for RegistryApp<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistryApp")
            .field("registry", &self.registry)
            .finish_non_exhaustive()
    }
}

impl<P> RegistryApp<P>
where
    P: Product,
    P::Event: WireEvent,
{
    /// Serves `registry` over a [`RegistryBackend`] whose jobs spawn on the
    /// current runtime: call it inside the runtime the daemon runs on.
    pub fn new(registry: Arc<Registry<P>>) -> Result<Self, NoRuntime> {
        let backend = Arc::new(RegistryBackend::try_tokio(Arc::clone(&registry))?);
        Ok(Self::with_backend(registry, backend))
    }

    /// Serves `backend` (over `registry`: its jobs and approvals are the
    /// daemon's work).
    pub fn with_backend(
        registry: Arc<Registry<P>>,
        backend: Arc<dyn Backend<Event = P::Event>>,
    ) -> Self {
        Self {
            registry,
            backend,
            #[cfg(feature = "mcp-http")]
            mcp: None,
        }
    }
}

#[cfg(not(feature = "mcp-http"))]
impl<P> DaemonApp for RegistryApp<P>
where
    P: Product,
    P::Event: WireEvent,
{
    type Product = P;
    type Error = RegistryAppError;

    fn registry(&self) -> &Arc<Registry<P>> {
        &self.registry
    }

    fn backend(&self) -> Arc<dyn Backend<Event = P::Event>> {
        Arc::clone(&self.backend)
    }
}

#[cfg(feature = "mcp-http")]
mod mcp {
    use std::path::Path;
    use std::sync::{Arc, Mutex, PoisonError};

    use tokio::net::TcpListener;
    use tokio::task::JoinSet;
    use windlass_core::Product;
    use windlass_core::action::{CancellationToken, Registry};
    use windlass_mcp::McpProduct;
    use windlass_mcp::http_token::McpHttpConfig;
    use windlass_protocol::{Backend, WireEvent};

    use super::{RegistryApp, RegistryAppError};
    use crate::DaemonApp;

    /// The endpoint's settings, and its listener between `start` and
    /// `spawn_tasks`.
    pub(super) struct McpHttp {
        product: Arc<McpProduct>,
        config: McpHttpConfig,
        listener: Mutex<Option<(TcpListener, String)>>,
    }

    impl<P> RegistryApp<P>
    where
        P: Product,
        P::Event: WireEvent,
    {
        /// Also serves MCP over streamable HTTP: `product`'s tools, on
        /// `config`'s loopback address, behind its bearer token and the
        /// origin guard (`windlass_mcp::http`). Each session runs in this
        /// daemon as `Caller::Mcp`; `?root=` on the URL names its client
        /// root.
        #[must_use]
        pub fn with_mcp_http(mut self, product: Arc<McpProduct>, config: McpHttpConfig) -> Self {
            self.mcp = Some(McpHttp {
                product,
                config,
                listener: Mutex::new(None),
            });
            self
        }
    }

    impl<P> DaemonApp for RegistryApp<P>
    where
        P: Product,
        P::Event: WireEvent,
    {
        type Product = P;
        type Error = RegistryAppError;

        fn registry(&self) -> &Arc<Registry<P>> {
            &self.registry
        }

        fn backend(&self) -> Arc<dyn Backend<Event = P::Event>> {
            Arc::clone(&self.backend)
        }

        /// Binds the MCP HTTP endpoint before the socket.
        async fn start(&self, _socket: &Path) -> Result<(), RegistryAppError> {
            if let Some(mcp) = &self.mcp {
                let bound = windlass_mcp::http_token::bind(&mcp.config)
                    .await
                    .map_err(RegistryAppError::McpHttp)?;
                *mcp.listener.lock().unwrap_or_else(PoisonError::into_inner) = Some(bound);
            }
            Ok(())
        }

        fn spawn_tasks(&self, tasks: &mut JoinSet<()>, stop: &CancellationToken) {
            let Some(mcp) = &self.mcp else { return };
            let bound = mcp
                .listener
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some((listener, token)) = bound {
                let backend = Arc::clone(&self.backend);
                let product = Arc::clone(&mcp.product);
                let stop = stop.clone();
                tasks.spawn(async move {
                    let shutdown = async move { stop.cancelled().await };
                    if let Err(e) =
                        windlass_mcp::http::serve(product, listener, backend, token, shutdown).await
                    {
                        tracing::error!(error = %e, "the MCP HTTP server failed");
                    }
                });
            }
        }

        /// A replacement wouldn't serve MCP over HTTP.
        fn pinned(&self) -> Option<String> {
            self.mcp
                .is_some()
                .then(|| "serving MCP over HTTP".to_owned())
        }
    }
}
