//! Saving captures as workspace requests: `browser.capture.groups`,
//! `browser.capture.import` and `browser.capture.save` (ARCHITECTURE.md
//! §8c, "From capture to saved requests").
//!
//! A saved request never holds a credential: masked headers, parameters and
//! fields become `{{variables}}` declared as secrets of the environment
//! (values are never copied; the user sets them), the origin becomes
//! `{{base_url}}` of an environment for the site, and cookies are never
//! copied: the request gets `cookies = "browser"`, so each send uses the
//! session synced from the browser, injected inside the daemon.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use dispatcher_core::action::{
    Action, ActionContext, ActionError, Invocation, REDACTED, SideEffect,
};
use dispatcher_core::actions::{
    FromInline, FromInlineInput, InlineRequest, SecretDeclaration, UpdateEnvironment,
    UpdateEnvironmentInput,
};
use dispatcher_core::convert::{CredentialMode, MaskedTemplater};
use dispatcher_core::state::{WorkspaceHandle, Workspaces};
use dispatcher_core::{CookieSource, Request, RequestId, Revision};
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::bridge::BrowserBridge;
use crate::capture::Capture;
use crate::config::normalize_domain;
use crate::flow::{
    self, CaptureGroup, CookieChoice, environment_key, group_key, group_matches, origin_variable,
    path_template,
};

/// The variable a saved request's origin comes from.
pub const BASE_URL: &str = "base_url";

fn bridge(cx: &ActionContext) -> Result<Arc<BrowserBridge>, ActionError> {
    Ok(Arc::clone(&*cx.service::<Arc<BrowserBridge>>()?))
}

fn site_filter(site: Option<&str>) -> Result<Option<String>, ActionError> {
    site.map(normalize_domain)
        .transpose()
        .map_err(|e| ActionError::invalid_input(e.to_string()))
}

/// The bridge's captures and capture settings, re-reading browser.toml so
/// a hand-edited `[capture]` applies at once.
fn snapshot(bridge: &BrowserBridge) -> (Vec<Capture>, crate::config::CaptureConfig, bool) {
    let _ = bridge.config().reload();
    let config = bridge.config().get().capture;
    let (captures, active) = bridge.with_captures(|c| (c.list(usize::MAX, None, None), c.active));
    (captures, config, active)
}

// --- browser.capture.groups ---------------------------------------------------

/// Input of `browser.capture.groups`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupsInput {
    /// Only this site and its subdomains, e.g. "app.example.com".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    /// Also list noise: CORS preflights, beacons, static assets, analytics
    /// (see `[capture]` in browser.toml).
    #[serde(default)]
    pub include_noise: bool,
}

/// An open workspace, to save into.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceChoice {
    pub id: String,
    pub name: String,
    pub root: String,
}

/// Output of `browser.capture.groups`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GroupsOutput {
    /// One entry per method and path template, in the order first seen.
    /// No header values, query values or bodies.
    pub groups: Vec<CaptureGroup>,
    /// Captures of the site held now.
    pub total: usize,
    /// Noise left out, by reason (preflight, beacon, websocket, static,
    /// dev_server, analytics, ignored).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub noise: BTreeMap<String, usize>,
    /// Whether capture is on.
    pub active: bool,
    /// The workspaces open in this Dispatcher, to save into.
    pub workspaces: Vec<WorkspaceChoice>,
}

/// `browser.capture.groups`.
#[derive(Debug, Clone, Copy, Default)]
pub struct CaptureGroups;

impl Action for CaptureGroups {
    const ID: &'static str = "browser.capture.groups";
    const TITLE: &'static str = "Browser: Captured Endpoints";
    const DESCRIPTION: &'static str = "The captured browser requests grouped by method and path template \
(ids collapsed into {id}), with counts and statuses, noise (preflights, beacons, static assets, analytics) left out. \
A summary safe for agents: no header values, query values or bodies. Save groups as workspace requests with \
browser.capture.import.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = GroupsInput;
    type Output = GroupsOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: GroupsInput,
    ) -> BoxFuture<'static, Result<GroupsOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            let site = site_filter(input.site.as_deref())?;
            let (captures, config, active) = snapshot(&bridge);
            let grouped = flow::group(&captures, site.as_deref(), input.include_noise, &config);
            let workspaces = cx
                .service::<Workspaces>()
                .map(|w| {
                    w.list()
                        .into_iter()
                        .map(|h| WorkspaceChoice {
                            id: h.id().to_owned(),
                            name: h.read().manifest().name.clone(),
                            root: h.root().display().to_string(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(GroupsOutput {
                groups: grouped.groups,
                total: grouped.considered,
                noise: grouped.noise,
                active,
                workspaces,
            })
        }
        .boxed()
    }
}

// --- the save pipeline ----------------------------------------------------

/// The environment the saved requests use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnvironmentChoice {
    /// Its key; send with `env` set to it unless it is the default.
    pub name: String,
    /// The site's origin, its `base_url`.
    pub base_url: String,
    /// It was created for this save.
    pub created: bool,
    /// Variables were added to it (`base_url`, extra origins).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vars_added: Vec<String>,
    /// It is the workspace's default environment.
    pub default: bool,
}

/// A credential the saved requests need, declared as a secret of the
/// environment without a value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SecretNeeded {
    /// The variable, e.g. "token" for `Authorization: Bearer {{token}}`.
    pub variable: String,
    /// Where it was: "header Authorization", "query api_key", ...
    pub source: String,
    /// It was already declared in the environment.
    pub existing: bool,
}

/// One capture to save.
struct Item {
    capture: Capture,
    name: String,
    key: String,
    count: usize,
}

/// One saved (or, on a dry run, planned) request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SavedRequest {
    /// The group (or capture) it came from.
    pub key: String,
    /// The new request's id (absent on a dry run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<RequestId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    pub name: String,
    pub method: String,
    /// As saved, e.g. "{{base_url}}/api/users/42".
    pub url: String,
    /// `cookies = "browser"`: sends use the session synced from the browser.
    pub browser_cookies: bool,
    /// Captures in its group.
    pub count: usize,
    /// What the saved request lacks (e.g. a body that was not captured).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// A group not saved, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SkippedGroup {
    pub key: String,
    pub reason: String,
    /// The request it is already saved as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing: Option<RequestId>,
}

struct Options {
    workspace: Option<String>,
    folder: Option<String>,
    environment: Option<String>,
    cookies: CookieChoice,
    dry_run: bool,
    /// The site asked for (picks the origin `base_url` stands for).
    site: Option<String>,
    /// Skip groups already saved in the workspace.
    dedupe: bool,
}

struct Report {
    saved: Vec<SavedRequest>,
    requests: Vec<Request>,
    skipped: Vec<SkippedGroup>,
    environment: Option<EnvironmentChoice>,
    secrets: Vec<SecretNeeded>,
    hints: Vec<String>,
}

fn origin_of(url: &str) -> Option<(String, String)> {
    let u = url::Url::parse(url).ok()?;
    Some((
        u.origin().ascii_serialization(),
        u.host_str()?.to_ascii_lowercase(),
    ))
}

/// `{{name}}/rest` → (`name`, `/rest`).
fn leading_variable(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("{{")?;
    let end = rest.find("}}")?;
    Some((rest[..end].trim(), &rest[end + 2..]))
}

/// The group key of a saved request (`GET https://host/path/{id}`), its
/// origin taken from `vars` when the URL starts with a variable.
fn request_key(request: &Request, vars: &IndexMap<String, String>) -> Option<String> {
    let url = match leading_variable(&request.url) {
        Some((name, rest)) => format!("{}{rest}", vars.get(name)?.trim_end_matches('/')),
        None => request.url.clone(),
    };
    let u = url::Url::parse(&url).ok()?;
    Some(format!(
        "{} {}{}",
        request.method.as_str(),
        u.origin().ascii_serialization(),
        path_template(u.path())
    ))
}

fn workspace(cx: &ActionContext, selector: Option<&str>) -> Result<WorkspaceHandle, ActionError> {
    Ok(cx.service::<Workspaces>()?.resolve(selector)?)
}

/// Picks (or plans) the environment for `origin`.
fn choose_environment(
    cx: &ActionContext,
    handle: &WorkspaceHandle,
    requested: Option<&str>,
    origin: &str,
    host: &str,
) -> Result<(String, bool, bool), ActionError> {
    // (key, created, set base_url)
    let agent = cx.caller().is_agent();
    let ws = handle.read();
    let base_of = |env: &dispatcher_core::Environment| {
        env.vars
            .get(BASE_URL)
            .map(|b| b.trim_end_matches('/').to_owned())
    };
    // An agent naming an environment that doesn't exist yet gets the
    // generated one instead: a name like `dev` or `local` could match an
    // environment allow rule and vouch for the captured host.
    let requested = requested.filter(|key| !agent || ws.environment(key).is_some());
    if let Some(key) = requested {
        return match ws.environment(key) {
            None => Ok((key.to_owned(), true, true)),
            Some(env) => match base_of(env) {
                Some(base) if base == origin => Ok((key.to_owned(), false, false)),
                Some(base) => Err(ActionError::invalid_input(format!(
                    "environment {key:?} has base_url {base}, not {origin}: choose another \
                     environment, or omit it to use (or create) one for {host}"
                ))),
                None if agent => Err(ActionError::invalid_input(format!(
                    "environment {key:?} has no base_url, and agents can't change where an \
                     existing environment sends requests: omit `environment` to create one for {host}"
                ))),
                None => Ok((key.to_owned(), false, true)),
            },
        };
    }
    if let Some((key, _)) = ws
        .environments()
        .find(|(_, env)| base_of(env).as_deref() == Some(origin))
    {
        return Ok((key.to_owned(), false, false));
    }
    if !agent
        && let Some(default) = ws.manifest().default_environment.as_deref()
        && let Some(env) = ws.environment(default)
        && base_of(env).is_none()
    {
        return Ok((default.to_owned(), false, true));
    }
    let base = environment_key(host);
    let mut key = base.clone();
    let mut n = 1;
    while ws.environment(&key).is_some() {
        n += 1;
        key = format!("{base}-{n}");
    }
    Ok((key, true, true))
}

/// Runs `environment.update` as the caller, through the registry, so its
/// policy applies as if the caller had asked: for agents, changing where an
/// environment sends requests or which secrets it declares is asked every
/// time (`always_ask`), and the change is audited on its own. In-process
/// only when no registry is bound (tests of the bare module).
async fn update_environment(
    cx: &ActionContext,
    bridge: &BrowserBridge,
    input: UpdateEnvironmentInput,
) -> Result<(), ActionError> {
    match bridge.registry() {
        Some(registry) => {
            let input = serde_json::to_value(&input)
                .map_err(|e| ActionError::internal(format!("environment.update input: {e}")))?;
            registry
                .invoke(Invocation::new(
                    UpdateEnvironment::ID,
                    input,
                    cx.caller().clone(),
                ))
                .await?;
        }
        None => {
            UpdateEnvironment.run(cx.clone(), input).await?;
        }
    }
    Ok(())
}

async fn save(
    cx: &ActionContext,
    bridge: &BrowserBridge,
    items: Vec<Item>,
    opts: Options,
) -> Result<Report, ActionError> {
    let handle = workspace(cx, opts.workspace.as_deref())?;
    let workspace_sel = Some(handle.id().to_owned());
    let agent = cx.caller().is_agent();

    // The origin `base_url` stands for: the site's, else the most captured.
    let mut origins: BTreeMap<String, (String, usize)> = BTreeMap::new();
    for item in &items {
        if let Some((origin, host)) = origin_of(&item.capture.url) {
            origins.entry(origin).or_insert((host, 0)).1 += item.count.max(1);
        }
    }
    let primary = origins
        .iter()
        .max_by_key(|(_, (host, n))| {
            let on_site = opts
                .site
                .as_deref()
                .is_some_and(|s| crate::config::covers(s, host));
            (on_site, *n)
        })
        .map(|(o, (h, _))| (o.clone(), h.clone()))
        .ok_or_else(|| {
            ActionError::invalid_input("none of the captures has a valid http(s) URL")
        })?;

    let (env_key, created, set_base) = choose_environment(
        cx,
        &handle,
        opts.environment.as_deref(),
        &primary.0,
        &primary.1,
    )?;
    let (mut vars, declared, default_env) = {
        let ws = handle.read();
        let env = ws.environment(&env_key).cloned().unwrap_or_default();
        let declared: BTreeSet<String> =
            env.secrets.keys().chain(env.vars.keys()).cloned().collect();
        (
            env.vars,
            declared,
            ws.manifest().default_environment.clone(),
        )
    };
    let mut vars_added = Vec::new();
    if set_base {
        vars.insert(BASE_URL.to_owned(), primary.0.clone());
        vars_added.push(BASE_URL.to_owned());
    }
    // Other origins get their own variable, where we may add one.
    let mut origin_vars: BTreeMap<String, String> = BTreeMap::new();
    origin_vars.insert(primary.0.clone(), BASE_URL.to_owned());
    for (origin, (host, _)) in &origins {
        if origin_vars.contains_key(origin) {
            continue;
        }
        if let Some((name, _)) = vars.iter().find(|(_, v)| v.trim_end_matches('/') == origin) {
            origin_vars.insert(origin.clone(), name.clone());
        } else if created || !agent {
            let taken: BTreeSet<String> = vars.keys().chain(declared.iter()).cloned().collect();
            let name = origin_variable(host, &taken);
            vars.insert(name.clone(), origin.clone());
            vars_added.push(name.clone());
            origin_vars.insert(origin.clone(), name);
        }
    }

    // Groups already saved in the workspace.
    let existing: BTreeMap<String, RequestId> = if opts.dedupe {
        handle
            .read()
            .requests()
            .filter_map(|(id, r)| Some((request_key(r, &vars)?, id.clone())))
            .collect()
    } else {
        BTreeMap::new()
    };

    let config = bridge.config().get();
    let mut templater = MaskedTemplater::new(REDACTED);
    let mut drafts = Vec::new();
    let mut skipped = Vec::new();
    for item in items {
        if let Some(id) = existing.get(&item.key) {
            skipped.push(SkippedGroup {
                key: item.key,
                reason: format!("already saved as {id}"),
                existing: Some(id.clone()),
            });
            continue;
        }
        let origin_var =
            origin_of(&item.capture.url).and_then(|(o, _)| origin_vars.get(&o).cloned());
        let had_cookie = item
            .capture
            .request_headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("cookie"));
        let cookies = match opts.cookies {
            CookieChoice::Browser => true,
            CookieChoice::None => false,
            CookieChoice::Auto => {
                had_cookie || config.settings_for_host(&item.capture.host).cookies
            }
        };
        let draft = flow::draft(
            &item.capture,
            item.name,
            origin_var.as_deref(),
            cookies,
            &mut templater,
        );
        drafts.push((item.key, item.count, item.capture, draft.request));
    }

    let mut secrets: Vec<SecretNeeded> = templater
        .finish()
        .into_iter()
        .map(|m| SecretNeeded {
            existing: declared.contains(&m.variable),
            source: format!("{} {}", m.location, m.name),
            variable: m.variable,
        })
        .collect();

    let environment = Some(EnvironmentChoice {
        name: env_key.clone(),
        base_url: primary.0.clone(),
        created,
        vars_added: vars_added.clone(),
        default: default_env.as_deref() == Some(env_key.as_str()),
    });

    let new_secrets = |secrets: &[SecretNeeded]| -> IndexMap<String, Option<SecretDeclaration>> {
        secrets
            .iter()
            .filter(|s| !s.existing)
            .map(|s| {
                (
                    s.variable.clone(),
                    Some(SecretDeclaration {
                        description: Some(format!(
                            "From a browser capture ({}); set it with `dispatch secret set {} --env {env_key}`",
                            s.source, s.variable
                        )),
                    }),
                )
            })
            .collect()
    };
    if !opts.dry_run && !drafts.is_empty() {
        let added: IndexMap<String, Option<String>> = vars_added
            .iter()
            .filter_map(|k| Some((k.clone(), Some(vars.get(k)?.clone()))))
            .collect();
        let declare = new_secrets(&secrets);
        if created || !added.is_empty() || !declare.is_empty() {
            update_environment(
                cx,
                bridge,
                UpdateEnvironmentInput {
                    workspace: workspace_sel.clone(),
                    env: env_key.clone(),
                    create: true,
                    name: None,
                    vars: added,
                    secrets: declare,
                },
            )
            .await?;
        }
    }

    let env_exists = handle.read().environment(&env_key).is_some();
    let mut saved = Vec::new();
    let mut requests = Vec::new();
    let mut extra: Vec<SecretNeeded> = Vec::new();
    for (key, count, capture, request) in drafts {
        let browser_cookies = request.cookies == CookieSource::Browser;
        let out = FromInline
            .run(
                cx.clone(),
                FromInlineInput {
                    workspace: workspace_sel.clone(),
                    folder: opts.folder.clone(),
                    name: Some(request.name.clone()),
                    request: InlineRequest {
                        name: Some(request.name.clone()),
                        method: Some(request.method.clone()),
                        url: request.url.clone(),
                        mode: request.mode,
                        profile: None,
                        cookies: request.cookies,
                        query: request.query.clone(),
                        headers: request.headers.clone(),
                        body: request.body.clone(),
                        settings: request.settings.clone(),
                        expect: request.expect.clone(),
                        capture: request.capture.clone(),
                    },
                    credentials: CredentialMode::Variable,
                    env: env_exists.then(|| env_key.clone()),
                    secret_env: None,
                    dry_run: opts.dry_run,
                },
            )
            .await?;
        // Credentials the browser didn't mask (a `sig` parameter, say):
        // variables too, their values dropped.
        for report in &out.credentials {
            if let Some(variable) = &report.variable
                && !secrets
                    .iter()
                    .chain(&extra)
                    .any(|s| s.variable == *variable)
            {
                extra.push(SecretNeeded {
                    variable: variable.clone(),
                    source: format!("{} {}", report.location, report.name),
                    existing: declared.contains(variable),
                });
            }
        }
        let mut warnings = capture.save_warnings();
        warnings.extend(
            out.warnings
                .iter()
                .filter(|w| !w.starts_with("credentials became"))
                .cloned(),
        );
        saved.push(SavedRequest {
            key,
            id: out.id.clone(),
            revision: out.revision,
            name: out.request.name.clone(),
            method: out.request.method.as_str().to_owned(),
            url: out.request.url.clone(),
            browser_cookies,
            count,
            warnings,
        });
        requests.push(out.request);
    }
    if !opts.dry_run && !extra.is_empty() {
        update_environment(
            cx,
            bridge,
            UpdateEnvironmentInput {
                workspace: workspace_sel.clone(),
                env: env_key.clone(),
                create: true,
                name: None,
                vars: IndexMap::new(),
                secrets: new_secrets(&extra),
            },
        )
        .await?;
    }
    secrets.extend(extra);

    let mut hints = Vec::new();
    let cookie_hosts: BTreeSet<String> = saved
        .iter()
        .zip(&requests)
        .filter(|(s, _)| s.browser_cookies)
        .filter_map(|(_, r)| {
            let url = match leading_variable(&r.url) {
                Some((name, rest)) => format!("{}{rest}", vars.get(name)?),
                None => r.url.clone(),
            };
            origin_of(&url).map(|(_, h)| h)
        })
        .filter(|h| !config.settings_for_host(h).cookies)
        .collect();
    for host in &cookie_hosts {
        if bridge
            .pending_consent(crate::consent::ConsentKind::Cookies, host)
            .is_some()
        {
            hints.push(format!(
                "cookie sync for {host} waits for your confirmation in Dispatcher (the app, or \
                 `dispatch approvals` in a terminal); until then sends with browser cookies fail"
            ));
            continue;
        }
        hints.push(format!(
            "cookie sync is off for {host}: turn on \"Sync cookies\" in the extension popup on that site \
             (or run `dispatch browser cookies allow {host}`); until then sends with browser cookies fail"
        ));
    }
    if opts.cookies == CookieChoice::Auto
        && !saved.is_empty()
        && saved.iter().all(|s| !s.browser_cookies)
    {
        hints.push(format!(
            "saved without your browser session (cookie sync is off for {}): if the site needs \
             your login, turn on cookie sync for it and use cookies \"browser\" (`--cookies browser`)",
            primary.1
        ));
    }
    let unset: Vec<String> = secrets
        .iter()
        .filter(|s| !s.existing)
        .map(|s| format!("{{{{{}}}}}", s.variable))
        .collect();
    if !unset.is_empty() {
        hints.push(format!(
            "the browser's credentials were not copied: {} declared as secrets of {env_key:?}; set them \
             with `dispatch secret set NAME --env {env_key}` if the API needs them",
            unset.join(", ")
        ));
    }
    if default_env.as_deref() != Some(env_key.as_str()) && !saved.is_empty() {
        hints.push(format!(
            "{env_key:?} is not the default environment: send with `--env {env_key}` (agents: `\"env\": \"{env_key}\"`)"
        ));
    }
    Ok(Report {
        saved,
        requests,
        skipped,
        environment,
        secrets,
        hints,
    })
}

// --- browser.capture.import -------------------------------------------------

/// Input of `browser.capture.import`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Only this site and its subdomains; its origin becomes {{base_url}}.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    /// Group keys from browser.capture.groups to save. Omit `groups` and
    /// `match` to save every group.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    /// Save the groups matching this glob (`*` any characters), tried on
    /// the key, on "METHOD /path" and on the path: "GET /api/*", "*users*".
    #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
    pub matching: Option<String>,
    /// Also consider noise (preflights, beacons, static assets, analytics).
    #[serde(default)]
    pub include_noise: bool,
    /// Folder under requests/. Default: the site's host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^/*([A-Za-z0-9_-][A-Za-z0-9._-]*/*)*$"))]
    pub folder: Option<String>,
    /// The environment holding {{base_url}}. Default: the one whose
    /// base_url is the site's origin, else the default environment if it
    /// has no base_url, else a new one named after the site.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// "auto" (default): send with the browser session (cookies = "browser")
    /// when the capture sent cookies or the site has cookie sync on;
    /// "browser": always; "none": never. Cookies are never copied.
    #[serde(default)]
    pub cookies: CookieChoice,
    /// Report what would be saved without writing anything.
    #[serde(default)]
    pub dry_run: bool,
}

/// Output of `browser.capture.import`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ImportOutput {
    pub saved: Vec<SavedRequest>,
    /// Groups not saved (already saved in the workspace).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedGroup>,
    /// The environment the requests use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<EnvironmentChoice>,
    /// Credentials the requests reference as {{variables}}, declared as
    /// secrets without values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<SecretNeeded>,
    /// Noise left out, by reason.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub noise: BTreeMap<String, usize>,
    pub dry_run: bool,
    /// What to do next.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
}

/// `browser.capture.import`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ImportCaptures;

impl Action for ImportCaptures {
    const ID: &'static str = "browser.capture.import";
    const TITLE: &'static str = "Browser: Save Captured Requests";
    const DESCRIPTION: &'static str = "Save captured browser requests as workspace requests, one per group \
(method + path template, see browser.capture.groups): `groups` by key, `match` by glob, or every group. Credential-safe: \
the origin becomes {{base_url}} of an environment for the site (found or created), masked credentials become \
{{variables}} declared as secrets without values (`secrets`), and cookies are never copied: requests get \
cookies = \"browser\" so each send uses the session synced from the browser, inside Dispatcher. Groups already saved \
are `skipped`. `dry_run` reports without writing.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = ImportInput;
    type Output = ImportOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ImportInput,
    ) -> BoxFuture<'static, Result<ImportOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            let site = site_filter(input.site.as_deref())?;
            let (captures, config, _) = snapshot(&bridge);
            let grouped = flow::group(&captures, site.as_deref(), input.include_noise, &config);
            let mut unknown = Vec::new();
            for key in &input.groups {
                if !grouped.groups.iter().any(|g| g.key == *key) {
                    unknown.push(key.clone());
                }
            }
            if !unknown.is_empty() {
                return Err(ActionError::not_found(format!(
                    "no captured group {}; list them with browser.capture.groups",
                    unknown.join(", ")
                ))
                .with_details(json!({ "unknown": unknown })));
            }
            let picked: Vec<&CaptureGroup> = grouped
                .groups
                .iter()
                .filter(|g| {
                    (input.groups.is_empty() || input.groups.contains(&g.key))
                        && input
                            .matching
                            .as_deref()
                            .is_none_or(|p| group_matches(g, p))
                })
                .collect();
            if picked.is_empty() {
                let why = if grouped.groups.is_empty() {
                    "nothing captured to save (start a capture and use the site first)".to_owned()
                } else {
                    format!(
                        "no captured group matches; there are {}: {}",
                        grouped.groups.len(),
                        grouped
                            .groups
                            .iter()
                            .take(10)
                            .map(|g| format!("{} {}", g.method, g.path))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                return Err(ActionError::invalid_input(why));
            }
            let items: Vec<Item> = picked
                .iter()
                .filter_map(|g| {
                    let capture = captures.iter().find(|c| c.id == g.capture_id)?.clone();
                    Some(Item {
                        name: format!("{} {}", g.method, g.path),
                        key: g.key.clone(),
                        count: g.count,
                        capture,
                    })
                })
                .collect();
            let folder = input
                .folder
                .clone()
                .or_else(|| site.clone())
                .or_else(|| items.first().map(|i| i.capture.host.clone()));
            let report = save(
                &cx,
                &bridge,
                items,
                Options {
                    workspace: input.workspace,
                    folder,
                    environment: input.environment,
                    cookies: input.cookies,
                    dry_run: input.dry_run,
                    site,
                    dedupe: true,
                },
            )
            .await?;
            Ok(ImportOutput {
                saved: report.saved,
                skipped: report.skipped,
                environment: report.environment,
                secrets: report.secrets,
                noise: grouped.noise,
                dry_run: input.dry_run,
                hints: report.hints,
            })
        }
        .boxed()
    }
}

// --- browser.capture.save -----------------------------------------------------

/// Input of `browser.capture.save`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SaveCaptureInput {
    /// The capture id from browser.captures, e.g. "c12".
    #[schemars(length(min = 1))]
    pub capture_id: String,
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Folder under requests/. Omit for the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Display name; defaults to "<METHOD> <path>".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The environment holding {{base_url}}; see browser.capture.import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// "auto" (default), "browser" or "none"; see browser.capture.import.
    #[serde(default)]
    pub cookies: CookieChoice,
}

/// Output of `browser.capture.save`: request.create's, plus what the saved
/// request lacks and needs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SaveCaptureOutput {
    /// The new request's id.
    pub id: RequestId,
    /// The request as saved. Left out for agents and MCP clients: it holds
    /// what the page sent (bodies, query values, custom headers); they can
    /// read it with request.get, which the user's policy governs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<Request>,
    pub revision: Revision,
    /// The `Content-Encoding` the captured body was decoded from, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_decoded_from: Option<String>,
    /// What the saved request lacks and why (e.g. a body that was not
    /// captured).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The environment holding its {{base_url}}.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<EnvironmentChoice>,
    /// Credentials it references as {{variables}}, declared without values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<SecretNeeded>,
    /// What to do next.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
}

/// `browser.capture.save`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SaveCapture;

impl Action for SaveCapture {
    const ID: &'static str = "browser.capture.save";
    const TITLE: &'static str = "Browser: Save Capture as Request";
    const DESCRIPTION: &'static str = "Create a workspace request from one captured browser request: method, \
URL, useful headers and the body (decoded when the page compressed it), credential-safe like \
browser.capture.import: {{base_url}} for the origin, masked credentials as {{variables}} (`secrets`), never cookies \
(cookies = \"browser\" instead). Browser-controlled headers (Host, Sec-*, Content-Encoding, …) are left out. Output: \
request.create's, plus `warnings` (e.g. a body that was not captured), `environment`, `secrets` and `hints`.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = SaveCaptureInput;
    type Output = SaveCaptureOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: SaveCaptureInput,
    ) -> BoxFuture<'static, Result<SaveCaptureOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            let capture = bridge
                .with_captures(|c| c.get(&input.capture_id).cloned())
                .ok_or_else(|| {
                    ActionError::not_found(format!(
                        "no capture {}; list them with browser.captures",
                        input.capture_id
                    ))
                })?;
            let body_decoded_from = capture.body_decoded_from.clone();
            let site = Some(capture.host.clone());
            let item = Item {
                name: input
                    .name
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| capture.default_name()),
                key: group_key(&capture).unwrap_or_else(|| capture.id.clone()),
                count: 1,
                capture,
            };
            let mut report = save(
                &cx,
                &bridge,
                vec![item],
                Options {
                    workspace: input.workspace,
                    folder: input.folder,
                    environment: input.environment,
                    cookies: input.cookies,
                    dry_run: false,
                    site,
                    dedupe: false,
                },
            )
            .await?;
            let (Some(saved), Some(request)) = (report.saved.pop(), report.requests.pop()) else {
                return Err(ActionError::failed("the capture was not saved"));
            };
            let (Some(id), Some(revision)) = (saved.id, saved.revision) else {
                return Err(ActionError::failed("the capture was not saved"));
            };
            Ok(SaveCaptureOutput {
                id,
                request: (!cx.caller().is_agent()).then_some(request),
                revision,
                body_decoded_from,
                warnings: saved.warnings,
                environment: report.environment,
                secrets: report.secrets,
                hints: report.hints,
            })
        }
        .boxed()
    }
}
