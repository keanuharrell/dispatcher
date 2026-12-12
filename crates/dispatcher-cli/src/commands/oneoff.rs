//! `dispatch get|post|put|patch|delete|head URL [ITEM]...` and
//! `dispatch send METHOD URL [ITEM]...`: one-off requests, no workspace
//! needed.
//!
//! The request is built here (curl-style `-d/-H/-q` flags, httpie-style
//! items) and sent with `request.send { request }` (an inline request), so
//! it goes through the same action, policy and transports as everything
//! else. Inside a workspace, its variables and environments apply.
//! `--save` uses `request.create` and `request.update`.

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;

use anstyle::{AnsiColor, Style};
use anyhow::Context;
use base64::Engine as _;
use clap::Args;
use dispatcher_core::action::{ActionError, ErrorCode};
use dispatcher_core::actions::{InlineRequest, SendRequestOutput};
use dispatcher_core::model::{Body, CookieSource, KeyValue, Method, RequestSettings, SendMode};
use dispatcher_core::{EnvSecretStore, RequestId, find_root};
use dispatcher_protocol::Backend;
use serde_json::{Map, Value, json};

use crate::cli::GlobalArgs;
use crate::commands::run::{ModeArg, format_duration, format_size, parse_var, print_waterfall};
use crate::commands::{block_on, code_for, invoke, open, open_workspace, workspace_root};
use crate::exit::{Code, Exit};

/// Bodies are read up to this size (`response.get`'s `max_bytes`).
const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;

const ITEMS_HELP: &str = "httpie-style shorthand, after the URL:
  Header:value        a header          (same as -H 'Header: value')
  name==value         a query parameter (same as -q name=value)
  field=value         a JSON body field, as a string
  field:=json         a JSON body field, raw: age:=36 admin:=true tags:='[\"a\"]'";

const EXIT_HELP: &str = "Output:
  The response body goes to stdout (JSON is pretty-printed; --raw keeps it as sent),
  a one-line summary (`200 OK · 34 ms · 1.2 KB`) to stderr. -i adds the status line
  and headers to stdout. --json prints one object instead: status, headers, body,
  json (the parsed body, when it is JSON), timing, response_id.

Exit codes:
  0  status below --fail-on-status (default 400)
  1  status >= --fail-on-status, or a connection/transport error
  2  usage error: bad URL, missing {{variable}}, unknown environment";

/// Flags shared by `get`, `post`, ... and `send`.
#[derive(Debug, Clone, Args)]
pub struct RequestArgs {
    /// The URL. `localhost:3000/users` and `:3000/users` (localhost) default
    /// to http://, other hosts to https://. May contain {{variables}}.
    #[arg(value_name = "URL")]
    pub url: String,
    /// Shorthand: `Header:value`, `name==value` (query), `field=value` or
    /// `field:=json` (JSON body fields). See below.
    #[arg(value_name = "ITEM")]
    pub items: Vec<String>,

    /// Request body. `@file` reads a file, `@-` stdin. Valid JSON is sent as
    /// application/json.
    #[arg(
        short,
        long,
        value_name = "BODY",
        visible_alias = "body",
        alias = "data-raw",
        alias = "data-binary",
        help_heading = "Request"
    )]
    pub data: Option<String>,
    /// A header, `Name: value`. Repeatable.
    #[arg(
        short = 'H',
        long = "header",
        value_name = "HEADER",
        help_heading = "Request"
    )]
    pub headers: Vec<String>,
    /// A query parameter, `name=value`. Repeatable.
    #[arg(
        short,
        long = "query",
        value_name = "NAME=VALUE",
        help_heading = "Request"
    )]
    pub query: Vec<String>,
    /// Use this method instead (curl's -X).
    #[arg(
        short = 'X',
        long = "request",
        value_name = "METHOD",
        help_heading = "Request"
    )]
    pub request_method: Option<String>,
    /// Give up after this many seconds.
    #[arg(
        long,
        short = 'm',
        visible_alias = "max-time",
        value_name = "SECS",
        help_heading = "Request"
    )]
    pub timeout: Option<f64>,
    /// Don't follow redirects.
    #[arg(long, help_heading = "Request")]
    pub no_follow: bool,
    /// Time DNS, TCP connect and TLS on a fresh connection and print the
    /// phases on stderr, after the summary (direct mode; with --json they
    /// are in `timing`).
    #[arg(long, help_heading = "Request")]
    pub trace: bool,

    /// Print the status line and response headers before the body.
    #[arg(short, long, help_heading = "Output")]
    pub include: bool,
    /// Print one JSON object (status, headers, body, timing) instead.
    #[arg(long, help_heading = "Output")]
    pub json: bool,
    /// Print the body exactly as received (no JSON pretty-printing).
    #[arg(long, help_heading = "Output")]
    pub raw: bool,
    /// Write the body to FILE instead of stdout (curl's -o; `-o json` is
    /// --json).
    #[arg(
        short = 'o',
        long = "output",
        value_name = "FILE",
        help_heading = "Output"
    )]
    pub output: Option<PathBuf>,
    /// No summary line on stderr.
    #[arg(short = 's', long, visible_alias = "silent", help_heading = "Output")]
    pub quiet: bool,
    /// A status at or above this exits 1.
    #[arg(
        long,
        default_value_t = 400,
        value_name = "STATUS",
        help_heading = "Output"
    )]
    pub fail_on_status: u16,

    /// Environment for {{variables}} (needs a workspace). Default: the
    /// workspace's default environment.
    #[arg(short, long, value_name = "NAME", help_heading = "Workspace")]
    pub env: Option<String>,
    /// A variable for {{name}}. Repeatable.
    #[arg(long = "var", value_name = "NAME=VALUE", value_parser = parse_var, help_heading = "Workspace")]
    pub vars: Vec<(String, String)>,
    /// The workspace. Default: the one around the current directory, if
    /// any; none is needed.
    #[arg(short, long, value_name = "DIR", help_heading = "Workspace")]
    pub workspace: Option<PathBuf>,
    /// Also save the request in the workspace, as ID (`users/list`; default:
    /// from the method and path). Then `dispatch run ID` sends it again.
    #[arg(
        long,
        value_name = "ID",
        num_args = 0..=1,
        default_missing_value = "",
        help_heading = "Workspace"
    )]
    pub save: Option<String>,

    /// Send mode: direct (default), impersonated, in-page.
    #[arg(long, value_enum, value_name = "MODE", help_heading = "Browser")]
    pub mode: Option<ModeArg>,
    /// The browser to impersonate (chrome, firefox, safari, ...). Implies
    /// --mode impersonated.
    #[arg(long, value_name = "NAME", help_heading = "Browser")]
    pub profile: Option<String>,
    /// Add the cookies synced from your browser for the URL's domain.
    #[arg(long, help_heading = "Browser")]
    pub browser_cookies: bool,
}

/// `dispatch send METHOD URL ...`.
#[derive(Debug, Clone, Args)]
#[command(after_help = send_after_help())]
pub struct SendArgs {
    /// Any HTTP method: GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS, ...
    #[arg(value_name = "METHOD")]
    pub method: String,
    #[command(flatten)]
    pub request: RequestArgs,
}

/// `after_help` for `get`, `post`, ...: examples for `method`.
pub fn after_help(method: &str) -> String {
    let examples = match method {
        "GET" => {
            "  dispatch get localhost:3000/users\n  \
             dispatch get :3000/users page==2 -H 'Authorization: Bearer x'\n  \
             dispatch get https://api.example.com/health --json"
        }
        "POST" => {
            "  dispatch post :3000/users -d '{\"name\":\"ada\"}'\n  \
             dispatch post :3000/users name=ada age:=36\n  \
             dispatch post :3000/users -d @user.json --save users/create"
        }
        "PUT" => {
            "  dispatch put :3000/users/1 -d '{\"name\":\"ada\"}'\n  \
             dispatch put :3000/users/1 name=ada admin:=true"
        }
        "PATCH" => "  dispatch patch :3000/users/1 name=grace",
        "DELETE" => "  dispatch delete :3000/users/1 -H 'Authorization: Bearer x'",
        _ => "  dispatch head https://example.com -i",
    };
    format!("{ITEMS_HELP}\n\n{EXIT_HELP}\n\nExamples:\n{examples}")
}

fn send_after_help() -> String {
    format!(
        "{ITEMS_HELP}\n\n{EXIT_HELP}\n\nExamples:\n  \
         dispatch send OPTIONS :3000/users -i\n  \
         dispatch send PURGE https://cdn.example.com/img.png"
    )
}

impl RequestArgs {
    /// `--json`, or `-o json` (what `run` calls its JSON output).
    fn json(&self) -> bool {
        self.json || self.output.as_deref() == Some(std::path::Path::new("json"))
    }

    /// `-o FILE`, unless it is `-o json`.
    fn output_file(&self) -> Option<&std::path::Path> {
        self.output
            .as_deref()
            .filter(|p| *p != std::path::Path::new("json"))
    }

    /// `request.send`'s inline request, and the `-d @-`/item problems as
    /// usage errors.
    fn build(&self, method: &str) -> anyhow::Result<InlineRequest> {
        let method = self.request_method.as_deref().unwrap_or(method);
        let method = Method::new(method).map_err(|e| {
            Exit::usage(format!(
                "invalid method {method:?}: {e}; try GET, POST, PUT, PATCH, DELETE or HEAD"
            ))
        })?;
        if !self.url.contains("://") && !self.url.contains('/') && self.url.contains('=') {
            return Err(Exit::usage(format!(
                "{:?} looks like an item, not a URL: the URL comes first, \
                 e.g. `dispatch post :3000/users name=ada`",
                self.url
            ))
            .into());
        }
        let mut headers = Vec::new();
        let mut query = Vec::new();
        let mut fields: Vec<(String, Value)> = Vec::new();
        for item in &self.items {
            match parse_item(item)? {
                Item::Header(name, value) => headers.push(KeyValue::new(name, value)),
                Item::Query(name, value) => query.push(KeyValue::new(name, value)),
                Item::Field(name, value) => fields.push((name, value)),
            }
        }
        for header in &self.headers {
            let (name, value) = parse_header(header)?;
            headers.push(KeyValue::new(name, value));
        }
        for q in &self.query {
            let (name, value) = q.split_once('=').ok_or_else(|| {
                Exit::usage(format!(
                    "-q {q:?}: expected NAME=VALUE, e.g. -q page=2 (or the item page==2)"
                ))
            })?;
            query.push(KeyValue::new(name, value));
        }
        let has_content_type = headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("content-type"));
        let body = match (&self.data, fields.is_empty()) {
            (Some(_), false) => {
                return Err(Exit::usage(
                    "give the body either with -d or with field=value items, not both",
                )
                .into());
            }
            (Some(data), true) => body_from_data(&read_data(data)?, has_content_type),
            (None, false) => Body::Json {
                content: json_object(&fields)?,
            },
            (None, true) => Body::None,
        };
        let mode = self
            .mode
            .or(self.profile.is_some().then_some(ModeArg::Impersonated));
        Ok(InlineRequest {
            name: None,
            method: Some(method),
            url: normalize_url(&self.url),
            mode: mode.map_or(SendMode::Direct, ModeArg::send_mode),
            profile: self.profile.clone(),
            cookies: if self.browser_cookies {
                CookieSource::Browser
            } else {
                CookieSource::None
            },
            query,
            headers,
            body,
            settings: RequestSettings {
                timeout_ms: self.timeout.map(secs_to_ms),
                follow_redirects: self.no_follow.then_some(false),
                trace: self.trace.then_some(true),
            },
            expect: dispatcher_core::expect::Expect::default(),
            capture: Default::default(),
        })
    }
}

/// `{"a":1,"b":"x"}` with the fields in the order given (a later duplicate
/// wins, in the first one's place).
fn json_object(fields: &[(String, Value)]) -> anyhow::Result<String> {
    let mut seen: Vec<(&str, &Value)> = Vec::new();
    for (name, value) in fields {
        match seen.iter_mut().find(|(n, _)| *n == name) {
            Some(entry) => entry.1 = value,
            None => seen.push((name, value)),
        }
    }
    let parts = seen
        .iter()
        .map(|(name, value)| {
            Ok(format!(
                "{}:{}",
                serde_json::to_string(name)?,
                serde_json::to_string(value)?
            ))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(format!("{{{}}}", parts.join(",")))
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped
fn secs_to_ms(secs: f64) -> u64 {
    (secs.max(0.0) * 1000.0).round() as u64
}

/// One shorthand item.
#[derive(Debug, PartialEq)]
enum Item {
    Header(String, String),
    Query(String, String),
    Field(String, Value),
}

/// Parses `Header:value`, `name==value`, `field=value` and `field:=json`.
/// The separator that comes first wins (as in httpie), so `a=b:c` is a
/// field and `X-A:b=c` a header.
fn parse_item(item: &str) -> anyhow::Result<Item> {
    let bad = || {
        Exit::usage(format!(
            "cannot read the item {item:?}: expected Header:value, name==value (query), \
             field=value or field:=json (JSON body). For a raw body use -d"
        ))
    };
    // The first `:` or `=` decides (both ASCII, so `i` is a char boundary).
    let Some(i) = item.find([':', '=']) else {
        return Err(bad().into());
    };
    let (name, rest) = (item[..i].trim(), &item[i..]);
    if name.is_empty() {
        return Err(bad().into());
    }
    if let Some(raw) = rest.strip_prefix(":=") {
        let value: Value = serde_json::from_str(raw).map_err(|e| {
            Exit::usage(format!(
                "{item:?}: {raw:?} is not valid JSON ({e}); for a string use {name}={raw}"
            ))
        })?;
        return Ok(Item::Field(name.to_owned(), value));
    }
    if let Some(value) = rest.strip_prefix("==") {
        return Ok(Item::Query(name.to_owned(), value.to_owned()));
    }
    if let Some(value) = rest.strip_prefix('=') {
        return Ok(Item::Field(name.to_owned(), json!(value)));
    }
    let value = rest.strip_prefix(':').unwrap_or(rest);
    Ok(Item::Header(name.to_owned(), value.trim().to_owned()))
}

/// `Name: value` (curl's `-H`).
fn parse_header(header: &str) -> anyhow::Result<(String, String)> {
    match header.split_once(':') {
        Some((name, value)) if !name.trim().is_empty() => {
            Ok((name.trim().to_owned(), value.trim().to_owned()))
        }
        _ => Err(Exit::usage(format!(
            "-H {header:?}: expected 'Name: value', e.g. -H 'Accept: application/json'"
        ))
        .into()),
    }
}

/// `-d`'s text: as given, `@file`, or `@-` for stdin.
fn read_data(data: &str) -> anyhow::Result<String> {
    match data.strip_prefix('@') {
        Some("-") => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .context("cannot read the body from stdin")?;
            Ok(text)
        }
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| Exit::usage(format!("-d @{path}: cannot read {path}: {e}")).into()),
        None => Ok(data.to_owned()),
    }
}

/// JSON if it parses as JSON; else text: form-encoded if it looks like
/// `a=1&b=2` (curl's default for -d), else plain. An explicit Content-Type
/// header always wins over the type picked here.
fn body_from_data(data: &str, has_content_type: bool) -> Body {
    let trimmed = data.trim();
    if serde_json::from_str::<Value>(trimmed).is_ok_and(|v| v.is_object() || v.is_array()) {
        return Body::Json {
            content: data.to_owned(),
        };
    }
    let looks_like_form = !has_content_type
        && !trimmed.is_empty()
        && !trimmed.contains(char::is_whitespace)
        && trimmed.split('&').all(|pair| pair.contains('='));
    Body::Text {
        content: data.to_owned(),
        content_type: looks_like_form.then(|| "application/x-www-form-urlencoded".to_owned()),
    }
}

/// Adds a scheme: http:// for localhost, loopback, private and dotless
/// hosts (`:3000/x` means `localhost:3000/x`), https:// otherwise. URLs
/// with a scheme or starting with a {{variable}} are kept.
pub fn normalize_url(raw: &str) -> String {
    let raw = raw.trim();
    if raw.contains("://") || raw.starts_with("{{") {
        return raw.to_owned();
    }
    if let Some(rest) = raw.strip_prefix(':') {
        return if rest.starts_with('/') || rest.is_empty() {
            format!("http://localhost{rest}")
        } else {
            format!("http://localhost:{rest}")
        };
    }
    let authority = raw.split(['/', '?', '#']).next().unwrap_or(raw);
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or(v6)
    } else {
        authority.rsplit_once(':').map_or(authority, |(h, _)| h)
    };
    let scheme = if is_local_host(host) { "http" } else { "https" };
    format!("{scheme}://{raw}")
}

fn is_local_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") || host == "::1" {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return ip.is_loopback() || ip.is_private() || ip.is_unspecified() || ip.is_link_local();
    }
    // `api:8080`, `web`: a container or LAN name.
    !host.contains('.') && !host.contains("{{")
}

/// `users/list` as `request.create`'s folder and name. Empty: derived from
/// the method and the URL's path (`GET /users/1` becomes `get-users-1`).
fn save_target(save: &str, method: &Method, url: &str) -> (Option<String>, String) {
    let save = save.trim().trim_matches('/');
    if save.is_empty() {
        let path = url
            .split_once("://")
            .map_or(url, |(_, rest)| rest)
            .split(['?', '#'])
            .next()
            .unwrap_or_default();
        let path = path.split_once('/').map_or("", |(_, p)| p);
        let name = format!("{} {}", method.as_str().to_ascii_lowercase(), path);
        return (None, name.trim().to_owned());
    }
    match save.rsplit_once('/') {
        Some((folder, name)) => (Some(folder.to_owned()), name.to_owned()),
        None => (None, save.to_owned()),
    }
}

/// `send METHOD URL ...`; also `send -X METHOD URL ...` (curl habit).
pub fn run_send(global: &GlobalArgs, args: &SendArgs) -> anyhow::Result<Code> {
    if args.request.request_method.is_some() {
        // With -X, the first word is the URL.
        let mut request = args.request.clone();
        request.items.insert(0, std::mem::take(&mut request.url));
        request.url = args.method.clone();
        return run(global, "GET", &request);
    }
    if args.method.contains(['/', ':', '.']) {
        return Err(Exit::usage(format!(
            "{:?} is not a method: `send` takes the method first, e.g. \
             `dispatch send PUT {}` (or use `dispatch put URL`)",
            args.method, args.method
        ))
        .into());
    }
    run(global, &args.method, &args.request)
}

pub fn run(global: &GlobalArgs, method: &str, args: &RequestArgs) -> anyhow::Result<Code> {
    let request = args.build(method)?;
    block_on(global, run_async(global, request, args))
}

async fn run_async(
    global: &GlobalArgs,
    request: InlineRequest,
    args: &RequestArgs,
) -> anyhow::Result<Code> {
    let cwd = std::env::current_dir()?;
    let root = match &args.workspace {
        Some(dir) => Some(workspace_root(Some(dir), &cwd)?),
        None => find_root(&cwd),
    };
    if root.is_none() {
        if let Some(env) = &args.env {
            return Err(Exit::usage(format!(
                "--env {env} needs a workspace, and there is none here; \
                 pass values with --var NAME=VALUE, or create one with `dispatch init`"
            ))
            .into());
        }
        if args.save.is_some() {
            return Err(Exit::usage(
                "--save needs a workspace, and there is none here (no dispatcher.toml in this \
                 directory or a parent); create one with `dispatch init`, or drop --save",
            )
            .into());
        }
    }
    let opened = open(global).await?;
    let daemon = opened.kind.is_daemon();
    let backend = opened.backend;
    let workspace = match &root {
        Some(root) => {
            let ws = open_workspace(&*backend, root).await?;
            if let Some(env) = &args.env
                && !ws.workspace.environments.iter().any(|e| &e.key == env)
            {
                let available: Vec<&str> = ws
                    .workspace
                    .environments
                    .iter()
                    .map(|e| e.key.as_str())
                    .collect();
                return Err(Exit::usage(format!(
                    "unknown environment {env:?}; available: {}",
                    if available.is_empty() {
                        "none".to_owned()
                    } else {
                        available.join(", ")
                    }
                ))
                .into());
            }
            Some(ws.workspace.root)
        }
        None => None,
    };

    let saved = match (&args.save, &workspace) {
        (Some(save), Some(ws)) => {
            Some(save_request(&*backend, ws, save, &request, args.env.as_deref()).await?)
        }
        _ => None,
    };

    let vars: Map<String, Value> = args
        .vars
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    // The body comes from response.get (text and, if needed, base64).
    let mut input = json!({ "request": request, "vars": vars, "max_body_bytes": 0 });
    if let Some(ws) = &workspace {
        input["workspace"] = json!(ws);
    }
    if let Some(env) = &args.env {
        input["env"] = json!(env);
    }
    let method = request.method.clone().unwrap_or_default();
    let sent = match invoke(&*backend, "request.send", input).await {
        Ok(out) => serde_json::from_value::<SendRequestOutput>(out)
            .context("unexpected request.send output")?,
        Err(e) => {
            return Ok(report_error(
                args,
                &request.url,
                &e,
                daemon,
                workspace.is_some(),
            ));
        }
    };
    let view = invoke(
        &*backend,
        "response.get",
        json!({ "response_id": sent.response_id, "body": "text", "max_bytes": MAX_BODY_BYTES }),
    )
    .await
    .map_err(|e| anyhow::anyhow!("cannot read the response: {e}"))?;
    let lossy = view["body_encoding"] == "utf8_lossy";
    let raw_body = if lossy {
        let b64 = invoke(
            &*backend,
            "response.get",
            json!({ "response_id": sent.response_id, "body": "base64", "max_bytes": MAX_BODY_BYTES }),
        )
        .await
        .map_err(|e| anyhow::anyhow!("cannot read the response: {e}"))?;
        Some(b64["body"].as_str().unwrap_or_default().to_owned())
    } else {
        None
    };

    let code = if sent.status >= args.fail_on_status {
        Code::FAILED
    } else {
        Code::OK
    };
    if let Some(file) = args.output_file() {
        let bytes = match &raw_body {
            Some(b64) => base64::engine::general_purpose::STANDARD
                .decode(b64)
                .context("bad base64 from response.get")?,
            None => view["body"]
                .as_str()
                .unwrap_or_default()
                .as_bytes()
                .to_vec(),
        };
        std::fs::write(file, &bytes)
            .map_err(|e| Exit::usage(format!("-o {}: cannot write it: {e}", file.display())))?;
        if !args.quiet && !args.json() {
            eprintln!(
                "wrote {} to {}",
                format_size(bytes.len() as u64),
                file.display()
            );
        }
    }
    if args.json() {
        print_json(
            &method,
            &sent,
            &view,
            raw_body.as_deref(),
            saved.as_ref(),
            code,
        )?;
    } else {
        if args.output_file().is_none() {
            print_human(args, &sent, &view, raw_body.as_deref())?;
        }
        if !args.quiet {
            print_summary(&sent, &view, saved.as_ref());
            if args.trace {
                print_waterfall(&sent.timing);
            }
        }
    }
    Ok(code)
}

/// `request.from_inline`: saves the request with its credentials replaced
/// by `{{variables}}` and its URL by `{{base_url}}/...` when it starts with
/// the environment's `base_url` (the same scrubber as `import curl`), so the
/// known credentials stay out of the file. New credential values are stored as secrets
/// after a confirmation on a terminal; otherwise a hint names the
/// `dispatch secret set` command. Returns the new id.
async fn save_request(
    backend: &dyn Backend,
    workspace: &str,
    save: &str,
    request: &InlineRequest,
    env: Option<&str>,
) -> anyhow::Result<RequestId> {
    let method = request.method.clone().unwrap_or_default();
    let (folder, name) = save_target(save, &method, &request.url);
    let mut input = json!({
        "workspace": workspace,
        "name": name,
        "request": request,
    });
    if let Some(folder) = folder {
        input["folder"] = json!(folder);
    }
    if let Some(env) = env {
        input["env"] = json!(env);
    }
    let failed = |e: ActionError| {
        Exit::new(
            code_for(e.code),
            format!("cannot save the request: {}", e.message),
        )
    };

    let mut stored_in = None;
    if has_credentials(request) && can_prompt() {
        let mut dry = input.clone();
        dry["dry_run"] = json!(true);
        let preview = invoke(backend, "request.from_inline", dry)
            .await
            .map_err(failed)?;
        let pending = pending_credentials(&preview);
        if let (false, Some(env)) = (pending.is_empty(), preview["env"].as_str())
            && confirm_store(&pending, env)?
        {
            input["secret_env"] = json!(env);
            stored_in = Some(env.to_owned());
        }
    }
    let output = invoke(backend, "request.from_inline", input)
        .await
        .map_err(failed)?;
    let id: RequestId = serde_json::from_value(output["id"].clone())
        .context("unexpected request.from_inline output")?;
    report_saved_credentials(&output, stored_in.as_deref(), env);
    Ok(id)
}

/// Whether the scrubber would replace anything (the same check
/// `request.from_inline` runs).
fn has_credentials(request: &InlineRequest) -> bool {
    dispatcher_core::convert::has_credentials(&request.clone().into())
}

/// Questions only when both stdin and stderr are terminals.
fn can_prompt() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// `(where, variable)` for credentials that became new variables (not ones
/// an existing secret already holds).
fn pending_credentials(output: &Value) -> Vec<(String, String)> {
    output["credentials"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["existing"] != true)
        .filter_map(|c| {
            let variable = c["variable"].as_str()?;
            Some((
                format!(
                    "{} {}",
                    c["location"].as_str().unwrap_or_default(),
                    c["name"].as_str().unwrap_or_default()
                ),
                variable.to_owned(),
            ))
        })
        .collect()
}

fn confirm_store(pending: &[(String, String)], env: &str) -> anyhow::Result<bool> {
    let list: Vec<String> = pending
        .iter()
        .map(|(place, variable)| format!("{place} as {{{{{variable}}}}}"))
        .collect();
    eprint!(
        "The request file will say {} instead of the value. Store {} in the OS keychain \
         (environment {env})? [Y/n] ",
        list.join(", "),
        if pending.len() == 1 {
            "the value as a secret"
        } else {
            "the values as secrets"
        },
    );
    std::io::stderr().flush().ok();
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .context("cannot read the answer")?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "" | "y" | "yes"
    ))
}

/// What became of each credential and of the URL, on stderr, with the
/// `dispatch secret set` commands for values that weren't stored.
/// `explicit_env`: `--env`, repeated in the hint.
fn report_saved_credentials(output: &Value, stored_in: Option<&str>, explicit_env: Option<&str>) {
    let mut err = anstream::stderr();
    if let Some(variable) = output["url_variable"].as_str() {
        let _ = writeln!(
            err,
            "{DIM}saved the URL as {}{DIM:#}",
            output["request"]["url"].as_str().unwrap_or(variable)
        );
    }
    let mut unset: Vec<String> = Vec::new();
    for c in output["credentials"].as_array().into_iter().flatten() {
        let place = format!(
            "{} {}",
            c["location"].as_str().unwrap_or_default(),
            c["name"].as_str().unwrap_or_default()
        );
        let Some(variable) = c["variable"].as_str() else {
            continue;
        };
        let status = if c["existing"] == true {
            "already stored".to_owned()
        } else if let Some(env) = stored_in {
            format!("stored as a secret of {env}")
        } else {
            if !unset.iter().any(|v| v == variable) {
                unset.push(variable.to_owned());
            }
            "not stored".to_owned()
        };
        let _ = writeln!(
            err,
            "{DIM}saved {place} as {{{{{variable}}}}} ({status}){DIM:#}"
        );
    }
    if !unset.is_empty() {
        let names: Vec<&str> = unset.iter().map(String::as_str).collect();
        // No environment at all: `secret set --env dev` creates one.
        let env = match output["env"].as_str() {
            None => Some("dev"),
            Some(_) => explicit_env,
        };
        let hint = crate::commands::import::set_hint(&names, env);
        let _ = writeln!(err, "{YELLOW}{hint}{YELLOW:#}");
    }
}

// ---------------------------------------------------------------------------
// Output

const GREEN: Style = AnsiColor::Green.on_default();
const RED: Style = AnsiColor::Red.on_default();
const YELLOW: Style = AnsiColor::Yellow.on_default();
const DIM: Style = Style::new().dimmed();

/// A `request.send` error on stderr (and as JSON on stdout with --json),
/// with a hint for the common ones. Returns the exit code.
fn report_error(
    args: &RequestArgs,
    url: &str,
    e: &ActionError,
    daemon: bool,
    in_workspace: bool,
) -> Code {
    let code = code_for(e.code);
    let hint = error_hint(url, e, daemon, in_workspace);
    if args.json() {
        let mut doc = json!({ "ok": false, "error": e, "exit_code": code.0 });
        if let Some(hint) = &hint {
            doc["hint"] = json!(hint);
        }
        println!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
    }
    let mut stderr = anstream::stderr();
    let _ = writeln!(
        stderr,
        "{RED}error:{RED:#} {}: {}",
        e.code,
        redact_userinfo(&e.message)
    );
    if let Some(hint) = hint {
        let _ = writeln!(stderr, "{YELLOW}hint:{YELLOW:#} {hint}");
    }
    code
}

/// `daemon`: the request went through the daemon; `in_workspace`: it was
/// sent with a workspace's variables.
fn error_hint(url: &str, e: &ActionError, daemon: bool, in_workspace: bool) -> Option<String> {
    let url = &redact_userinfo(url);
    let details = e.details.as_ref();
    match e.code {
        ErrorCode::InvalidInput => {
            if let Some(missing) = details
                .and_then(|d| d.get("missing"))
                .and_then(Value::as_array)
            {
                let names: Vec<&str> = missing.iter().filter_map(Value::as_str).collect();
                let first = names.first().copied().unwrap_or("name");
                return Some(if in_workspace {
                    format!(
                        "for a token or password, store it once with `dispatch secret set {first}` \
                         (OS keychain; in CI set {}); else define it in the environment file or \
                         pass --var {first}=VALUE",
                        EnvSecretStore::var_name(first)
                    )
                } else {
                    format!(
                        "pass --var {first}=VALUE, or run inside a workspace that defines it \
                         (outside one, only --var values are known; there, \
                         `dispatch secret set {first}` stores a secret)"
                    )
                });
            }
            // An outdated daemon is normally restarted before the command
            // runs; one that was kept (busy, with --daemon) may not know
            // this input.
            if daemon && e.message.contains("does not match its schema") {
                return Some(
                    "the daemon may be another build of dispatch (see `dispatch daemon \
                     status`); restart it with `dispatch daemon stop`, or pass --no-daemon"
                        .into(),
                );
            }
            if details.and_then(|d| d.get("field")).and_then(Value::as_str) == Some("url") {
                return Some(format!(
                    "{url:?} is not a full URL; try http://localhost:3000/path or :3000/path"
                ));
            }
            None
        }
        ErrorCode::Transport => match details.and_then(|d| d["kind"].as_str()) {
            Some("connect") => Some(format!(
                "nothing answered at {url}: is the server running, and on that port?"
            )),
            Some("dns") => Some(format!(
                "the host in {url} does not resolve; check the spelling"
            )),
            Some("tls") => Some(
                "TLS failed; for a local server without TLS use http:// (or :PORT/path)".into(),
            ),
            Some("timeout") => Some("it timed out; raise the limit with --timeout SECS".into()),
            _ => None,
        },
        _ => None,
    }
}

/// `text` with every URL's `user:password@` (or `token@`) shown as `••••@`.
fn redact_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let authority_end = tail
            .find(|c: char| matches!(c, '/' | '?' | '#' | ')' | '"') || c.is_whitespace())
            .unwrap_or(tail.len());
        match tail[..authority_end].rfind('@') {
            Some(at) => {
                out.push_str("••••");
                rest = &tail[at..];
            }
            None => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

fn header<'a>(view: &'a Value, name: &str) -> Option<&'a str> {
    view["headers"].as_array()?.iter().find_map(|h| {
        h["name"]
            .as_str()
            .filter(|n| n.eq_ignore_ascii_case(name))
            .and(h["value"].as_str())
    })
}

/// The body text, trimmed, when it is JSON (by content type, or because it
/// parses as an object or array). Kept as text so key order and number
/// formatting survive (`serde_json::Value` would sort keys).
fn json_body(view: &Value) -> Option<&str> {
    let text = view["body"].as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let declared = header(view, "content-type").is_some_and(|ct| ct.contains("json"));
    let parsed: Value = serde_json::from_str(text).ok()?;
    (declared || parsed.is_object() || parsed.is_array()).then_some(text)
}

/// Re-indents valid JSON text with two spaces, like
/// `serde_json::to_string_pretty`, without reordering keys or touching
/// numbers and strings.
fn pretty_json(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    let mut indent = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut chars = text.chars().peekable();
    let newline = |out: &mut String, indent: usize| {
        out.push('\n');
        out.extend(std::iter::repeat_n("  ", indent));
    };
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '{' | '[' => {
                while chars.peek().is_some_and(|c| c.is_whitespace()) {
                    chars.next();
                }
                let close = if c == '{' { '}' } else { ']' };
                out.push(c);
                if chars.peek() == Some(&close) {
                    chars.next();
                    out.push(close);
                } else {
                    indent += 1;
                    newline(&mut out, indent);
                }
            }
            '}' | ']' => {
                indent = indent.saturating_sub(1);
                newline(&mut out, indent);
                out.push(c);
            }
            ',' => {
                out.push(',');
                newline(&mut out, indent);
            }
            ':' => out.push_str(": "),
            c if c.is_whitespace() => {}
            c => out.push(c),
        }
    }
    out
}

fn print_human(
    args: &RequestArgs,
    sent: &SendRequestOutput,
    view: &Value,
    base64_body: Option<&str>,
) -> anyhow::Result<()> {
    let mut out = std::io::stdout().lock();
    let tty = std::io::stdout().is_terminal();
    if args.include {
        writeln!(
            out,
            "{} {} {}",
            sent.http_version,
            sent.status,
            reason(sent.status)
        )?;
        for h in view["headers"].as_array().into_iter().flatten() {
            writeln!(
                out,
                "{}: {}",
                h["name"].as_str().unwrap_or_default(),
                h["value"].as_str().unwrap_or_default()
            )?;
        }
        writeln!(out)?;
    }
    if let Some(b64) = base64_body {
        if tty {
            let mut err = anstream::stderr();
            writeln!(
                err,
                "{DIM}(binary body, {}: not printed on a terminal; redirect stdout to a file, or use --json){DIM:#}",
                format_size(sent.body_size)
            )?;
        } else {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .context("bad base64 from response.get")?;
            out.write_all(&bytes)?;
        }
        return Ok(());
    }
    let text = view["body"].as_str().unwrap_or_default();
    match (args.raw, json_body(view)) {
        (false, Some(json)) => writeln!(out, "{}", pretty_json(json))?,
        _ => {
            out.write_all(text.as_bytes())?;
            if tty && !text.is_empty() && !text.ends_with('\n') {
                writeln!(out)?;
            }
        }
    }
    if view["body_truncated"] == true {
        eprintln!(
            "warning: body cut at {} of {}",
            format_size(MAX_BODY_BYTES),
            format_size(sent.body_size)
        );
    }
    Ok(())
}

/// `200 OK · 34 ms · 1.2 KB` on stderr.
fn print_summary(sent: &SendRequestOutput, view: &Value, saved: Option<&RequestId>) {
    let style = match sent.status {
        0..=299 => GREEN,
        300..=399 => YELLOW,
        _ => RED,
    };
    let mut err = anstream::stderr();
    let mut line = format!(
        "{style}{} {}{style:#} {DIM}· {} · {}",
        sent.status,
        reason(sent.status),
        format_duration(sent.duration_ms),
        format_size(sent.body_size),
    );
    if let Some(ct) = header(view, "content-type") {
        let ct = ct.split(';').next().unwrap_or(ct).trim();
        line.push_str(&format!(" · {ct}"));
    }
    line.push_str(&format!("{DIM:#}"));
    let _ = writeln!(err, "{line}");
    if let Some(id) = saved {
        let _ = writeln!(err, "saved as {id}: send it again with `dispatch run {id}`");
    }
}

/// `--json`'s document. A struct, so fields keep this order.
#[derive(serde::Serialize)]
struct JsonOutput<'a> {
    ok: bool,
    status: u16,
    reason: &'static str,
    method: &'a Method,
    url: &'a str,
    http_version: &'a str,
    headers: &'a Value,
    body: Value,
    /// The body parsed, when it is JSON (as received: key order kept).
    #[serde(skip_serializing_if = "Option::is_none")]
    json: Option<Box<serde_json::value::RawValue>>,
    body_encoding: Value,
    body_size: u64,
    body_truncated: &'a Value,
    duration_ms: u64,
    timing: &'a dispatcher_core::transport::Timing,
    redirects: usize,
    response_id: &'a dispatcher_core::state::ResponseId,
    #[serde(skip_serializing_if = "Option::is_none")]
    saved: Option<&'a RequestId>,
    exit_code: u8,
}

fn print_json(
    method: &Method,
    sent: &SendRequestOutput,
    view: &Value,
    base64_body: Option<&str>,
    saved: Option<&RequestId>,
    code: Code,
) -> anyhow::Result<()> {
    let json = match base64_body {
        // Indented one level, as the field sits at depth 1 of the
        // pretty-printed document (JSON strings hold no raw newlines).
        None => json_body(view).and_then(|text| {
            serde_json::value::RawValue::from_string(pretty_json(text).replace('\n', "\n  ")).ok()
        }),
        Some(_) => None,
    };
    let doc = JsonOutput {
        ok: code == Code::OK,
        status: sent.status,
        reason: reason(sent.status),
        method,
        url: &sent.url,
        http_version: &sent.http_version,
        headers: &view["headers"],
        body: base64_body.map_or_else(|| view["body"].clone(), |b| json!(b)),
        json,
        body_encoding: if base64_body.is_some() {
            json!("base64")
        } else {
            view["body_encoding"].clone()
        },
        body_size: sent.body_size,
        body_truncated: &view["body_truncated"],
        duration_ms: sent.duration_ms,
        timing: &sent.timing,
        redirects: sent.redirects,
        response_id: &sent.response_id,
        saved,
        exit_code: code.0,
    };
    println!("{}", serde_json::to_string_pretty(&doc)?);
    Ok(())
}

/// The reason phrase for common statuses (HTTP/2 has none on the wire).
pub fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        418 => "I'm a teapot",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn userinfo_is_redacted_in_messages() {
        assert_eq!(
            redact_userinfo("nothing answered at http://u:pw123@host:9/x (and https://t0k@a.io)"),
            "nothing answered at http://••••@host:9/x (and https://••••@a.io)"
        );
        assert_eq!(redact_userinfo("http://host/a@b"), "http://host/a@b");
    }

    #[test]
    fn normalizes_urls() {
        assert_eq!(normalize_url(":3000/users"), "http://localhost:3000/users");
        assert_eq!(normalize_url(":/users"), "http://localhost/users");
        assert_eq!(
            normalize_url("localhost:3000/users"),
            "http://localhost:3000/users"
        );
        assert_eq!(normalize_url("127.0.0.1:8080"), "http://127.0.0.1:8080");
        assert_eq!(normalize_url("192.168.1.4/x"), "http://192.168.1.4/x");
        assert_eq!(normalize_url("[::1]:3000/x"), "http://[::1]:3000/x");
        assert_eq!(normalize_url("api:8080/x"), "http://api:8080/x");
        assert_eq!(normalize_url("app.localhost/x"), "http://app.localhost/x");
        assert_eq!(
            normalize_url("api.example.com/v1?q=1"),
            "https://api.example.com/v1?q=1"
        );
        assert_eq!(normalize_url("http://x.com"), "http://x.com");
        assert_eq!(normalize_url("{{base_url}}/users"), "{{base_url}}/users");
    }

    #[test]
    fn parses_items() {
        assert_eq!(
            parse_item("name=ada").unwrap(),
            Item::Field("name".into(), json!("ada"))
        );
        assert_eq!(
            parse_item("age:=36").unwrap(),
            Item::Field("age".into(), json!(36))
        );
        assert_eq!(
            parse_item("tags:=[\"a\"]").unwrap(),
            Item::Field("tags".into(), json!(["a"]))
        );
        assert_eq!(
            parse_item("page==2").unwrap(),
            Item::Query("page".into(), "2".into())
        );
        assert_eq!(
            parse_item("Authorization:Bearer x").unwrap(),
            Item::Header("Authorization".into(), "Bearer x".into())
        );
        assert_eq!(
            parse_item("X-A: b=c").unwrap(),
            Item::Header("X-A".into(), "b=c".into())
        );
        assert_eq!(
            parse_item("url=http://x").unwrap(),
            Item::Field("url".into(), json!("http://x"))
        );
        assert_eq!(
            parse_item("naïve=ü").unwrap(),
            Item::Field("naïve".into(), json!("ü"))
        );
        assert!(parse_item("novalue").is_err());
        assert!(parse_item("=x").is_err());
        assert!(parse_item("age:=nope").is_err());
    }

    #[test]
    fn pretty_prints_without_reordering() {
        assert_eq!(
            pretty_json(r#"{"b":1,"a":[1, 2,{}],"c":"x, y: {z}","d":[],"e":1.50}"#),
            "{\n  \"b\": 1,\n  \"a\": [\n    1,\n    2,\n    {}\n  ],\n  \"c\": \"x, y: {z}\",\n  \"d\": [],\n  \"e\": 1.50\n}"
        );
        assert_eq!(pretty_json(r#""a\"b""#), r#""a\"b""#);
        let v = json!({ "z": [1, { "y": null }], "a": "q\"" });
        assert_eq!(
            pretty_json(&v.to_string()),
            serde_json::to_string_pretty(&v).unwrap()
        );
    }

    #[test]
    fn builds_json_objects_in_order() {
        let fields = vec![
            ("name".to_owned(), json!("ada")),
            ("age".to_owned(), json!(36)),
            ("name".to_owned(), json!("grace")),
        ];
        assert_eq!(
            json_object(&fields).unwrap(),
            r#"{"name":"grace","age":36}"#
        );
    }

    #[test]
    fn picks_body_types() {
        assert!(matches!(
            body_from_data("{\"a\":1}", false),
            Body::Json { .. }
        ));
        assert_eq!(
            body_from_data("a=1&b=2", false),
            Body::Text {
                content: "a=1&b=2".into(),
                content_type: Some("application/x-www-form-urlencoded".into())
            }
        );
        assert_eq!(
            body_from_data("hello world", false),
            Body::Text {
                content: "hello world".into(),
                content_type: None
            }
        );
        assert_eq!(
            body_from_data("a=1", true),
            Body::Text {
                content: "a=1".into(),
                content_type: None
            }
        );
    }

    #[test]
    fn derives_save_targets() {
        let get = Method::new("GET").unwrap();
        assert_eq!(
            save_target("users/list", &get, "http://x/users"),
            (Some("users".into()), "list".into())
        );
        assert_eq!(
            save_target("health", &get, "http://x/health"),
            (None, "health".into())
        );
        assert_eq!(
            save_target("", &get, "http://localhost:3000/users/1?x=1"),
            (None, "get users/1".into())
        );
    }
}
