//! Variable interpolation and request preparation (ARCHITECTURE.md §5,
//! Interpolation).
//!
//! - [`parse`] splits a template into [`Segment`]s with byte ranges. The UI
//!   reuses it to highlight variables.
//! - [`Scope`] resolves variable names through the precedence layers.
//! - [`prepare`] turns a [`Request`] into a [`PreparedRequest`]: every
//!   `{{variable}}` resolved, query params in the URL, the body as bytes.
//!
//! # Syntax
//!
//! - `{{ name }}`: a variable. Whitespace inside the braces is ignored. Names
//!   match `[A-Za-z_][A-Za-z0-9_.-]*`.
//! - `\{{`: a literal `{{`. It is the only escape; any other backslash is
//!   literal text.
//! - `{{$name}}`: reserved for built-in dynamic values. M1 supports only
//!   `{{$env.NAME}}`, which reads the process environment when the scope
//!   allows it ([`Scope::allow_process_env`], off by default). Anything else
//!   fails with [`PrepareError::UnsupportedDynamic`].
//! - An unterminated `{{` is an error ([`TemplateError::Unterminated`]).
//!
//! Variable values are inserted verbatim: they are not interpolated again
//! (a value of `{{x}}` stays `{{x}}`) and not escaped for JSON or anything
//! else.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use crate::model::{Body, KeyValue, NetworkSettings, Request};
use crate::network::{ClientIdentity, NetworkConfig, ProxyConfig};
use crate::secrets::{Secret, SecretError, SecretKey, SecretStore};
use crate::state::RunVar;
use crate::transport::{Header, PreparedBody, PreparedRequest};
use crate::workspace::Workspace;

/// One piece of a parsed template. Ranges are byte ranges in the template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Segment {
    /// Literal text, with `\{{` escapes already turned into `{{`.
    Literal {
        /// The text to output.
        text: String,
        /// Source range, escapes included.
        range: Range<usize>,
    },
    /// `{{ name }}`.
    Variable {
        /// The trimmed name.
        name: String,
        /// Source range, braces included.
        range: Range<usize>,
    },
    /// `{{$name}}`: a built-in dynamic value.
    Dynamic {
        /// The name without the `$`, such as `env.HOME` or `uuid`.
        name: String,
        /// Source range, braces included.
        range: Range<usize>,
    },
}

impl Segment {
    /// The segment's byte range in the template.
    pub fn range(&self) -> Range<usize> {
        match self {
            Self::Literal { range, .. }
            | Self::Variable { range, .. }
            | Self::Dynamic { range, .. } => range.clone(),
        }
    }
}

/// A template that doesn't parse.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TemplateError {
    /// A `{{` with no `}}` after it.
    #[error("unterminated `{{{{` at byte {position}")]
    Unterminated {
        /// Byte offset of the `{{`.
        position: usize,
    },
    /// The text between the braces isn't a valid name.
    #[error("invalid variable name {name:?} at byte {}", range.start)]
    InvalidName {
        /// The trimmed text between the braces.
        name: String,
        /// Source range, braces included.
        range: Range<usize>,
    },
}

/// Parses a template into segments. Adjacent literal text (including escapes)
/// is merged into one [`Segment::Literal`]; an empty template gives no
/// segments.
pub fn parse(template: &str) -> Result<Vec<Segment>, TemplateError> {
    let bytes = template.as_bytes();
    let mut segments = Vec::new();
    let mut literal = String::new();
    let mut literal_start = 0;
    // Start of source text not yet copied into `literal`.
    let mut copied = 0;
    let mut i = 0;
    // Every index we slice at is the position of an ASCII byte (`\`, `{`, `}`)
    // or one past it, so it is a char boundary.
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes[i + 1..].starts_with(b"{{") {
            literal.push_str(&template[copied..i]);
            literal.push_str("{{");
            i += 3;
            copied = i;
        } else if bytes[i..].starts_with(b"{{") {
            literal.push_str(&template[copied..i]);
            if !literal.is_empty() {
                segments.push(Segment::Literal {
                    text: std::mem::take(&mut literal),
                    range: literal_start..i,
                });
            }
            let close = template[i + 2..]
                .find("}}")
                .ok_or(TemplateError::Unterminated { position: i })?;
            let end = i + 2 + close + 2;
            let name = template[i + 2..i + 2 + close].trim();
            let range = i..end;
            let segment = match name.strip_prefix('$') {
                Some(dynamic) if is_name(dynamic) => Segment::Dynamic {
                    name: dynamic.to_owned(),
                    range,
                },
                None if is_name(name) => Segment::Variable {
                    name: name.to_owned(),
                    range,
                },
                _ => {
                    return Err(TemplateError::InvalidName {
                        name: name.to_owned(),
                        range,
                    });
                }
            };
            segments.push(segment);
            i = end;
            copied = i;
            literal_start = i;
        } else {
            i += 1;
        }
    }
    literal.push_str(&template[copied..]);
    if !literal.is_empty() {
        segments.push(Segment::Literal {
            text: literal,
            range: literal_start..template.len(),
        });
    }
    Ok(segments)
}

/// `[A-Za-z_][A-Za-z0-9_.-]*`
fn is_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Where a resolved value came from, highest precedence first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Layer {
    /// Passed to this invocation (`--var`, `request.send` vars, agents).
    Invocation,
    /// Captured by an earlier request of the same run (`[capture]`).
    Run,
    /// `.dispatcher/local.toml` `[vars]`.
    Local,
    /// A secret declared by the environment, from the [`SecretStore`].
    Secret,
    /// The environment's `[vars]`.
    Environment,
    /// The manifest's `[vars]`.
    Workspace,
    /// `{{$env.NAME}}`: the process environment.
    ProcessEnv,
}

/// A resolved variable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolved {
    /// A plain value.
    Plain {
        /// The value.
        value: String,
        /// Where it came from.
        layer: Layer,
    },
    /// A secret value ([`Layer::Secret`]); must be masked when shown.
    Secret(Secret),
}

impl Resolved {
    /// The layer the value came from.
    pub fn layer(&self) -> Layer {
        match self {
            Self::Plain { layer, .. } => *layer,
            Self::Secret(_) => Layer::Secret,
        }
    }

    /// The value. For secrets this exposes it.
    pub fn expose(&self) -> &str {
        match self {
            Self::Plain { value, .. } => value,
            Self::Secret(s) => s.expose(),
        }
    }
}

/// Errors from building a [`Scope`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ScopeError {
    /// No environment with this key exists.
    #[error("unknown environment {name:?} (available: {})", available.join(", "))]
    UnknownEnvironment {
        /// The requested key.
        name: String,
        /// The environments that exist.
        available: Vec<String>,
    },
}

/// The environment's secrets: where to look them up. Which names are
/// secrets is [`VarLayers::secrets`].
#[derive(Debug)]
struct SecretLayer<'a> {
    store: &'a dyn SecretStore,
    workspace_id: String,
    environment: String,
}

/// The variable layers of a send, without the secret store: what
/// [`Scope::resolve`] looks names up in, and what the approval policy
/// (`policy::target`) resolves URLs with. Both go through
/// [`candidates`](Self::candidates), so they can't disagree on which layer
/// a name comes from.
#[derive(Clone, Debug, Default)]
pub struct VarLayers {
    /// Invocation vars (`--var`, `request.send` `vars`).
    pub invocation: IndexMap<String, String>,
    /// Values captured earlier in the run (`[capture]`).
    pub run: IndexMap<String, RunVar>,
    /// `.dispatcher/local.toml` `[vars]`.
    pub local: IndexMap<String, String>,
    /// The names the environment declares as secrets.
    pub secrets: Vec<String>,
    /// The environment's `[vars]`.
    pub environment: IndexMap<String, String>,
    /// The manifest's `[vars]`.
    pub workspace: IndexMap<String, String>,
}

/// One place a variable name may resolve from, in [`VarLayers::candidates`].
#[derive(Clone, Copy, Debug)]
pub enum Candidate<'a> {
    /// A plain value: final.
    Plain {
        /// The value.
        value: &'a str,
        /// Its layer ([`Layer::Invocation`], [`Layer::Run`],
        /// [`Layer::Local`], [`Layer::Environment`] or [`Layer::Workspace`]).
        layer: Layer,
    },
    /// A secret captured earlier in the run: final.
    RunSecret(&'a Secret),
    /// A secret the environment declares: final if the secret store has a
    /// value, otherwise the next candidate applies.
    DeclaredSecret,
}

impl VarLayers {
    /// The layers of `workspace` in environment `env` (a key; an unknown
    /// one contributes nothing), with `invocation` vars and no run vars.
    pub fn for_workspace(
        workspace: &Workspace,
        env: Option<&str>,
        invocation: IndexMap<String, String>,
    ) -> Self {
        let mut layers = Self {
            invocation,
            local: workspace
                .local()
                .map(|l| l.vars.clone())
                .unwrap_or_default(),
            workspace: workspace.manifest().vars.clone(),
            ..Self::default()
        };
        if let Some(e) = env.and_then(|k| workspace.environment(k)) {
            layers.environment = e.vars.clone();
            layers.secrets = e.secrets.keys().cloned().collect();
        }
        layers
    }

    /// Where `name` may come from, highest precedence first: invocation,
    /// run, local, a declared secret, the environment's vars, the
    /// workspace's vars.
    pub fn candidates<'a>(&'a self, name: &'a str) -> impl Iterator<Item = Candidate<'a>> + 'a {
        let plain = |map: &'a IndexMap<String, String>, layer| {
            map.get(name).map(|v| Candidate::Plain {
                value: v.as_str(),
                layer,
            })
        };
        [
            plain(&self.invocation, Layer::Invocation),
            self.run.get(name).map(|var| {
                if var.secret {
                    Candidate::RunSecret(&var.value)
                } else {
                    Candidate::Plain {
                        value: var.value.expose(),
                        layer: Layer::Run,
                    }
                }
            }),
            plain(&self.local, Layer::Local),
            self.secrets
                .iter()
                .any(|s| s == name)
                .then_some(Candidate::DeclaredSecret),
            plain(&self.environment, Layer::Environment),
            plain(&self.workspace, Layer::Workspace),
        ]
        .into_iter()
        .flatten()
    }
}

/// Resolves variable names through the precedence layers, highest first:
///
/// 1. invocation vars
/// 2. run vars: values captured by earlier requests of the same run
///    (secret ones resolve as secrets)
/// 3. `.dispatcher/local.toml` `[vars]`
/// 4. the environment's secrets, from a [`SecretStore`]
/// 5. the environment's `[vars]`
/// 6. the manifest's `[vars]`
///
/// A declared secret with no stored value doesn't resolve (it is never an
/// empty string); lookup falls through to the lower layers. Values are not
/// interpolated recursively.
///
/// Secrets are looked up lazily, only for names a template uses, so an OS
/// keychain prompts only for secrets that are needed.
#[derive(Debug, Default)]
pub struct Scope<'a> {
    layers: VarLayers,
    secrets: Option<SecretLayer<'a>>,
    environment: Option<String>,
    process_env: bool,
    /// The environment's `[network]` table, rendered by [`prepare`].
    network: NetworkSettings,
    /// The workspace root, for relative paths in `network`.
    root: Option<PathBuf>,
}

impl<'a> Scope<'a> {
    /// The scope for sending requests of `workspace` in environment `env`.
    ///
    /// With `env` `None`, the manifest's `default_environment` is used; with
    /// no default either, there is no environment (no environment vars or
    /// secrets). A named environment that doesn't exist is an error, whether
    /// it was passed or is the default.
    pub fn for_workspace(
        workspace: &Workspace,
        env: Option<&str>,
        invocation_vars: IndexMap<String, String>,
        secrets: &'a dyn SecretStore,
    ) -> Result<Self, ScopeError> {
        let manifest = workspace.manifest();
        let env_key = env.or(manifest.default_environment.as_deref());
        let mut scope = Self {
            layers: VarLayers::for_workspace(workspace, env_key, invocation_vars),
            ..Self::default()
        };
        if let Some(key) = env_key {
            let environment =
                workspace
                    .environment(key)
                    .ok_or_else(|| ScopeError::UnknownEnvironment {
                        name: key.to_owned(),
                        available: workspace
                            .environments()
                            .map(|(k, _)| k.to_owned())
                            .collect(),
                    })?;
            scope.network = environment.network.clone();
            scope.secrets = Some(SecretLayer {
                store: secrets,
                workspace_id: manifest.id.clone(),
                environment: key.to_owned(),
            });
            scope.environment = Some(key.to_owned());
        }
        Ok(scope)
    }

    /// A scope with only invocation vars: no workspace, environment or secrets.
    pub fn from_vars(vars: IndexMap<String, String>) -> Self {
        Self {
            layers: VarLayers {
                invocation: vars,
                ..VarLayers::default()
            },
            ..Self::default()
        }
    }

    /// Adds values captured earlier in the run, below invocation vars and
    /// above everything else.
    pub fn with_run_vars(mut self, run: IndexMap<String, RunVar>) -> Self {
        self.layers.run = run;
        self
    }

    /// The workspace root: relative paths in the environment's `[network]`
    /// table (`ca_file`, client certificates) are resolved against it.
    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = Some(root.into());
        self
    }

    /// Allow or forbid `{{$env.NAME}}` (forbidden by default).
    pub fn allow_process_env(mut self, allow: bool) -> Self {
        self.process_env = allow;
        self
    }

    /// Whether `{{$env.NAME}}` may read the process environment.
    pub fn process_env_allowed(&self) -> bool {
        self.process_env
    }

    /// The environment in use, if any.
    pub fn environment(&self) -> Option<&str> {
        self.environment.as_deref()
    }

    /// Resolves a variable name (not a `$` dynamic value). `Ok(None)` means
    /// no layer has it.
    pub fn resolve(&self, name: &str) -> Result<Option<Resolved>, SecretError> {
        for candidate in self.layers.candidates(name) {
            match candidate {
                Candidate::Plain { value, layer } => {
                    return Ok(Some(Resolved::Plain {
                        value: value.to_owned(),
                        layer,
                    }));
                }
                Candidate::RunSecret(secret) => return Ok(Some(Resolved::Secret(secret.clone()))),
                Candidate::DeclaredSecret => {
                    if let Some(layer) = &self.secrets {
                        let key = SecretKey::new(&layer.workspace_id, &layer.environment, name);
                        if let Some(secret) = layer.store.get(&key)? {
                            return Ok(Some(Resolved::Secret(secret)));
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    /// Resolves a dynamic value (`name` without the `$`).
    fn resolve_dynamic(&self, name: &str) -> Result<Option<Resolved>, PrepareError> {
        let Some(var) = name.strip_prefix("env.") else {
            return Err(PrepareError::UnsupportedDynamic(name.to_owned()));
        };
        if !self.process_env {
            return Err(PrepareError::ProcessEnvNotAllowed(var.to_owned()));
        }
        Ok(std::env::var(var).ok().map(|value| Resolved::Plain {
            value,
            layer: Layer::ProcessEnv,
        }))
    }
}

/// Why a request couldn't be prepared.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PrepareError {
    /// A field's template doesn't parse.
    #[error("{field}: {source}")]
    Template {
        /// Which field, such as `url` or `headers[1].value`.
        field: String,
        /// The parse error.
        #[source]
        source: TemplateError,
    },
    /// Variables no layer defines, across the whole request: deduplicated, in
    /// order of first appearance. Dynamic values appear as `$env.NAME`.
    #[error("missing variables: {}", .0.join(", "))]
    MissingVariables(Vec<String>),
    /// A `{{$name}}` that isn't supported.
    #[error("unsupported dynamic value ${0}")]
    UnsupportedDynamic(String),
    /// `{{$env.NAME}}` was used, but the scope doesn't allow process
    /// environment access.
    #[error("{{{{$env.{0}}}}} reads the process environment, which is not allowed here")]
    ProcessEnvNotAllowed(String),
    /// The interpolated URL isn't an absolute `http` or `https` URL. Secret
    /// values in `url` are masked.
    #[error("invalid URL {url:?}: {reason}")]
    InvalidUrl {
        /// The interpolated URL, with secrets masked.
        url: String,
        /// What's wrong with it.
        reason: String,
    },
    /// The environment's `[network]` table is invalid. Secret values in
    /// `reason` are masked.
    #[error("network.{field}: {reason}")]
    Network {
        /// Which key, such as `proxy` or `ca_file`.
        field: String,
        /// What's wrong with it.
        reason: String,
    },
    /// The secret store failed.
    #[error(transparent)]
    Secret(#[from] SecretError),
}

/// Characters left as-is in query names and values: RFC 3986 unreserved.
/// Everything else is percent-encoded, so a space becomes `%20`.
const QUERY_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

const JSON: &str = "application/json";
const TEXT: &str = "text/plain; charset=utf-8";
const FORM: &str = "application/x-www-form-urlencoded";

/// Interpolates `request` in `scope` and encodes it for the wire.
///
/// - The URL, query names and values, header names and values, body content
///   and form fields are interpolated. Disabled entries are skipped.
/// - Every missing variable in the whole request is reported at once in
///   [`PrepareError::MissingVariables`].
/// - The URL must be an absolute `http`/`https` URL. Enabled query params are
///   percent-encoded and appended after any query already in the URL.
/// - Bodies: JSON and text are sent as their UTF-8 bytes; forms are encoded as
///   `application/x-www-form-urlencoded`. JSON is not validated: the editor
///   shows JSON errors, but sending invalid JSON is allowed.
/// - A `Content-Type` header is added for the body type (`application/json`,
///   the text body's `content_type` or `text/plain; charset=utf-8`, or the
///   form type) unless an enabled header already sets one (case-insensitive).
/// - `secret_values` lists every secret value used, for masking.
/// - The environment's `[network]` table is rendered into
///   [`PreparedRequest::network`] (see [`NetworkConfig`]).
pub fn prepare(request: &Request, scope: &Scope<'_>) -> Result<PreparedRequest, PrepareError> {
    let mut ctx = Context::new(scope);

    let url = ctx.render("url", &request.url)?;
    let query = ctx.render_pairs("query", &request.query)?;
    let mut headers: Vec<Header> = ctx
        .render_pairs("headers", &request.headers)?
        .into_iter()
        .map(|(name, value)| Header { name, value })
        .collect();
    let (body, content_type) = match &request.body {
        Body::None => (PreparedBody::None, None),
        Body::Json { content } => (ctx.render_body(content)?, Some(JSON.to_owned())),
        Body::Text {
            content,
            content_type,
        } => (
            ctx.render_body(content)?,
            Some(content_type.clone().unwrap_or_else(|| TEXT.to_owned())),
        ),
        Body::Form { fields } => {
            let fields = ctx.render_pairs("body.fields", fields)?;
            let mut form = form_urlencoded::Serializer::new(String::new());
            for (name, value) in &fields {
                form.append_pair(name, value);
            }
            (
                PreparedBody::Bytes(form.finish().into()),
                Some(FORM.to_owned()),
            )
        }
    };

    let network = ctx.render_network(&scope.network)?;

    if !ctx.missing.is_empty() {
        return Err(PrepareError::MissingVariables(ctx.missing));
    }

    let network = network.resolve(scope.root.as_deref(), &ctx.secrets)?;

    let url = build_url(&url, &query).map_err(|reason| PrepareError::InvalidUrl {
        url: mask(&url, &ctx.secrets),
        reason,
    })?;

    if let Some(content_type) = content_type
        && !headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("content-type"))
    {
        headers.push(Header {
            name: "Content-Type".to_owned(),
            value: content_type,
        });
    }

    Ok(PreparedRequest {
        method: request.method.clone(),
        url,
        headers,
        body,
        timeout_ms: request.settings.timeout_ms,
        follow_redirects: request.settings.follow_redirects.unwrap_or(true),
        trace: request.settings.trace.unwrap_or(false),
        mode: request.mode,
        profile: request.profile.clone(),
        secret_values: ctx.secrets,
        redirect_guard: None,
        network,
    })
}

fn build_url(raw: &str, query: &[(String, String)]) -> Result<String, String> {
    let mut url = url::Url::parse(raw).map_err(|e| e.to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "scheme {:?} is not supported (use http or https)",
            url.scheme()
        ));
    }
    if !query.is_empty() {
        let added = query
            .iter()
            .map(|(name, value)| {
                format!(
                    "{}={}",
                    utf8_percent_encode(name, QUERY_COMPONENT),
                    utf8_percent_encode(value, QUERY_COMPONENT)
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        let full = match url.query() {
            Some(existing) if !existing.is_empty() => format!("{existing}&{added}"),
            _ => added,
        };
        url.set_query(Some(&full));
    }
    Ok(url.into())
}

fn mask(text: &str, secrets: &[String]) -> String {
    crate::mask::redact_message(secrets, text)
}

/// The `[network]` table with its templates rendered, before validation.
#[derive(Default)]
struct RenderedNetwork {
    proxy: Option<String>,
    no_proxy: Vec<String>,
    ca_file: Option<String>,
    client_cert: Option<String>,
    client_key: Option<String>,
    client_pkcs12: Option<String>,
    client_pkcs12_password: Option<String>,
}

fn network_error(field: &str, reason: impl Into<String>) -> PrepareError {
    PrepareError::Network {
        field: field.to_owned(),
        reason: reason.into(),
    }
}

impl RenderedNetwork {
    /// Validates the rendered table: proxy kind, credentials only from
    /// secrets, complete client identity, absolute paths.
    fn resolve(
        self,
        root: Option<&Path>,
        secrets: &[String],
    ) -> Result<NetworkConfig, PrepareError> {
        let is_secret = |value: &str| secrets.iter().any(|s| s == value);
        let proxy = match self.proxy.as_deref().map(str::trim) {
            None | Some("") | Some("system") => ProxyConfig::System,
            Some("none") => ProxyConfig::Off,
            Some(raw) => {
                let with_scheme = if raw.contains("://") {
                    raw.to_owned()
                } else {
                    format!("http://{raw}")
                };
                let parsed = url::Url::parse(&with_scheme).map_err(|e| {
                    network_error(
                        "proxy",
                        format!(
                            "{:?} is not a proxy URL ({e}); write \"http://host:port\", \"system\" or \"none\"",
                            mask(raw, secrets)
                        ),
                    )
                })?;
                match parsed.scheme() {
                    "http" | "https" => {}
                    scheme if scheme.starts_with("socks") => {
                        return Err(network_error(
                            "proxy",
                            "SOCKS proxies are not supported; use the HTTP proxy (http://host:port)",
                        ));
                    }
                    scheme => {
                        return Err(network_error(
                            "proxy",
                            format!("unsupported proxy scheme {scheme:?}; use http:// or https://"),
                        ));
                    }
                }
                if parsed.host_str().is_none_or(str::is_empty) {
                    return Err(network_error("proxy", "the proxy URL has no host"));
                }
                if let Some(password) = parsed.password() {
                    let decoded = percent_encoding::percent_decode_str(password)
                        .decode_utf8_lossy()
                        .into_owned();
                    if !is_secret(password) && !is_secret(&decoded) {
                        return Err(network_error(
                            "proxy",
                            "a proxy password must be a secret, not written in the file: \
                             proxy = \"http://user:{{proxy_password}}@host:port\", then \
                             `dispatch secret set proxy_password`",
                        ));
                    }
                }
                ProxyConfig::Url {
                    url: with_scheme,
                    no_proxy: self.no_proxy.clone(),
                }
            }
        };
        if !self.no_proxy.is_empty() && !matches!(proxy, ProxyConfig::Url { .. }) {
            return Err(network_error(
                "no_proxy",
                "no_proxy applies to a proxy URL in `proxy`; with the system proxy, set NO_PROXY instead",
            ));
        }
        let path = |field: &str, value: Option<String>| -> Result<Option<PathBuf>, PrepareError> {
            let Some(value) = value.filter(|v| !v.trim().is_empty()) else {
                return Ok(None);
            };
            let value = value.trim();
            let path = match value.strip_prefix("~/") {
                Some(rest) => match std::env::var_os("HOME") {
                    Some(home) => PathBuf::from(home).join(rest),
                    None => return Err(network_error(field, "`~` needs HOME to be set")),
                },
                None => PathBuf::from(value),
            };
            if path.is_absolute() {
                return Ok(Some(path));
            }
            match root {
                Some(root) => Ok(Some(root.join(path))),
                None => Err(network_error(
                    field,
                    format!(
                        "{value:?} is relative, but there is no workspace to resolve it against; use an absolute path"
                    ),
                )),
            }
        };
        let ca_file = path("ca_file", self.ca_file)?;
        let cert = path("client_cert", self.client_cert)?;
        let key = path("client_key", self.client_key)?;
        let pkcs12 = path("client_pkcs12", self.client_pkcs12)?;
        let password = self.client_pkcs12_password.filter(|p| !p.is_empty());
        if let Some(password) = &password
            && !is_secret(password)
        {
            return Err(network_error(
                "client_pkcs12_password",
                "must be a secret, not written in the file: client_pkcs12_password = \
                 \"{{p12_password}}\", then `dispatch secret set p12_password`",
            ));
        }
        let client_identity = match (cert, key, pkcs12) {
            (None, None, None) => {
                if password.is_some() {
                    return Err(network_error(
                        "client_pkcs12_password",
                        "set client_pkcs12 too (the file it unlocks)",
                    ));
                }
                None
            }
            (Some(cert), Some(key), None) => Some(ClientIdentity::Pem { cert, key }),
            (Some(_), None, None) => {
                return Err(network_error(
                    "client_key",
                    "client_cert needs client_key (the private key's PEM file)",
                ));
            }
            (None, Some(_), None) => {
                return Err(network_error(
                    "client_cert",
                    "client_key needs client_cert (the certificate's PEM file)",
                ));
            }
            (None, None, Some(file)) => Some(ClientIdentity::Pkcs12 {
                file,
                password: password.map(Secret::new),
            }),
            (_, _, Some(_)) => {
                return Err(network_error(
                    "client_pkcs12",
                    "set either client_pkcs12 or client_cert + client_key, not both",
                ));
            }
        };
        Ok(NetworkConfig {
            proxy,
            ca_file,
            client_identity,
        })
    }
}

/// State shared across one request's fields.
struct Context<'s, 'a> {
    scope: &'s Scope<'a>,
    /// Resolved values by segment key (`name` or `$name`); `None` is missing.
    cache: HashMap<String, Option<String>>,
    missing: Vec<String>,
    secrets: Vec<String>,
}

impl<'s, 'a> Context<'s, 'a> {
    fn new(scope: &'s Scope<'a>) -> Self {
        Self {
            scope,
            cache: HashMap::new(),
            missing: Vec::new(),
            secrets: Vec::new(),
        }
    }

    /// Renders the `[network]` table's templates; validated after the
    /// missing-variable check ([`RenderedNetwork::resolve`]).
    fn render_network(
        &mut self,
        settings: &NetworkSettings,
    ) -> Result<RenderedNetwork, PrepareError> {
        let mut one =
            |field: &str, value: &Option<String>| -> Result<Option<String>, PrepareError> {
                value
                    .as_deref()
                    .map(|v| self.render(&format!("network.{field}"), v))
                    .transpose()
            };
        let proxy = one("proxy", &settings.proxy)?;
        let ca_file = one("ca_file", &settings.ca_file)?;
        let client_cert = one("client_cert", &settings.client_cert)?;
        let client_key = one("client_key", &settings.client_key)?;
        let client_pkcs12 = one("client_pkcs12", &settings.client_pkcs12)?;
        let client_pkcs12_password =
            one("client_pkcs12_password", &settings.client_pkcs12_password)?;
        let mut no_proxy = Vec::new();
        for (i, entry) in settings.no_proxy.iter().enumerate() {
            no_proxy.push(self.render(&format!("network.no_proxy[{i}]"), entry)?);
        }
        Ok(RenderedNetwork {
            proxy,
            no_proxy,
            ca_file,
            client_cert,
            client_key,
            client_pkcs12,
            client_pkcs12_password,
        })
    }

    fn render_body(&mut self, content: &str) -> Result<PreparedBody, PrepareError> {
        let text = self.render("body.content", content)?;
        Ok(PreparedBody::Bytes(text.into()))
    }

    /// Renders the enabled pairs of `list`, labelling fields `list[i].name`.
    fn render_pairs(
        &mut self,
        list: &str,
        pairs: &[KeyValue],
    ) -> Result<Vec<(String, String)>, PrepareError> {
        let mut out = Vec::new();
        for (i, pair) in pairs.iter().enumerate().filter(|(_, p)| p.enabled) {
            let name = self.render(&format!("{list}[{i}].name"), &pair.name)?;
            let value = self.render(&format!("{list}[{i}].value"), &pair.value)?;
            out.push((name, value));
        }
        Ok(out)
    }

    /// Renders one template. Missing variables are recorded and render as
    /// nothing; the caller fails before the result is used.
    fn render(&mut self, field: &str, template: &str) -> Result<String, PrepareError> {
        let segments = parse(template).map_err(|source| PrepareError::Template {
            field: field.to_owned(),
            source,
        })?;
        let mut out = String::with_capacity(template.len());
        for segment in segments {
            match segment {
                Segment::Literal { text, .. } => out.push_str(&text),
                Segment::Variable { name, .. } => {
                    if let Some(value) = self.lookup(name, false)? {
                        out.push_str(&value);
                    }
                }
                Segment::Dynamic { name, .. } => {
                    if let Some(value) = self.lookup(name, true)? {
                        out.push_str(&value);
                    }
                }
            }
        }
        Ok(out)
    }

    fn lookup(&mut self, name: String, dynamic: bool) -> Result<Option<String>, PrepareError> {
        let key = if dynamic { format!("${name}") } else { name };
        if let Some(cached) = self.cache.get(&key) {
            return Ok(cached.clone());
        }
        let resolved = if dynamic {
            self.scope.resolve_dynamic(&key[1..])?
        } else {
            self.scope.resolve(&key)?
        };
        let value = match resolved {
            Some(Resolved::Secret(secret)) => {
                let value = secret.expose().to_owned();
                if !self.secrets.contains(&value) {
                    self.secrets.push(value.clone());
                }
                Some(value)
            }
            Some(Resolved::Plain { value, .. }) => Some(value),
            None => {
                self.missing.push(key.clone());
                None
            }
        };
        self.cache.insert(key, value.clone());
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(text: &str, range: Range<usize>) -> Segment {
        Segment::Literal {
            text: text.into(),
            range,
        }
    }

    fn var(name: &str, range: Range<usize>) -> Segment {
        Segment::Variable {
            name: name.into(),
            range,
        }
    }

    #[test]
    fn parses_variables_with_ranges() {
        assert_eq!(parse("").unwrap(), []);
        assert_eq!(parse("plain").unwrap(), [lit("plain", 0..5)]);
        assert_eq!(
            parse("{{base_url}}/users").unwrap(),
            [var("base_url", 0..12), lit("/users", 12..18)]
        );
        assert_eq!(
            parse("Bearer {{  token\t}}").unwrap(),
            [lit("Bearer ", 0..7), var("token", 7..19)]
        );
    }

    #[test]
    fn adjacent_variables() {
        assert_eq!(
            parse("{{a}}{{b.c-d}}").unwrap(),
            [var("a", 0..5), var("b.c-d", 5..14)]
        );
    }

    #[test]
    fn escapes_become_literal_braces() {
        assert_eq!(
            parse(r"a\{{b}} {{x}}").unwrap(),
            [lit("a{{b}} ", 0..8), var("x", 8..13)]
        );
        assert_eq!(parse(r"\{{").unwrap(), [lit("{{", 0..3)]);
        // Only `\{{` is an escape.
        assert_eq!(parse(r"a\b\{").unwrap(), [lit(r"a\b\{", 0..5)]);
        // A single brace is literal.
        assert_eq!(parse("{a} }}").unwrap(), [lit("{a} }}", 0..6)]);
    }

    #[test]
    fn unicode_around_variables() {
        let t = "héllo {{name}} wörld ✓";
        let segments = parse(t).unwrap();
        assert_eq!(
            segments,
            [
                lit("héllo ", 0..7),
                var("name", 7..15),
                lit(" wörld ✓", 15..t.len())
            ]
        );
        for s in &segments {
            assert!(t.is_char_boundary(s.range().start) && t.is_char_boundary(s.range().end));
        }
    }

    #[test]
    fn unterminated_reports_position() {
        assert_eq!(
            parse("ok {{a}} then {{oops"),
            Err(TemplateError::Unterminated { position: 14 })
        );
        assert_eq!(
            parse("é{{").unwrap_err().to_string(),
            "unterminated `{{` at byte 2"
        );
        assert_eq!(
            parse("{{a}"),
            Err(TemplateError::Unterminated { position: 0 })
        );
    }

    #[test]
    fn invalid_names() {
        for (t, name) in [
            ("{{}}", ""),
            ("{{ }}", ""),
            ("{{1abc}}", "1abc"),
            ("{{a b}}", "a b"),
            ("{{é}}", "é"),
            ("{{$}}", "$"),
            ("{{{a}}}", "{a"),
        ] {
            match parse(t) {
                Err(TemplateError::InvalidName { name: n, range }) => {
                    assert_eq!(n, name, "{t}");
                    assert_eq!(range.start, 0, "{t}");
                }
                other => panic!("{t}: {other:?}"),
            }
        }
    }

    #[test]
    fn dynamic_values_parse() {
        assert_eq!(
            parse("{{ $env.HOME }}{{$uuid}}").unwrap(),
            [
                Segment::Dynamic {
                    name: "env.HOME".into(),
                    range: 0..15
                },
                Segment::Dynamic {
                    name: "uuid".into(),
                    range: 15..24
                },
            ]
        );
    }
}
