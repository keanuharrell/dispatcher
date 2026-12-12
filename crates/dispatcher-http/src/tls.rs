//! TLS pieces shared by the pooled client, the trace path and the
//! diagnosis: the rustls client config reqwest builds by default (platform
//! verifier, extra roots), an environment's `ca_file` and client
//! certificate, certificate summaries and plain-words explanations of TLS
//! errors.
//!
//! Key material is read from disk on demand and only kept inside rustls'
//! config; it never reaches a message, a log or `Debug`.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dispatcher_core::network::{CertificateSummary, ClientIdentity, WORK_GUIDE_URL};
use rustls::client::ResolvesClientCert;
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::sign::CertifiedKey;
use rustls::{CertificateError, SignatureScheme};

/// The crypto provider reqwest uses: the installed default, else aws-lc-rs.
pub(crate) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
}

/// `rustls-platform-verifier` (the OS trust store: the macOS keychain,
/// Windows' store, the system bundle on Linux) plus `extra_roots`.
pub(crate) fn platform_verifier(
    extra_roots: &[CertificateDer<'static>],
) -> Result<Arc<dyn ServerCertVerifier>, String> {
    let provider = provider();
    let verifier = if extra_roots.is_empty() {
        rustls_platform_verifier::Verifier::new(provider)
    } else {
        rustls_platform_verifier::Verifier::new_with_extra_roots(extra_roots.to_vec(), provider)
    }
    .map_err(|e| format!("cannot set up certificate verification: {e}"))?;
    Ok(Arc::new(verifier))
}

/// The client config reqwest builds by default (safe protocol versions,
/// ALPN `h2, http/1.1`) with `verifier` and `client` (a client certificate
/// resolver; `None`: no client authentication).
pub(crate) fn client_config(
    verifier: Arc<dyn ServerCertVerifier>,
    client: Option<Arc<dyn ResolvesClientCert>>,
) -> Result<rustls::ClientConfig, String> {
    let builder = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("cannot set up TLS: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier);
    let mut config = match client {
        Some(resolver) => builder.with_client_cert_resolver(resolver),
        None => builder.with_no_client_auth(),
    };
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

/// Reads a PEM bundle of root certificates (`ca_file`).
pub(crate) fn load_ca_file(path: &Path) -> Result<Vec<CertificateDer<'static>>, String> {
    let shown = path.display();
    let bytes = std::fs::read(path).map_err(|e| format!("ca_file {shown}: cannot read it: {e}"))?;
    let certs = CertificateDer::pem_slice_iter(&bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("ca_file {shown}: not a PEM certificate bundle: {e}"))?;
    if certs.is_empty() {
        return Err(format!(
            "ca_file {shown}: no certificates found (expected PEM blocks starting with \
             -----BEGIN CERTIFICATE-----; convert a DER file with \
             `openssl x509 -inform der -in root.cer -out root.pem`)"
        ));
    }
    Ok(certs)
}

/// Loads a client certificate chain and key, and checks they belong
/// together. Errors never include key material.
pub(crate) fn load_identity(identity: &ClientIdentity) -> Result<Arc<CertifiedKey>, String> {
    let (chain, key, what) = match identity {
        ClientIdentity::Pem { cert, key } => {
            let shown = cert.display();
            let bytes = std::fs::read(cert)
                .map_err(|e| format!("client_cert {shown}: cannot read it: {e}"))?;
            let chain = CertificateDer::pem_slice_iter(&bytes)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("client_cert {shown}: not a PEM certificate: {e}"))?;
            if chain.is_empty() {
                return Err(format!(
                    "client_cert {shown}: no certificate found (expected -----BEGIN CERTIFICATE-----)"
                ));
            }
            let key_shown = key.display();
            let key_bytes = std::fs::read(key)
                .map_err(|e| format!("client_key {key_shown}: cannot read it: {e}"))?;
            if String::from_utf8_lossy(&key_bytes).contains("ENCRYPTED PRIVATE KEY") {
                return Err(format!(
                    "client_key {key_shown}: the key is encrypted, which isn't supported; \
                     decrypt it (`openssl pkey -in key.pem -out key-plain.pem`) or use \
                     client_pkcs12 with a password secret"
                ));
            }
            let key = PrivateKeyDer::from_pem_slice(&key_bytes).map_err(|_| {
                format!(
                    "client_key {key_shown}: no private key found (expected a PEM PRIVATE KEY, \
                     RSA PRIVATE KEY or EC PRIVATE KEY block)"
                )
            })?;
            (chain, key, format!("client_cert {shown}"))
        }
        ClientIdentity::Pkcs12 { file, password } => {
            let shown = file.display();
            let bytes = std::fs::read(file)
                .map_err(|e| format!("client_pkcs12 {shown}: cannot read it: {e}"))?;
            let password = password.as_ref().map_or("", |p| p.expose());
            let store = p12_keystore::KeyStore::from_pkcs12(
                &bytes,
                password,
                p12_keystore::Pkcs12ImportPolicy::Relaxed,
            )
            .map_err(|e| {
                let hint = if password.is_empty() {
                    " (if it has a password, set client_pkcs12_password = \"{{p12_password}}\")"
                } else {
                    " (wrong password?)"
                };
                format!(
                    "client_pkcs12 {shown}: cannot open it: {}{hint}",
                    pkcs12_reason(&e)
                )
            })?;
            let Some((_, chain)) = store.private_key_chain() else {
                return Err(format!(
                    "client_pkcs12 {shown}: it holds no private key with a certificate"
                ));
            };
            let certs: Vec<CertificateDer<'static>> = chain
                .certs()
                .iter()
                .map(|c| CertificateDer::from(c.as_der().to_vec()))
                .collect();
            if certs.is_empty() {
                return Err(format!("client_pkcs12 {shown}: the key has no certificate"));
            }
            let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(chain.key().as_der().to_vec()));
            (certs, key, format!("client_pkcs12 {shown}"))
        }
    };
    let key = CertifiedKey::from_der(chain, key, &provider()).map_err(|e| match e {
        rustls::Error::InconsistentKeys(_) => {
            format!("{what}: the private key doesn't match the certificate")
        }
        other => format!("{what}: unusable key: {other}"),
    })?;
    Ok(Arc::new(key))
}

/// A PKCS#12 error in words, without echoing anything from the file.
fn pkcs12_reason(e: &p12_keystore::error::Error) -> String {
    let text = e.to_string();
    if text.to_ascii_lowercase().contains("mac") {
        "the password doesn't match".to_owned()
    } else {
        text
    }
}

/// Sends the configured client certificate when the server asks for one,
/// and remembers that it asked (for the diagnosis).
#[derive(Debug, Default)]
pub(crate) struct ClientCert {
    key: Option<Arc<CertifiedKey>>,
    asked: AtomicBool,
}

impl ClientCert {
    pub(crate) fn new(key: Option<Arc<CertifiedKey>>) -> Self {
        Self {
            key,
            asked: AtomicBool::new(false),
        }
    }

    /// Whether the server asked for a client certificate.
    pub(crate) fn asked(&self) -> bool {
        self.asked.load(Ordering::Relaxed)
    }
}

impl ResolvesClientCert for ClientCert {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        _sigschemes: &[SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        self.asked.store(true, Ordering::Relaxed);
        self.key.clone()
    }

    fn has_certs(&self) -> bool {
        self.key.is_some()
    }
}

/// A certificate's subject, issuer and validity, if it parses.
pub(crate) fn summarize(der: &[u8]) -> Option<CertificateSummary> {
    let (_, cert) = x509_parser::parse_x509_certificate(der).ok()?;
    let validity = cert.validity();
    Some(CertificateSummary {
        subject: cert.subject().to_string(),
        issuer: cert.issuer().to_string(),
        not_before: rfc3339(validity.not_before.timestamp()),
        not_after: rfc3339(validity.not_after.timestamp()),
    })
}

/// Seconds until a certificate expires (negative: expired).
pub(crate) fn expires_in(der: &[u8]) -> Option<i64> {
    let (_, cert) = x509_parser::parse_x509_certificate(der).ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(cert.validity().not_after.timestamp() - i64::try_from(now).ok()?)
}

/// A Unix timestamp as `YYYY-MM-DDTHH:MM:SSZ`.
fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// The likely cause of a TLS failure and what to do, in plain words.
pub(crate) fn explain(error: &rustls::Error, issuer: Option<&str>) -> (String, String) {
    let ca_hint = format!(
        "If your company inspects TLS traffic or runs an internal CA, install its root \
         certificate in Keychain Access (System keychain, set to Always Trust) or point the \
         environment's ca_file at it. See {WORK_GUIDE_URL}"
    );
    match error {
        rustls::Error::InvalidCertificate(cert) => match cert {
            CertificateError::UnknownIssuer => {
                let by = issuer
                    .map(|i| format!(" (issued by {i})"))
                    .unwrap_or_default();
                (
                    format!("certificate signed by an unknown authority{by}"),
                    format!("Is your company's root CA installed? {ca_hint}"),
                )
            }
            CertificateError::Expired | CertificateError::ExpiredContext { .. } => (
                "the server's certificate has expired".to_owned(),
                "The server needs a renewed certificate; check your clock too.".to_owned(),
            ),
            CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => (
                "the server's certificate is not valid yet".to_owned(),
                "Check your computer's clock.".to_owned(),
            ),
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => (
                "the certificate is for a different host name".to_owned(),
                "Use the host name the certificate was issued for, or a proxy is answering with \
                 its own certificate."
                    .to_owned(),
            ),
            CertificateError::Revoked => (
                "the server's certificate was revoked".to_owned(),
                "The server needs a new certificate.".to_owned(),
            ),
            other => (
                format!("the server's certificate was rejected: {other:?}"),
                ca_hint,
            ),
        },
        rustls::Error::AlertReceived(alert) => {
            use rustls::AlertDescription as A;
            match alert {
                A::CertificateRequired
                | A::BadCertificate
                | A::CertificateUnknown
                | A::UnknownCA
                | A::AccessDenied => (
                    format!("the server rejected the client certificate ({alert:?})"),
                    format!(
                        "The server wants a client certificate it trusts (mTLS): set client_cert + \
                         client_key, or client_pkcs12, in the environment's [network]. See \
                         {WORK_GUIDE_URL}"
                    ),
                ),
                A::HandshakeFailure | A::ProtocolVersion | A::InsufficientSecurity => (
                    format!("the server refused the TLS handshake ({alert:?})"),
                    "No protocol version or cipher in common, or the server requires a client \
                     certificate."
                        .to_owned(),
                ),
                other => (
                    format!("the server ended the TLS handshake ({other:?})"),
                    String::new(),
                ),
            }
        }
        rustls::Error::InvalidMessage(_) | rustls::Error::InappropriateMessage { .. } => (
            "the other side doesn't speak TLS".to_owned(),
            "Is this an http:// service, or is a proxy or captive portal answering instead?"
                .to_owned(),
        ),
        other => (format!("TLS handshake failed: {other}"), String::new()),
    }
}

/// The rustls error in an I/O error's chain (tokio-rustls wraps it).
pub(crate) fn rustls_error<'a>(
    e: &'a (dyn std::error::Error + 'static),
) -> Option<&'a rustls::Error> {
    crate::engine::causes(e).find_map(|err| err.downcast_ref::<rustls::Error>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_timestamps() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_798_761_599), "2026-12-31T23:59:59Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
    }
}
