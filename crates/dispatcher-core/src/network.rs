//! Networks at work (ARCHITECTURE.md §6): an environment's `[network]`
//! settings after interpolation ([`NetworkConfig`], carried by
//! [`PreparedRequest`](crate::transport::PreparedRequest)), and the report
//! of `network.diagnose` ([`Diagnosis`]).
//!
//! Core only describes them; the direct transport (`dispatcher-http`)
//! applies them and runs the diagnosis.

use std::fmt;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::secrets::Secret;

/// Where the docs page about corporate networks lives; hints point to it.
pub const WORK_GUIDE_URL: &str = "https://dispatche.rs/guides/work/";

/// An environment's network settings, resolved: templates rendered, paths
/// absolute. The default (system proxies, system roots, no client
/// certificate) is what a request without an environment gets.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct NetworkConfig {
    pub proxy: ProxyConfig,
    /// Extra trusted roots (a PEM bundle).
    pub ca_file: Option<PathBuf>,
    /// The client certificate for mTLS.
    pub client_identity: Option<ClientIdentity>,
}

impl NetworkConfig {
    /// Whether this is the default: nothing to apply.
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// `Debug` hides the proxy's credentials and the PKCS#12 password.
impl fmt::Debug for NetworkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetworkConfig")
            .field("proxy", &self.proxy)
            .field("ca_file", &self.ca_file)
            .field("client_identity", &self.client_identity)
            .finish()
    }
}

/// Which proxy direct-mode requests use.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum ProxyConfig {
    /// `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY`/`NO_PROXY` (either case), else
    /// the OS proxy settings: what reqwest does by default.
    #[default]
    System,
    /// Never a proxy, whatever the environment variables or the OS say.
    Off,
    /// This proxy for every request, except hosts matching `no_proxy`.
    Url {
        /// `http://` or `https://` proxy URL; may hold credentials (a
        /// secret password, masked like every secret).
        url: String,
        /// `NO_PROXY`-style entries.
        no_proxy: Vec<String>,
    },
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::System => f.write_str("System"),
            Self::Off => f.write_str("Off"),
            Self::Url { url, no_proxy } => f
                .debug_struct("Url")
                .field("url", &without_credentials(url))
                .field("no_proxy", no_proxy)
                .finish(),
        }
    }
}

/// A client certificate and its key.
#[derive(Clone, PartialEq, Eq)]
pub enum ClientIdentity {
    /// PEM files: the certificate chain and the private key.
    Pem { cert: PathBuf, key: PathBuf },
    /// A PKCS#12 file and its password (none: no password).
    Pkcs12 {
        file: PathBuf,
        password: Option<Secret>,
    },
}

impl fmt::Debug for ClientIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pem { cert, key } => f
                .debug_struct("Pem")
                .field("cert", cert)
                .field("key", key)
                .finish(),
            Self::Pkcs12 { file, password } => f
                .debug_struct("Pkcs12")
                .field("file", file)
                .field("password", &password.as_ref().map(|_| "••••"))
                .finish(),
        }
    }
}

/// `url` with any password replaced by `••••` (the user name is kept), for
/// display. Works on text that isn't a valid URL too (`me:pw@proxy:3128`).
pub fn without_credentials(url: &str) -> String {
    let start = url.find("://").map_or(0, |i| i + 3);
    let end = url[start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |i| start + i);
    let authority = &url[start..end];
    let Some(at) = authority.rfind('@') else {
        return url.to_owned();
    };
    let Some(colon) = authority[..at].find(':') else {
        return url.to_owned();
    };
    format!(
        "{}{}••••{}",
        &url[..start],
        &authority[..=colon],
        &url[start + at..]
    )
}

/// The report of `network.diagnose`: each step towards a URL (proxy, DNS,
/// TCP, TLS, HTTP), or only the configuration when there is no URL, with a
/// plain-words hint on failures.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Diagnosis {
    /// The URL checked, secrets masked. None: only the configuration was
    /// checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The environment whose `[network]` settings were used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// False when any check failed.
    pub ok: bool,
    /// The checks, in the order they ran.
    pub checks: Vec<DiagnosisCheck>,
    /// The proxy environment variables the sending process sees (the
    /// daemon's when one runs), passwords masked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proxy_env: Vec<ProxyEnvVar>,
    /// The server's certificate chain, as sent (leaf first), when the TLS
    /// handshake got that far.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<CertificateSummary>,
}

impl Diagnosis {
    /// Appends a check and keeps [`ok`](Self::ok) in step.
    pub fn push(&mut self, check: DiagnosisCheck) {
        self.checks.push(check);
        self.ok = !self.checks.iter().any(|c| c.status == CheckStatus::Fail);
    }
}

/// One step of a [`Diagnosis`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DiagnosisCheck {
    /// What was checked: `proxy`, `system_proxy`, `ca_file`,
    /// `client_cert`, `dns`, `tcp`, `proxy_connect`, `tls` or `http`.
    pub name: String,
    pub status: CheckStatus,
    /// What was found, in one line.
    pub summary: String,
    /// On a warning or failure: the likely cause and what to do, in plain
    /// words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// How long the step took.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<f64>,
}

impl DiagnosisCheck {
    pub fn new(name: &str, status: CheckStatus, summary: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            status,
            summary: summary.into(),
            hint: None,
            ms: None,
        }
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn ms(mut self, ms: f64) -> Self {
        self.ms = Some(ms);
        self
    }
}

/// How a check went.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    /// Works, but worth knowing (a setting that is ignored, a certificate
    /// about to expire).
    Warn,
    Fail,
    /// Not run, because an earlier step failed or it doesn't apply.
    Skipped,
}

/// A proxy environment variable and its value, password masked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProxyEnvVar {
    pub name: String,
    pub value: String,
}

/// The proxy environment variables reqwest reads, in the order it reads
/// them (the uppercase name wins).
pub const PROXY_ENV_VARS: [&str; 8] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// The proxy environment variables set in this process, passwords masked.
pub fn proxy_env_vars() -> Vec<ProxyEnvVar> {
    PROXY_ENV_VARS
        .iter()
        .filter_map(|name| {
            let value = std::env::var(name).ok()?;
            Some(ProxyEnvVar {
                name: (*name).to_owned(),
                value: without_credentials(&value),
            })
        })
        .collect()
}

/// One certificate of a chain, for display.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CertificateSummary {
    /// The subject, e.g. `CN=api.example.com, O=Example`.
    pub subject: String,
    /// Who signed it.
    pub issuer: String,
    /// Validity start (RFC 3339, UTC).
    pub not_before: String,
    /// Validity end (RFC 3339, UTC).
    pub not_after: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_credentials() {
        let config = NetworkConfig {
            proxy: ProxyConfig::Url {
                url: "http://me:hunter22@proxy.corp:8080".into(),
                no_proxy: vec![],
            },
            ca_file: None,
            client_identity: Some(ClientIdentity::Pkcs12 {
                file: "/x.p12".into(),
                password: Some(Secret::new("p12pass")),
            }),
        };
        let dbg = format!("{config:?}");
        assert!(!dbg.contains("hunter22"), "{dbg}");
        assert!(!dbg.contains("p12pass"), "{dbg}");
        assert!(dbg.contains("proxy.corp"), "{dbg}");
    }

    #[test]
    fn credentials_are_masked_for_display() {
        assert_eq!(
            without_credentials("http://me:pw@proxy:3128"),
            "http://me:••••@proxy:3128"
        );
        assert_eq!(
            without_credentials("me:pw@proxy:3128"),
            "me:••••@proxy:3128"
        );
        assert_eq!(
            without_credentials("http://me@proxy/a@b"),
            "http://me@proxy/a@b"
        );
        assert_eq!(without_credentials("proxy:3128"), "proxy:3128");
    }
}
