//! Per-environment network settings on the direct transport
//! (ARCHITECTURE.md §6, "Networks at work"): one pooled reqwest client and
//! one trace-path config per distinct [`NetworkConfig`], built on first
//! use and rebuilt when a certificate file changes on disk.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use dispatcher_core::network::{ClientIdentity, NetworkConfig, ProxyConfig, without_credentials};
use dispatcher_core::transport::{TransportError, TransportErrorKind};
use hyper_util::client::proxy::matcher::Matcher;
use rustls::client::ResolvesClientCert;
use rustls::pki_types::CertificateDer;

use crate::tls::{self, ClientCert};
use crate::trace::Tracer;

/// How many distinct configurations are kept before the cache starts over.
const MAX_CLIENTS: usize = 16;

/// A client and trace config for one [`NetworkConfig`].
pub(crate) struct NetClient {
    pub client: reqwest::Client,
    pub tracer: Arc<Tracer>,
}

/// The clients built so far, by a hash of their configuration (paths,
/// certificate files' modification times, proxy URL and password).
#[derive(Default)]
pub(crate) struct NetClients {
    by_key: Mutex<HashMap<u64, Arc<NetClient>>>,
}

impl std::fmt::Debug for NetClients {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.by_key.lock().map(|m| m.len()).unwrap_or_default();
        f.debug_struct("NetClients").field("count", &count).finish()
    }
}

impl NetClients {
    /// The client for `config`, built if needed. `base_roots` are the
    /// transport's own extra roots (DER), trusted in every configuration.
    pub(crate) fn get(
        &self,
        config: &NetworkConfig,
        base_roots: &[Vec<u8>],
    ) -> Result<Arc<NetClient>, TransportError> {
        let key = key(config);
        if let Some(client) = self
            .by_key
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return Ok(Arc::clone(client));
        }
        let built = Arc::new(
            build(config, base_roots)
                .map_err(|m| TransportError::new(TransportErrorKind::InvalidRequest, m))?,
        );
        let mut map = self.by_key.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= MAX_CLIENTS {
            map.clear();
        }
        map.insert(key, Arc::clone(&built));
        Ok(built)
    }
}

/// Hashes everything that changes the client. Certificate files count by
/// path, size and modification time, so editing one takes effect on the
/// next send.
fn key(config: &NetworkConfig) -> u64 {
    fn file(hasher: &mut DefaultHasher, path: &Path) {
        path.hash(hasher);
        if let Ok(meta) = std::fs::metadata(path) {
            meta.len().hash(hasher);
            meta.modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .hash(hasher);
        }
    }
    let mut hasher = DefaultHasher::new();
    match &config.proxy {
        ProxyConfig::System => 0u8.hash(&mut hasher),
        ProxyConfig::Off => 1u8.hash(&mut hasher),
        ProxyConfig::Url { url, no_proxy } => {
            2u8.hash(&mut hasher);
            url.hash(&mut hasher);
            no_proxy.hash(&mut hasher);
        }
    }
    if let Some(ca) = &config.ca_file {
        file(&mut hasher, ca);
    }
    match &config.client_identity {
        None => {}
        Some(ClientIdentity::Pem { cert, key }) => {
            file(&mut hasher, cert);
            file(&mut hasher, key);
        }
        Some(ClientIdentity::Pkcs12 {
            file: path,
            password,
        }) => {
            file(&mut hasher, path);
            password.as_ref().map(|p| p.expose()).hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// The trusted extra roots of `config`: the transport's plus `ca_file`'s.
pub(crate) fn roots(
    config: &NetworkConfig,
    base_roots: &[Vec<u8>],
) -> Result<Vec<CertificateDer<'static>>, String> {
    let mut roots: Vec<CertificateDer<'static>> = base_roots
        .iter()
        .map(|der| CertificateDer::from(der.clone()))
        .collect();
    if let Some(path) = &config.ca_file {
        roots.extend(tls::load_ca_file(path)?);
    }
    Ok(roots)
}

/// The proxy matcher for `config`, as reqwest decides: the system's
/// (environment variables, then OS settings), none, or the given proxy.
pub(crate) fn matcher(proxy: &ProxyConfig) -> Matcher {
    match proxy {
        ProxyConfig::System => Matcher::from_system(),
        ProxyConfig::Off => Matcher::builder().build(),
        ProxyConfig::Url { url, no_proxy } => Matcher::builder()
            .all(url.clone())
            .no(no_proxy.join(","))
            .build(),
    }
}

fn build(config: &NetworkConfig, base_roots: &[Vec<u8>]) -> Result<NetClient, String> {
    let roots = roots(config, base_roots)?;
    let identity = config
        .client_identity
        .as_ref()
        .map(tls::load_identity)
        .transpose()?;
    let verifier = tls::platform_verifier(&roots)?;
    let resolver =
        identity.map(|key| Arc::new(ClientCert::new(Some(key))) as Arc<dyn ResolvesClientCert>);
    let tls_config = tls::client_config(verifier, resolver)?;
    let mut builder = reqwest::Client::builder()
        // Redirects are followed by the engine so hops are recorded per request.
        .redirect(reqwest::redirect::Policy::none())
        .tls_backend_preconfigured(tls_config.clone());
    builder = match &config.proxy {
        ProxyConfig::System => builder,
        ProxyConfig::Off => builder.no_proxy(),
        ProxyConfig::Url { url, no_proxy } => {
            let proxy = reqwest::Proxy::all(url.as_str())
                .map_err(|e| format!("proxy {}: {e}", without_credentials(url)))?
                .no_proxy(reqwest::NoProxy::from_string(&no_proxy.join(",")));
            builder.proxy(proxy)
        }
    };
    let client = builder
        .build()
        .map_err(|e| format!("cannot build HTTP client: {e}"))?;
    Ok(NetClient {
        client,
        tracer: Arc::new(Tracer::with_config(tls_config, matcher(&config.proxy))),
    })
}
