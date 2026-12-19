//! `dispatch run <TARGET>...`: send requests by id, file or folder.
//!
//! Every send is `request.send` (then `response.get` for `--show-body`), so
//! the CLI behaves exactly like the app and agents.

use std::collections::{BTreeSet, HashSet};
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anstyle::{AnsiColor, Style};
use clap::{Args, ValueEnum};
use dispatcher_core::action::{ActionError, ErrorCode};
use dispatcher_core::actions::{OpenWorkspaceOutput, SendRequestOutput};
use dispatcher_core::events::Event;
use dispatcher_core::expect::{CheckKind, CheckResult, ExpectReport};
use dispatcher_core::transport::Timing;
use dispatcher_core::{Method, RequestId, TreeNode};
use dispatcher_protocol::Backend;
use futures::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use windlass_protocol::Lagged;

use crate::backend::{BackendMode, OpenedBackend, open_backend};
use crate::cli::GlobalArgs;
use crate::commands::{block_on, code_for, invoke, open, open_workspace, workspace_root};
use crate::daemon_spawn::SpawnOptions;
use crate::exit::{Code, Exit, code_of};

/// Bodies shown by `--show-body` are cut after this many bytes.
pub const SHOW_BODY_MAX_BYTES: u64 = 64 * 1024;

const RUN_EXAMPLES: &str = "\
Examples:
  dispatch run users/list                  # one request by id (`dispatch ls` lists them)
  dispatch run users --env prod            # every request in a folder
  dispatch run auth users                  # auth first: its [capture] values feed users
  dispatch run . --report junit=report.xml # all of them, with a JUnit report for CI
  dispatch run . --output json --parallel 4   # CI-style JSON report
  dispatch run users --watch               # re-run on every change to the workspace";

const SECRETS_HELP: &str = "\
Examples:
  dispatch run users/list                  # one request by id (`dispatch ls` lists them)
  dispatch run users --env prod            # every request in a folder
  dispatch run auth users                  # auth first: its [capture] values feed users
  dispatch run . --report junit=report.xml # all of them, with a JUnit report for CI
  dispatch run . --output json --parallel 4   # CI-style JSON report
  dispatch run users --watch               # re-run on every change to the workspace

Checks and captures:
  A request file's [expect] table says what the response must look like
  (status, max_ms, body_contains, headers, json); a failed check fails the
  request. With an expected status, --fail-on-status doesn't apply to it.
  [capture] takes values from a response (\"$.token\", \"header.Location\",
  \"cookie.session\") for later requests of the same run, as {{name}}.
  Requests run in the order given, each folder in folder.toml order, then
  path order; with --parallel, a request may start before an earlier one's
  captures exist. Captured credentials are never printed or written to disk.

Watch:
  --watch runs the targets once, then again whenever a request, environment
  or dispatcher.toml changes (edits on disk, or through the app or an agent),
  after 200 ms without further changes. It uses the daemon's file watcher,
  starting the daemon if needed, so it can't be combined with --no-daemon,
  and it prints human output only (no --output json). Ctrl-C stops it and
  exits with the last run's exit code.

Secrets:
  Values for an environment's [secrets] come from the OS keychain
  (`dispatch secret set NAME` stores one; service \"dispatcher:<workspace id>\",
  account \"<env>/<name>\"), then from DISPATCHER_SECRET_<NAME> environment
  variables (name uppercased, other characters as _), which is how CI
  provides them. Those variables are read from this shell, also when a
  daemon runs the request. `dispatch secret list` shows where each comes
  from. Set DISPATCHER_SECRETS=env to skip the keychain entirely.

Exit codes:
  0  every response passed its [expect] checks (or, without an expected
     status, had a status below --fail-on-status)
  1  a check failed, a status >= --fail-on-status, or a transport error
  2  usage or workspace error: unknown target, missing variable, bad file";

#[derive(Debug, Args)]
#[command(after_help = RUN_EXAMPLES, after_long_help = SECRETS_HELP)]
pub struct RunArgs {
    /// Request ids, request files or folders (`.`: every request).
    ///
    /// Request ids (`users/create-user`), request files
    /// (`requests/users/create-user.toml`) or folders (`users`,
    /// `requests/users`; every request inside, recursively, in path order,
    /// or the order a folder.toml gives its children).
    /// Paths are resolved against the current directory, then the workspace.
    #[arg(required = true, value_name = "TARGET")]
    pub targets: Vec<String>,
    /// Environment (file stem under environments/). Default: the
    /// workspace's default_environment.
    #[arg(long, short, value_name = "NAME")]
    pub env: Option<String>,
    /// A variable for this run; wins over every other source. Repeatable.
    #[arg(long = "var", value_name = "NAME=VALUE", value_parser = parse_var)]
    pub vars: Vec<(String, String)>,
    /// The workspace (or a directory inside it). Default: found by walking
    /// up from the current directory.
    #[arg(long, short, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
    /// A response with this status or higher counts as a failure.
    #[arg(long, default_value_t = 400, value_name = "STATUS")]
    pub fail_on_status: u16,
    /// Output format.
    #[arg(long, short, value_enum, default_value_t = OutputFormat::Human)]
    pub output: OutputFormat,
    /// Same as `--output json` (as in one-off requests).
    #[arg(long, conflicts_with = "output")]
    pub json: bool,
    /// Send up to N requests at once. Output keeps the input order.
    #[arg(long, short, default_value = "1", value_name = "N")]
    pub parallel: NonZeroUsize,
    /// Print each response body (text, first 64 KiB).
    #[arg(long)]
    pub show_body: bool,
    /// Send every request in this mode instead of its own `mode`.
    /// `impersonated` and `in-page` need per-domain enablement
    /// (`dispatch browser impersonate|in-page allow DOMAIN`).
    #[arg(long, value_enum, value_name = "MODE")]
    pub mode: Option<ModeArg>,
    /// The browser to impersonate: chrome, edge, firefox, opera, safari,
    /// okhttp, or a versioned profile such as chrome_149
    /// (`dispatch call transport.list`). Implies
    /// `--mode impersonated` unless --mode is given.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
    /// Add the cookies synced from your browser for each URL's domain
    /// (`cookies = "browser"`; needs `dispatch browser cookies allow DOMAIN`).
    #[arg(long)]
    pub browser_cookies: bool,
    /// Run again whenever the workspace changes, until Ctrl-C. Needs the
    /// daemon (started if needed); human output only.
    #[arg(long)]
    pub watch: bool,
    /// Time DNS, TCP connect and TLS on a fresh connection
    /// (`settings.trace`): a phase line per request on stderr, and the
    /// phases in `--output json`'s `timing`. Direct mode only.
    #[arg(long)]
    pub trace: bool,
    /// Also write a report for CI: `junit=PATH` (JUnit XML, one test case
    /// per request, failures listing each failed check).
    #[arg(long, value_name = "FORMAT=PATH", value_parser = parse_report)]
    pub report: Option<Report>,
}

/// `--report`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    /// `junit=PATH`.
    Junit(PathBuf),
}

fn parse_report(s: &str) -> Result<Report, String> {
    match s.split_once('=') {
        Some(("junit", path)) if !path.trim().is_empty() => Ok(Report::Junit(PathBuf::from(path))),
        _ => Err(format!("expected junit=PATH, got {s:?}")),
    }
}

/// `--mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ModeArg {
    /// A plain HTTP client request.
    Direct,
    /// With a browser's TLS and HTTP/2 fingerprint (--profile picks it).
    Impersonated,
    /// From inside an open tab of the site, through the browser extension.
    #[value(alias = "in_page")]
    InPage,
}

impl ModeArg {
    /// The request model's mode.
    pub fn send_mode(self) -> dispatcher_core::model::SendMode {
        use dispatcher_core::model::SendMode;
        match self {
            Self::Direct => SendMode::Direct,
            Self::Impersonated => SendMode::Impersonated,
            Self::InPage => SendMode::InPage,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Impersonated => "impersonated",
            Self::InPage => "in_page",
        }
    }
}

impl RunArgs {
    /// `request.send`'s `overrides` from --mode, --profile,
    /// --browser-cookies and --trace; `None` when none is given.
    fn overrides(&self) -> Option<Value> {
        let mut overrides = serde_json::Map::new();
        let mode = self
            .mode
            .or(self.profile.is_some().then_some(ModeArg::Impersonated));
        if let Some(mode) = mode {
            overrides.insert("mode".into(), json!(mode.as_str()));
        }
        if let Some(profile) = &self.profile {
            overrides.insert("profile".into(), json!(profile));
        }
        if self.browser_cookies {
            overrides.insert("cookies".into(), json!("browser"));
        }
        if self.trace {
            overrides.insert("settings".into(), json!({ "trace": true }));
        }
        (!overrides.is_empty()).then_some(Value::Object(overrides))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// One line per request, then a summary.
    Human,
    /// One JSON document: `{ results, summary }`.
    Json,
}

pub(crate) fn parse_var(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some((name, value)) if !name.trim().is_empty() => {
            Ok((name.trim().to_owned(), value.to_owned()))
        }
        _ => Err(format!("expected NAME=VALUE, got {s:?}")),
    }
}

pub fn run(global: &GlobalArgs, args: &RunArgs) -> anyhow::Result<Code> {
    block_on(global, run_async(global, args))
}

async fn run_async(global: &GlobalArgs, args: &RunArgs) -> anyhow::Result<Code> {
    if args.watch {
        check_watch_args(global, args)?;
    }
    let cwd = std::env::current_dir()?;
    let root = workspace_root(args.workspace.as_deref(), &cwd)?;
    if args.watch {
        return watch(global, args, &cwd, &root).await;
    }
    let opened = open(global).await?;
    Ok(run_once(&opened, args, &cwd, &root).await?.code)
}

/// What one run of the targets ended with.
struct RunReport {
    code: Code,
    /// The workspace's id, to match its change events.
    workspace_id: String,
}

/// Opens the workspace, resolves the targets and sends them once.
async fn run_once(
    opened: &OpenedBackend,
    args: &RunArgs,
    cwd: &Path,
    root: &Path,
) -> anyhow::Result<RunReport> {
    let backend = Arc::clone(&opened.backend);
    let ws = open_workspace(&*backend, root).await?;
    report_diagnostics(&ws);
    let root = PathBuf::from(&ws.workspace.root);

    let env = args
        .env
        .clone()
        .or_else(|| ws.workspace.default_environment.clone());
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
                "none (add a file under environments/)".to_owned()
            } else {
                available.join(", ")
            }
        ))
        .into());
    }

    let index = Index::new(&ws.tree, &ws.order);
    let plan = resolve_targets(&args.targets, cwd, &root, &index)?;
    let widths = (
        plan.iter()
            .map(|p| p.method.to_string().len())
            .max()
            .unwrap_or(0),
        plan.iter().map(|p| p.id.as_str().len()).max().unwrap_or(0),
    );

    // Captures of this run are kept under a fresh name, cleared at the end.
    let run = format!("dispatch-run-{}", uuid::Uuid::new_v4());
    let shared = Arc::new(SendContext {
        backend: Arc::clone(&backend),
        run: run.clone(),
        workspace: ws.workspace.root.clone(),
        env: env.clone(),
        vars: args
            .vars
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect(),
        show_body: args.show_body,
        overrides: args.overrides(),
    });
    let started = Instant::now();
    let mut results = futures::stream::iter(plan.into_iter().map(|planned| {
        let shared = Arc::clone(&shared);
        async move { shared.send(planned).await }
    }))
    .buffered(args.parallel.get());

    let human = args.output == OutputFormat::Human && !args.json;
    let mut stdout = anstream::stdout();
    let mut outcomes = Vec::new();
    while let Some(outcome) = results.next().await {
        if human {
            print_human(&mut stdout, &outcome, args.fail_on_status, widths)?;
            if args.trace
                && let Ok(out) = &outcome.result
            {
                stdout.flush()?;
                print_waterfall(&out.timing);
            }
        }
        outcomes.push(outcome);
    }
    let summary = Summary::new(&outcomes, args.fail_on_status, started.elapsed());
    // Nothing to clear when no request captured anything; errors don't
    // matter (the store drops old runs on its own).
    if outcomes
        .iter()
        .any(|o| o.result.as_ref().is_ok_and(|out| !out.captures.is_empty()))
    {
        let _ = invoke(&*backend, "capture.clear", json!({ "run": run })).await;
    }
    if let Some(Report::Junit(path)) = &args.report {
        let xml = junit(&ws.workspace.name, &outcomes, args.fail_on_status, &summary);
        std::fs::write(path, xml).map_err(|e| {
            Exit::usage(format!(
                "cannot write the report to {}: {e}",
                path.display()
            ))
        })?;
    }

    if human {
        print_summary(&mut stdout, &summary)?;
    } else {
        let results: Vec<Value> = outcomes
            .iter()
            .map(|o| o.to_json(args.fail_on_status))
            .collect();
        let doc = json!({
            "results": results,
            "summary": {
                "total": summary.total,
                "passed": summary.passed,
                "failed": summary.failed,
                "errors": summary.errors,
                "duration_ms": summary.duration_ms,
                "exit_code": summary.code.0,
                "assertions": { "passed": summary.checks_passed, "failed": summary.checks_failed },
                "fail_on_status": args.fail_on_status,
                "workspace": ws.workspace.root,
                "env": env,
                "backend": opened.kind.name(),
            },
        });
        writeln!(stdout, "{}", serde_json::to_string_pretty(&doc)?)?;
    }
    Ok(RunReport {
        code: summary.code,
        workspace_id: ws.workspace.id,
    })
}

// ---------------------------------------------------------------------------
// Watch

/// Quiet time after the last change before a re-run, so a save that touches
/// several files (or an editor's write-rename) runs once.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(200);

/// Usage errors for `--watch`, checked before anything runs.
fn check_watch_args(global: &GlobalArgs, args: &RunArgs) -> anyhow::Result<()> {
    if args.output == OutputFormat::Json {
        return Err(Exit::usage(
            "--watch prints human output only; drop --output json (or --watch)",
        )
        .into());
    }
    if global.no_daemon {
        return Err(Exit::usage(
            "--watch needs the daemon's file watcher; drop --no-daemon (the daemon is started if needed)",
        )
        .into());
    }
    Ok(())
}

/// `run --watch`: runs once, then again after each (debounced) change to the
/// workspace reported by the daemon, until Ctrl-C (the last run's code).
/// Errors in a run (unknown target, bad environment) are printed and keep
/// the watch going, since the next edit may fix them.
async fn watch(
    global: &GlobalArgs,
    args: &RunArgs,
    cwd: &Path,
    root: &Path,
) -> anyhow::Result<Code> {
    let spawn = SpawnOptions {
        verbose: global.verbose,
        ..SpawnOptions::default()
    };
    let opened = open_backend(BackendMode::Daemon, &global.socket_path()?, &spawn).await?;
    // Subscribe before the first run, so no change is missed.
    let mut events = opened
        .backend
        .subscribe()
        .await
        .map_err(|e| anyhow::anyhow!("cannot subscribe to the daemon's events: {e}"))?;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut last: Option<Code> = None;
    let mut workspace_id: Option<String> = None;
    let mut changed: Vec<String> = Vec::new();
    let mut stdout = anstream::stdout();
    loop {
        if !changed.is_empty() {
            writeln!(
                stdout,
                "\n{DIM}── changed: {} ──{DIM:#}",
                describe_changes(&changed)
            )?;
            changed.clear();
        }
        tokio::select! {
            biased;
            _ = &mut ctrl_c => return Ok(interrupted(last)),
            result = run_once(&opened, args, cwd, root) => match result {
                Ok(report) => {
                    last = Some(report.code);
                    workspace_id = Some(report.workspace_id);
                }
                Err(error) => {
                    last = Some(code_of(&error));
                    eprintln!("error: {error:#}");
                }
            },
        }
        stdout.flush()?;
        eprintln!("{DIM}watching for changes; Ctrl-C to stop{DIM:#}");

        // Wait for a relevant change, then until changes stop for a while.
        let mut deadline: Option<tokio::time::Instant> = None;
        loop {
            let quiet = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _ = &mut ctrl_c => return Ok(interrupted(last)),
                event = events.next() => {
                    let Some(event) = event else {
                        anyhow::bail!("the daemon closed the connection; stopped watching");
                    };
                    if let Some(what) = relevant_change(&event, workspace_id.as_deref()) {
                        if !changed.contains(&what) {
                            changed.push(what);
                        }
                        deadline = Some(tokio::time::Instant::now() + WATCH_DEBOUNCE);
                    }
                }
                () = quiet => break,
            }
        }
    }
}

/// The last finished run's code (130 if none finished), after ending the
/// `^C` line.
fn interrupted(last: Option<Code>) -> Code {
    eprintln!();
    last.unwrap_or(Code::INTERRUPTED)
}

/// What changed, if `event` is a change to the watched workspace (any
/// workspace while its id is unknown, after a failed first open). A lag
/// means events were dropped, so it counts as a change.
fn relevant_change(event: &Result<Event, Lagged>, workspace: Option<&str>) -> Option<String> {
    let ours = |id: &str| workspace.is_none_or(|w| w == id);
    match event {
        Ok(Event::RequestChanged { workspace_id, id }) if ours(workspace_id) => Some(id.clone()),
        Ok(Event::WorkspaceChanged { workspace_id, path }) if ours(workspace_id) => {
            Some(path.clone())
        }
        Ok(_) => None,
        Err(_) => Some("(missed events)".to_owned()),
    }
}

/// `a, b, c and 2 more`.
fn describe_changes(changed: &[String]) -> String {
    const SHOWN: usize = 3;
    let mut text = changed
        .iter()
        .take(SHOWN)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if changed.len() > SHOWN {
        text.push_str(&format!(" and {} more", changed.len() - SHOWN));
    }
    text
}

/// Prints the workspace's load errors (skipped files) to stderr.
fn report_diagnostics(ws: &OpenWorkspaceOutput) {
    for d in &ws.workspace.diagnostics {
        if d.severity == dispatcher_core::Severity::Error {
            let at = match (d.line, d.column) {
                (Some(l), Some(c)) => format!(":{l}:{c}"),
                (Some(l), None) => format!(":{l}"),
                _ => String::new(),
            };
            eprintln!("warning: skipped {}{at}: {}", d.path.display(), d.message);
        }
    }
}

// ---------------------------------------------------------------------------
// Targets

/// The workspace's requests in run order (path order, except where a
/// folder.toml orders a folder's children), and its folders.
#[derive(Debug)]
struct Index {
    requests: Vec<(RequestId, Method)>,
    folders: BTreeSet<String>,
}

impl Index {
    /// `root_order` is `workspace.open`'s top-level folder.toml `order`.
    fn new(tree: &[TreeNode], root_order: &[String]) -> Self {
        fn folders(nodes: &[TreeNode], out: &mut BTreeSet<String>) {
            for node in nodes {
                if let TreeNode::Folder { path, children, .. } = node {
                    out.insert(path.clone());
                    folders(children, out);
                }
            }
        }
        let mut index = Self {
            // Path order, except where a folder.toml orders its children.
            requests: dispatcher_core::run_order(tree, root_order)
                .into_iter()
                .map(|(id, method)| (id.clone(), method.clone()))
                .collect(),
            folders: BTreeSet::new(),
        };
        folders(tree, &mut index.folders);
        index
    }

    fn find(&self, id: &str) -> Option<usize> {
        self.requests.iter().position(|(r, _)| r.as_str() == id)
    }

    /// Every request under `folder` (`""` for all), in run order.
    fn under(&self, folder: &str) -> Vec<usize> {
        let prefix = format!("{folder}/");
        (0..self.requests.len())
            .filter(|&i| folder.is_empty() || self.requests[i].0.as_str().starts_with(&prefix))
            .collect()
    }

    /// Up to five ids or folders that look like `target`.
    fn suggestions(&self, target: &str) -> Vec<String> {
        let target = normalize(target);
        let last = target.rsplit('/').next().unwrap_or(&target).to_owned();
        let mut scored: Vec<(f64, String)> = self
            .requests
            .iter()
            .map(|(id, _)| id.as_str().to_owned())
            .chain(self.folders.iter().map(|f| format!("{f}/")))
            .filter_map(|candidate| {
                let bare = candidate.trim_end_matches('/');
                let mut score = strsim::normalized_damerau_levenshtein(&target, bare);
                let candidate_last = bare.rsplit('/').next().unwrap_or(bare);
                if !last.is_empty() && (candidate_last == last || bare.contains(target.as_str())) {
                    score = score.max(0.9);
                }
                score = score.max(strsim::jaro_winkler(&last, candidate_last) - 0.15);
                (score >= 0.6).then_some((score, candidate))
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        scored.into_iter().take(5).map(|(_, c)| c).collect()
    }
}

/// A target as an id: no trailing `/`, `.toml` or leading `requests/`.
pub(crate) fn normalize(target: &str) -> String {
    let t = target.trim().trim_end_matches('/');
    let t = t.strip_prefix("./").unwrap_or(t);
    let t = t.strip_suffix(".toml").unwrap_or(t);
    let t = t.strip_prefix("requests/").unwrap_or(t);
    t.to_owned()
}

/// One request to send.
#[derive(Debug, Clone)]
struct Planned {
    id: RequestId,
    method: Method,
}

/// Resolves every target to requests, in order, without duplicates.
fn resolve_targets(
    targets: &[String],
    cwd: &Path,
    root: &Path,
    index: &Index,
) -> anyhow::Result<Vec<Planned>> {
    let mut seen = HashSet::new();
    let mut plan = Vec::new();
    for target in targets {
        for i in resolve_target(target, cwd, root, index)? {
            if seen.insert(i) {
                let (id, method) = &index.requests[i];
                plan.push(Planned {
                    id: id.clone(),
                    method: method.clone(),
                });
            }
        }
    }
    Ok(plan)
}

fn resolve_target(
    target: &str,
    cwd: &Path,
    root: &Path,
    index: &Index,
) -> anyhow::Result<Vec<usize>> {
    // A path, relative to the current directory, then to the workspace.
    for base in [cwd, root] {
        if let Ok(path) = std::fs::canonicalize(base.join(target)) {
            return resolve_path(target, &path, root, index);
        }
    }
    // An id or a folder path under requests/.
    let name = normalize(target);
    if let Some(i) = index.find(&name) {
        return Ok(vec![i]);
    }
    if index.folders.contains(&name) {
        return non_empty(target, index.under(&name));
    }
    Err(unknown_target(target, root, index).into())
}

fn resolve_path(
    target: &str,
    path: &Path,
    root: &Path,
    index: &Index,
) -> anyhow::Result<Vec<usize>> {
    if path == root {
        return non_empty(target, index.under(""));
    }
    let requests_dir = root.join(dispatcher_core::workspace::REQUESTS_DIR);
    let Ok(rel) = path.strip_prefix(&requests_dir) else {
        return Err(Exit::usage(format!(
            "{target:?} is not a request file or folder: it is outside {}",
            requests_dir.display()
        ))
        .into());
    };
    let rel: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let rel = rel.join("/");
    if path.is_dir() {
        return non_empty(target, index.under(&rel));
    }
    let id = rel.strip_suffix(".toml").ok_or_else(|| {
        Exit::usage(format!(
            "{target:?} is not a request file (expected a .toml file)"
        ))
    })?;
    index.find(id).map(|i| vec![i]).ok_or_else(|| {
        Exit::usage(format!(
            "{target:?} is not a loaded request (see the warnings above, or check the file)"
        ))
        .into()
    })
}

fn non_empty(target: &str, found: Vec<usize>) -> anyhow::Result<Vec<usize>> {
    if found.is_empty() {
        return Err(Exit::usage(format!(
            "no requests in {target:?}; add a .toml file under requests/"
        ))
        .into());
    }
    Ok(found)
}

fn unknown_target(target: &str, root: &Path, index: &Index) -> Exit {
    if index.requests.is_empty() {
        return Exit::usage(format!(
            "unknown target {target:?}: the workspace at {} has no requests yet; \
             add a .toml file under requests/",
            root.display()
        ));
    }
    let mut message = format!(
        "unknown target {target:?}: not a request id, request file or folder in {}",
        root.display()
    );
    let suggestions = index.suggestions(target);
    if suggestions.is_empty() {
        message.push_str("\n  list the requests with `dispatch ls`");
    } else {
        message.push_str("\n  did you mean:");
        for s in suggestions {
            message.push_str("\n    ");
            message.push_str(&s);
        }
    }
    Exit::usage(message)
}

// ---------------------------------------------------------------------------
// Sending

struct SendContext {
    backend: Arc<dyn Backend>,
    /// The `run` of every send, so captures flow between them.
    run: String,
    workspace: String,
    env: Option<String>,
    vars: serde_json::Map<String, Value>,
    show_body: bool,
    overrides: Option<Value>,
}

impl SendContext {
    async fn send(&self, planned: Planned) -> Outcome {
        let mut input = json!({
            "workspace": self.workspace,
            "id": planned.id,
            "vars": self.vars,
            // The body, when shown, comes from response.get.
            "max_body_bytes": 0,
            "run": self.run,
        });
        if let Some(env) = &self.env {
            input["env"] = json!(env);
        }
        if let Some(overrides) = &self.overrides {
            input["overrides"] = overrides.clone();
        }
        let result = invoke(&*self.backend, "request.send", input)
            .await
            .and_then(|out| {
                serde_json::from_value::<SendRequestOutput>(out).map_err(|e| {
                    ActionError::internal(format!("unexpected request.send output: {e}"))
                })
            });
        let body = match (&result, self.show_body) {
            (Ok(out), true) => Some(
                invoke(
                    &*self.backend,
                    "response.get",
                    json!({
                        "response_id": out.response_id,
                        "body": "text",
                        "max_bytes": SHOW_BODY_MAX_BYTES,
                    }),
                )
                .await
                .map(Body::from_view),
            ),
            _ => None,
        };
        Outcome {
            id: planned.id,
            method: planned.method,
            result,
            body,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct Body {
    text: String,
    truncated: bool,
    size: u64,
}

impl Body {
    fn from_view(view: Value) -> Self {
        Self {
            text: view["body"].as_str().unwrap_or_default().to_owned(),
            truncated: view["body_truncated"].as_bool().unwrap_or(false),
            size: view["body_size"].as_u64().unwrap_or(0),
        }
    }
}

#[derive(Debug)]
struct Outcome {
    id: RequestId,
    method: Method,
    result: Result<SendRequestOutput, ActionError>,
    body: Option<Result<Body, ActionError>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Passed,
    /// Status >= fail-on-status, or a transport (or other runtime) error.
    Failed,
    /// Invalid input (missing variable, bad template) or not found: exit 2.
    Error,
}

impl Outcome {
    fn verdict(&self, fail_on_status: u16) -> Verdict {
        match &self.result {
            Ok(out) if out.assertions.as_ref().is_some_and(|a| !a.ok()) => Verdict::Failed,
            // An expected status (which passed) replaces --fail-on-status.
            Ok(out) if expects_status(out) => Verdict::Passed,
            Ok(out) if out.status < fail_on_status => Verdict::Passed,
            Ok(_) => Verdict::Failed,
            Err(e) if code_for(e.code) == Code::USAGE => Verdict::Error,
            Err(_) => Verdict::Failed,
        }
    }

    fn to_json(&self, fail_on_status: u16) -> Value {
        let ok = self.verdict(fail_on_status) == Verdict::Passed;
        let mut v = json!({ "id": self.id, "method": self.method.to_string(), "ok": ok });
        match &self.result {
            Ok(out) => {
                v["status"] = json!(out.status);
                v["http_version"] = json!(out.http_version);
                v["url"] = json!(out.url);
                v["timing"] = json!(out.timing);
                v["duration_ms"] = json!(out.duration_ms);
                v["body_size"] = json!(out.body_size);
                v["redirects"] = json!(out.redirects);
                v["response_id"] = json!(out.response_id);
                if let Some(assertions) = &out.assertions {
                    v["assertions"] = json!(assertions);
                }
                if !out.captures.is_empty() {
                    v["captures"] = json!(out.captures);
                }
            }
            Err(e) => v["error"] = json!(e),
        }
        match &self.body {
            Some(Ok(body)) => {
                v["body"] = json!(body.text);
                v["body_truncated"] = json!(body.truncated);
            }
            Some(Err(e)) => v["body_error"] = json!(e),
            None => {}
        }
        v
    }
}

// ---------------------------------------------------------------------------
// Output

const GREEN: Style = AnsiColor::Green.on_default();
const RED: Style = AnsiColor::Red.on_default();
const YELLOW: Style = AnsiColor::Yellow.on_default();
const DIM: Style = Style::new().dimmed();
const BOLD: Style = Style::new().bold();

/// `✓ 200 GET    users/list-users  123 ms  1.2 KB`, or `✗ ...` with the
/// error; the body below it with `--show-body`.
fn print_human(
    w: &mut impl Write,
    o: &Outcome,
    fail_on_status: u16,
    (method_width, id_width): (usize, usize),
) -> std::io::Result<()> {
    let verdict = o.verdict(fail_on_status);
    let (mark, style) = match verdict {
        Verdict::Passed => ("✓", GREEN),
        Verdict::Failed | Verdict::Error => ("✗", RED),
    };
    let method = o.method.to_string();
    let id = o.id.as_str();
    let mw = method_width.max(method.len());
    let iw = id_width.max(id.len());
    match &o.result {
        Ok(out) => {
            writeln!(
                w,
                "{style}{mark} {status}{style:#} {method:<mw$} {id:<iw$}  {DIM}{time:>7}  {size:>8}{checks}{DIM:#}",
                status = out.status,
                time = format_duration(out.duration_ms),
                size = format_size(out.body_size),
                checks = describe_checks(out),
            )?;
            for failed in failures(out) {
                writeln!(w, "      {RED}✗ {failed}{RED:#}")?;
            }
            if verdict == Verdict::Failed && out.assertions.as_ref().is_none_or(ExpectReport::ok) {
                writeln!(
                    w,
                    "      {RED}✗ status {} is at or above --fail-on-status {fail_on_status}{RED:#} \
                     {DIM}(add [expect] status = {} to expect it){DIM:#}",
                    out.status, out.status
                )?;
            }
        }
        Err(e) => {
            writeln!(
                w,
                "{style}{mark} ERR{style:#} {method:<mw$} {id:<iw$}  {style}{}{style:#}",
                describe_error(e)
            )?;
            if let Some(missing) = missing_variables(e) {
                let example = missing.first().map_or("name", String::as_str);
                writeln!(
                    w,
                    "      {YELLOW}hint:{YELLOW:#} for a token or password, store it once with \
                     `dispatch secret set {example}` (in CI set DISPATCHER_SECRET_{}); else define it \
                     in the environment file or pass --var {example}=VALUE",
                    env_name(example)
                )?;
            }
        }
    }
    match &o.body {
        Some(Ok(body)) => {
            if body.text.is_empty() {
                writeln!(w, "    {DIM}(empty body){DIM:#}")?;
            }
            for line in body.text.lines() {
                writeln!(w, "    {line}")?;
            }
            if body.truncated {
                writeln!(
                    w,
                    "    {DIM}… truncated at {} of {}{DIM:#}",
                    format_size(SHOW_BODY_MAX_BYTES),
                    format_size(body.size)
                )?;
            }
        }
        Some(Err(e)) => writeln!(w, "    {RED}cannot read the body: {e}{RED:#}")?,
        None => {}
    }
    Ok(())
}

/// Whether the request's [expect] has a status check.
fn expects_status(out: &SendRequestOutput) -> bool {
    out.assertions
        .as_ref()
        .is_some_and(|a| a.results.iter().any(|r| r.check == CheckKind::Status))
}

/// `  · 3 assertions · captured token, user_id`, or nothing.
fn describe_checks(out: &SendRequestOutput) -> String {
    let mut parts = Vec::new();
    if let Some(a) = &out.assertions {
        let checks = a
            .results
            .iter()
            .filter(|r| r.check != CheckKind::Capture)
            .count();
        if checks > 0 {
            parts.push(format!(
                "{checks} {}",
                if checks == 1 {
                    "assertion"
                } else {
                    "assertions"
                }
            ));
        }
    }
    if !out.captures.is_empty() {
        let names: Vec<&str> = out.captures.iter().map(|c| c.name.as_str()).collect();
        parts.push(format!("captured {}", names.join(", ")));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("  · {}", parts.join(" · "))
    }
}

/// Each failed check, described (`$.id: expected to exist, got missing`).
fn failures(out: &SendRequestOutput) -> Vec<String> {
    out.assertions
        .iter()
        .flat_map(|a| a.results.iter())
        .filter(|r| !r.ok)
        .map(CheckResult::describe)
        .collect()
}

/// `missing variables: a, b`, `transport: connect: ...`, `code: message`.
fn describe_error(e: &ActionError) -> String {
    if let Some(missing) = missing_variables(e) {
        return format!("missing variables: {}", missing.join(", "));
    }
    format!("{}: {}", e.code, e.message)
}

fn missing_variables(e: &ActionError) -> Option<Vec<String>> {
    if e.code != ErrorCode::InvalidInput {
        return None;
    }
    let missing = e.details.as_ref()?.get("missing")?.as_array()?;
    Some(
        missing
            .iter()
            .filter_map(|m| m.as_str().map(str::to_owned))
            .collect(),
    )
}

/// The `DISPATCHER_SECRET_` suffix for a secret name.
fn env_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

struct Summary {
    total: usize,
    passed: usize,
    failed: usize,
    errors: usize,
    /// [expect] checks and captures, over every request.
    checks_passed: usize,
    checks_failed: usize,
    duration_ms: u64,
    code: Code,
}

impl Summary {
    fn new(outcomes: &[Outcome], fail_on_status: u16, elapsed: std::time::Duration) -> Self {
        let count = |v| {
            outcomes
                .iter()
                .filter(|o| o.verdict(fail_on_status) == v)
                .count()
        };
        let (passed, failed, errors) = (
            count(Verdict::Passed),
            count(Verdict::Failed),
            count(Verdict::Error),
        );
        let code = if errors > 0 {
            Code::USAGE
        } else if failed > 0 {
            Code::FAILED
        } else {
            Code::OK
        };
        let reports = || {
            outcomes
                .iter()
                .filter_map(|o| o.result.as_ref().ok()?.assertions.as_ref())
        };
        Self {
            total: outcomes.len(),
            passed,
            failed,
            errors,
            checks_passed: reports().map(|a| a.passed).sum(),
            checks_failed: reports().map(|a| a.failed).sum(),
            duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            code,
        }
    }
}

fn print_summary(w: &mut impl Write, s: &Summary) -> std::io::Result<()> {
    let noun = if s.total == 1 { "request" } else { "requests" };
    let mut parts = vec![format!("{GREEN}{} passed{GREEN:#}", s.passed)];
    if s.failed > 0 {
        parts.push(format!("{RED}{} failed{RED:#}", s.failed));
    }
    if s.errors > 0 {
        parts.push(format!("{RED}{} errored{RED:#}", s.errors));
    }
    let checks = s.checks_passed + s.checks_failed;
    if checks > 0 {
        let noun = if checks == 1 { "check" } else { "checks" };
        if s.checks_failed > 0 {
            parts.push(format!(
                "{RED}{} of {checks} {noun} failed{RED:#}",
                s.checks_failed
            ));
        } else {
            parts.push(format!("{DIM}{checks} {noun} passed{DIM:#}"));
        }
    }
    writeln!(
        w,
        "\n{BOLD}{} {noun}{BOLD:#}: {}  {DIM}in {}{DIM:#}",
        s.total,
        parts.join(", "),
        format_duration(s.duration_ms)
    )
}

// ---------------------------------------------------------------------------
// JUnit

/// A JUnit XML report: one `<testcase>` per request (classname: its folder),
/// a `<failure>` listing every failed check (or the status), an `<error>`
/// for requests that couldn't be sent. Everything in it is already masked.
fn junit(workspace: &str, outcomes: &[Outcome], fail_on_status: u16, s: &Summary) -> String {
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    #[allow(clippy::cast_precision_loss)] // display only
    let secs = |ms: u64| format!("{:.3}", ms as f64 / 1000.0);
    xml.push_str(&format!(
        "<testsuites name=\"dispatch run\" tests=\"{}\" failures=\"{}\" errors=\"{}\" time=\"{}\">\n",
        s.total,
        s.failed,
        s.errors,
        secs(s.duration_ms)
    ));
    xml.push_str(&format!(
        "  <testsuite name=\"{}\" tests=\"{}\" failures=\"{}\" errors=\"{}\" time=\"{}\">\n",
        xml_escape(workspace),
        s.total,
        s.failed,
        s.errors,
        secs(s.duration_ms)
    ));
    for o in outcomes {
        let id = o.id.as_str();
        let class = match id.rsplit_once('/') {
            Some((folder, _)) => folder.replace('/', "."),
            None => "requests".to_owned(),
        };
        let time = o.result.as_ref().map_or(0, |out| out.duration_ms);
        xml.push_str(&format!(
            "    <testcase classname=\"{}\" name=\"{}\" time=\"{}\"",
            xml_escape(&class),
            xml_escape(&format!("{} {id}", o.method)),
            secs(time)
        ));
        let verdict = o.verdict(fail_on_status);
        match (&o.result, verdict) {
            (_, Verdict::Passed) => xml.push_str("/>\n"),
            (Ok(out), _) => {
                let mut lines = failures(out);
                if lines.is_empty() {
                    lines.push(format!(
                        "status {} is at or above --fail-on-status {fail_on_status}",
                        out.status
                    ));
                }
                xml.push_str(&format!(
                    ">\n      <failure message=\"{}\" type=\"assertion\">{}</failure>\n    </testcase>\n",
                    xml_escape(&lines[0]),
                    xml_escape(&lines.join("\n"))
                ));
            }
            (Err(e), _) => {
                xml.push_str(&format!(
                    ">\n      <error message=\"{}\" type=\"{}\"/>\n    </testcase>\n",
                    xml_escape(&describe_error(e)),
                    e.code
                ));
            }
        }
    }
    xml.push_str("  </testsuite>\n</testsuites>\n");
    xml
}

/// Escapes text for XML attributes and content, dropping characters XML
/// 1.0 can't hold.
fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\n' => out.push_str("&#10;"),
            '\t' | '\r' => out.push(' '),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

/// `--trace`'s phase line on stderr:
/// `dns 3 ms · connect 12 ms · tls 25 ms · ttfb 40 ms · download 2 ms · total 82 ms`.
pub(crate) fn print_waterfall(timing: &Timing) {
    let _ = writeln!(anstream::stderr(), "{DIM}{}{DIM:#}", waterfall(timing));
}

fn waterfall(t: &Timing) -> String {
    if !t.has_phases() {
        return format!(
            "no connection phases (only direct sends are traced, and not through a proxy) · total {}",
            format_ms(t.total_ms)
        );
    }
    let phases = [
        ("redirect", t.redirect_ms),
        ("dns", t.dns_ms),
        ("connect", t.connect_ms),
        ("tls", t.tls_ms),
        ("ttfb", t.ttfb_ms),
        ("download", t.download_ms),
        ("total", Some(t.total_ms)),
    ];
    phases
        .iter()
        .filter_map(|(name, ms)| ms.map(|ms| format!("{name} {}", format_ms(ms))))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// A phase: `0.4 ms` under 1 ms, `12 ms`, `1.23 s`.
fn format_ms(ms: f64) -> String {
    if ms < 1.0 {
        format!("{ms:.1} ms")
    } else if ms < 1000.0 {
        format!("{ms:.0} ms")
    } else {
        format!("{:.2} s", ms / 1000.0)
    }
}

/// `123 ms`, `1.23 s`.
pub(crate) fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        #[allow(clippy::cast_precision_loss)] // display only
        let secs = ms as f64 / 1000.0;
        format!("{secs:.2} s")
    }
}

/// `512 B`, `1.2 KB`, `3.4 MB` (powers of 1024).
pub(crate) fn format_size(bytes: u64) -> String {
    #[allow(clippy::cast_precision_loss)] // display only
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", b / 1024.0)
    } else {
        format!("{:.1} MB", b / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waterfall_lists_the_measured_phases() {
        let traced = Timing {
            total_ms: 82.4,
            ttfb_ms: Some(40.2),
            download_ms: Some(2.0),
            dns_ms: Some(0.3),
            connect_ms: Some(12.0),
            tls_ms: Some(25.1),
            redirect_ms: None,
        };
        assert_eq!(
            waterfall(&traced),
            "dns 0.3 ms · connect 12 ms · tls 25 ms · ttfb 40 ms · download 2 ms · total 82 ms"
        );
        let plain = Timing {
            tls_ms: None,
            redirect_ms: Some(1500.0),
            total_ms: 1582.4,
            ..traced
        };
        assert_eq!(
            waterfall(&plain),
            "redirect 1.50 s · dns 0.3 ms · connect 12 ms · ttfb 40 ms · download 2 ms · total 1.58 s"
        );
        let untraced = Timing {
            total_ms: 5.0,
            ..Timing::default()
        };
        assert!(waterfall(&untraced).starts_with("no connection phases"));
    }

    fn index(ids: &[&str]) -> Index {
        let tree: Vec<TreeNode> = ids
            .iter()
            .map(|id| TreeNode::Request {
                id: RequestId::new(*id).unwrap_or_else(|e| panic!("{e}")),
                name: (*id).to_owned(),
                method: Method::new("GET").unwrap_or_else(|e| panic!("{e}")),
            })
            .collect();
        let mut index = Index::new(&tree, &[]);
        index.folders.insert("users".to_owned());
        index
    }

    #[test]
    fn formats_sizes_and_durations() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1229), "1.2 KB");
        assert_eq!(format_size(3 * 1024 * 1024), "3.0 MB");
        assert_eq!(format_duration(123), "123 ms");
        assert_eq!(format_duration(1234), "1.23 s");
    }

    #[test]
    fn parses_vars() {
        assert_eq!(parse_var("a=b=c"), Ok(("a".into(), "b=c".into())));
        assert_eq!(parse_var("a="), Ok(("a".into(), String::new())));
        assert!(parse_var("novalue").is_err());
        assert!(parse_var("=x").is_err());
    }

    #[test]
    fn normalizes_targets() {
        assert_eq!(
            normalize("requests/users/create-user.toml"),
            "users/create-user"
        );
        assert_eq!(normalize("./users/"), "users");
        assert_eq!(normalize("health"), "health");
    }

    #[test]
    fn sorts_and_selects_folders() {
        let index = index(&["users/z", "health", "users/a", "users-old/x"]);
        let ids: Vec<&str> = index.requests.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["health", "users/a", "users/z", "users-old/x"]);
        assert_eq!(index.under("users"), [1, 2]);
        assert_eq!(index.under("").len(), 4);
    }

    #[test]
    fn suggests_close_matches() {
        let index = index(&["users/create-user", "users/list-users", "health"]);
        assert_eq!(
            index.suggestions("users/creat-user")[0],
            "users/create-user"
        );
        assert_eq!(index.suggestions("create-user")[0], "users/create-user");
        assert_eq!(index.suggestions("helth")[0], "health");
        assert!(index.suggestions("zzzzzzzz").is_empty());
    }

    #[test]
    fn filters_and_describes_changes() {
        let request = Ok(Event::RequestChanged {
            workspace_id: "ws".into(),
            id: "health".into(),
        });
        assert_eq!(relevant_change(&request, Some("ws")), Some("health".into()));
        assert_eq!(relevant_change(&request, Some("other")), None);
        assert_eq!(relevant_change(&request, None), Some("health".into()));
        let env = Ok(Event::WorkspaceChanged {
            workspace_id: "ws".into(),
            path: "environments/dev.toml".into(),
        });
        assert_eq!(
            relevant_change(&env, Some("ws")),
            Some("environments/dev.toml".into())
        );
        let response = Ok(Event::ResponseReceived {
            workspace_id: "ws".into(),
            request_id: "health".into(),
            response_id: "r".into(),
        });
        assert_eq!(relevant_change(&response, Some("ws")), None);
        assert!(relevant_change(&Err(Lagged { missed: 3 }), Some("ws")).is_some());

        let names: Vec<String> = ["a", "b", "c", "d", "e"].map(String::from).into();
        assert_eq!(describe_changes(&names[..2]), "a, b");
        assert_eq!(describe_changes(&names), "a, b, c and 2 more");
    }

    #[test]
    fn names_secret_env_vars() {
        assert_eq!(env_name("api-token"), "API_TOKEN");
    }
}
