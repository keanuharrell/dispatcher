//! `dispatch browser capture start|stop|list|groups|save|clear`: record the
//! requests the browser makes and turn them into workspace requests
//! (`browser.capture.*`, `browser.captures`). Needs the daemon.
//!
//! `save` without a capture id saves groups (`browser.capture.import`):
//! picked interactively on a terminal (`--pick`), or `--all` / `--match`.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::cli::GlobalArgs;
use crate::commands::browser::{call, call_print};
use crate::commands::{
    block_on, invoke, open_daemon_state, open_workspace, stdout_is_tty, to_json, workspace_root,
};
use crate::exit::{Code, Exit};

#[derive(Debug, Subcommand)]
pub enum CaptureCommand {
    /// Start recording (XHR and fetch requests).
    Start(StartArgs),
    /// Stop recording; captures are kept.
    Stop,
    /// List captures: status, method, host and path (credentials are masked;
    /// `--json` has full URLs, headers and bodies).
    List(ListArgs),
    /// The captured endpoints: one line per method and path template (ids
    /// collapsed into {id}), with counts; noise (preflights, beacons, static
    /// assets, analytics) left out.
    Groups(GroupsArgs),
    /// Save captured endpoints as workspace requests: pick them on a
    /// terminal, or `--all` / `--match GLOB`; or one capture by id.
    /// Credential-safe: {{base_url}} per environment, credentials as
    /// declared secrets, the browser session instead of copied cookies.
    Save(SaveArgs),
    /// Forget every capture.
    Clear,
}

#[derive(Debug, Args)]
pub struct StartArgs {
    /// Only this domain and its subdomains (repeatable); default every site.
    #[arg(long = "domain", value_name = "DOMAIN")]
    pub domains: Vec<String>,
    /// How many captures to keep (default 500).
    #[arg(long)]
    pub max: Option<usize>,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// At most this many (the newest).
    #[arg(long, default_value_t = 50)]
    pub limit: usize,
    /// Only this domain and its subdomains.
    #[arg(long)]
    pub domain: Option<String>,
    /// Print JSON (with headers and bodies).
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct GroupsArgs {
    /// Only this site and its subdomains.
    #[arg(long)]
    pub site: Option<String>,
    /// Also list noise (preflights, beacons, static assets, analytics).
    #[arg(long)]
    pub include_noise: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// `--cookies`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CookiesArg {
    /// The browser session when the capture sent cookies or the site has
    /// cookie sync on.
    Auto,
    /// Always send with the browser session (`cookies = "browser"`).
    Browser,
    /// Never.
    None,
}

impl CookiesArg {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Browser => "browser",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Args)]
pub struct SaveArgs {
    /// One capture id from `capture list` (e.g. c12). Without it, endpoints
    /// from `capture groups` are saved.
    pub id: Option<String>,
    /// Choose the endpoints from a numbered list (the default on a terminal).
    #[arg(long, conflicts_with_all = ["id", "all", "matching"])]
    pub pick: bool,
    /// Save every endpoint.
    #[arg(long, conflicts_with_all = ["id", "matching"])]
    pub all: bool,
    /// Save the endpoints matching a glob, tried on "METHOD /path" and the
    /// path: "GET /api/*", "*users*".
    #[arg(long = "match", value_name = "GLOB", conflicts_with = "id")]
    pub matching: Option<String>,
    /// Only endpoints of this site; its origin becomes {{base_url}}.
    #[arg(long)]
    pub site: Option<String>,
    /// Also consider noise (preflights, beacons, static assets, analytics).
    #[arg(long)]
    pub include_noise: bool,
    /// The environment holding {{base_url}} (default: the one for the
    /// site's origin, found or created).
    #[arg(long = "env", value_name = "ENV")]
    pub environment: Option<String>,
    /// Whether the saved requests send your browser session.
    #[arg(long, value_enum, default_value_t = CookiesArg::Auto)]
    pub cookies: CookiesArg,
    /// Folder under requests/ (default: the site's host; the top level for
    /// one capture).
    #[arg(long)]
    pub folder: Option<String>,
    /// Display name, for one capture (default "<METHOD> <path>").
    #[arg(long, requires = "id")]
    pub name: Option<String>,
    /// Show what would be saved without writing anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
    /// The workspace (default: the one around the current directory).
    #[arg(long, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
}

pub fn run(global: &GlobalArgs, command: &CaptureCommand) -> anyhow::Result<Code> {
    match command {
        CaptureCommand::Start(a) => {
            let mut input = json!({ "domains": a.domains });
            if let Some(max) = a.max {
                input["max"] = json!(max);
            }
            block_on(
                global,
                call_print(global, "browser.capture.start", input, false, print_state),
            )
        }
        CaptureCommand::Stop => block_on(
            global,
            call_print(
                global,
                "browser.capture.stop",
                json!({}),
                false,
                print_state,
            ),
        ),
        CaptureCommand::Clear => block_on(global, async {
            let out = call(global, "browser.capture.clear", json!({})).await?;
            println!("cleared {} captures", out["cleared"]);
            Ok(Code::OK)
        }),
        CaptureCommand::List(a) => block_on(global, async {
            let mut input = json!({ "limit": a.limit.clamp(1, 500) });
            if let Some(d) = &a.domain {
                input["domain"] = json!(d);
            }
            let out = call(global, "browser.captures", input).await?;
            if a.json {
                println!("{}", to_json(&out, stdout_is_tty())?);
            } else {
                print_list(&out);
            }
            Ok(Code::OK)
        }),
        CaptureCommand::Groups(a) => block_on(global, async {
            let mut input = json!({ "include_noise": a.include_noise });
            if let Some(site) = &a.site {
                input["site"] = json!(site);
            }
            let out = call(global, "browser.capture.groups", input).await?;
            if a.json {
                println!("{}", to_json(&out, stdout_is_tty())?);
            } else {
                print_groups(&out);
            }
            Ok(Code::OK)
        }),
        CaptureCommand::Save(a) => block_on(global, save(global, a)),
    }
}

/// What `save` saves.
#[derive(Debug, PartialEq, Eq)]
enum Selection {
    One(String),
    Groups,
    Pick,
}

fn selection(args: &SaveArgs, terminal: bool) -> Result<Selection, Exit> {
    if let Some(id) = &args.id {
        return Ok(Selection::One(id.clone()));
    }
    if args.all || args.matching.is_some() {
        return Ok(Selection::Groups);
    }
    if args.pick && !terminal {
        return Err(Exit::usage(
            "--pick needs a terminal; use --all or --match GLOB (see `dispatch browser capture groups`)",
        ));
    }
    if args.pick || (terminal && !args.json) {
        return Ok(Selection::Pick);
    }
    Err(Exit::usage(
        "say what to save: --all, --match GLOB, a capture id, or --pick on a terminal \
         (list them with `dispatch browser capture groups`)",
    ))
}

async fn save(global: &GlobalArgs, args: &SaveArgs) -> anyhow::Result<Code> {
    use std::io::IsTerminal;
    let terminal = std::io::stdin().is_terminal() && stdout_is_tty();
    let selection = selection(args, terminal)?;
    let cwd = std::env::current_dir()?;
    let root = workspace_root(args.workspace.as_deref(), &cwd)?;
    let opened = open_daemon_state(global).await?;
    open_workspace(&*opened.backend, &root).await?;
    let fail = |e: dispatcher_core::action::ActionError| {
        Exit::new(crate::commands::code_for(e.code), e.message)
    };
    let mut input = json!({ "workspace": root, "cookies": args.cookies.as_str() });
    if let Some(folder) = &args.folder {
        input["folder"] = json!(folder);
    }
    if let Some(env) = &args.environment {
        input["environment"] = json!(env);
    }
    if let Selection::One(id) = &selection {
        input["capture_id"] = json!(id);
        if let Some(name) = &args.name {
            input["name"] = json!(name);
        }
        let out = invoke(&*opened.backend, "browser.capture.save", input)
            .await
            .map_err(fail)?;
        if args.json {
            println!("{}", to_json(&out, stdout_is_tty())?);
            return Ok(Code::OK);
        }
        println!(
            "saved {id} as {} ({} {})",
            out["id"].as_str().unwrap_or("?"),
            out["request"]["method"].as_str().unwrap_or("?"),
            out["request"]["url"].as_str().unwrap_or("?"),
        );
        if let Some(coding) = out["body_decoded_from"].as_str() {
            println!("the body was sent {coding}-compressed; it was saved decoded");
        }
        print_after_save(&out);
        return Ok(Code::OK);
    }

    if let Some(site) = &args.site {
        input["site"] = json!(site);
    }
    input["include_noise"] = json!(args.include_noise);
    input["dry_run"] = json!(args.dry_run);
    if let Some(glob) = &args.matching {
        input["match"] = json!(glob);
    }
    if selection == Selection::Pick {
        let mut query = json!({ "include_noise": args.include_noise });
        if let Some(site) = &args.site {
            query["site"] = json!(site);
        }
        let groups = invoke(&*opened.backend, "browser.capture.groups", query)
            .await
            .map_err(fail)?;
        let list = groups["groups"].as_array().cloned().unwrap_or_default();
        if list.is_empty() {
            print_groups(&groups);
            return Ok(Code::FAILED);
        }
        print_groups(&groups);
        eprint!("save which? (e.g. 1,3-5; Enter for all, q to cancel): ");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let Some(picked) = parse_picks(&line, list.len()).map_err(Exit::usage)? else {
            println!("nothing saved");
            return Ok(Code::OK);
        };
        input["groups"] = json!(
            picked
                .iter()
                .filter_map(|i| list[*i]["key"].as_str())
                .collect::<Vec<_>>()
        );
    }
    let out = invoke(&*opened.backend, "browser.capture.import", input)
        .await
        .map_err(fail)?;
    if args.json {
        println!("{}", to_json(&out, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    print_import(&out);
    Ok(Code::OK)
}

/// `1,3-5` → indices 0, 2, 3, 4 (of `n`); empty or `a`/`all` → every one;
/// `q` → `None`.
fn parse_picks(line: &str, n: usize) -> Result<Option<Vec<usize>>, String> {
    let line = line.trim();
    match line.to_ascii_lowercase().as_str() {
        "q" | "quit" | "n" | "no" => return Ok(None),
        "" | "a" | "all" | "*" => return Ok(Some((0..n).collect())),
        _ => {}
    }
    let mut out = Vec::new();
    for part in line.split([',', ' ']).filter(|p| !p.is_empty()) {
        let number = |s: &str| -> Result<usize, String> {
            match s.trim().parse::<usize>() {
                Ok(i) if (1..=n).contains(&i) => Ok(i - 1),
                _ => Err(format!("{s:?} is not a number from 1 to {n}")),
            }
        };
        let (from, to) = match part.split_once('-') {
            Some((a, b)) => (number(a)?, number(b)?),
            None => {
                let i = number(part)?;
                (i, i)
            }
        };
        for i in from.min(to)..=from.max(to) {
            if !out.contains(&i) {
                out.push(i);
            }
        }
    }
    Ok(Some(out))
}

fn print_groups(out: &Value) {
    let groups = out["groups"].as_array().cloned().unwrap_or_default();
    if groups.is_empty() {
        let state = if out["active"] == true { "on" } else { "off" };
        println!(
            "nothing captured to save (capture is {state}): click \"Capture this site\" in the \
             extension popup, or `dispatch browser capture start --domain SITE`, then use the site"
        );
    }
    let width = groups
        .iter()
        .map(|g| g["method"].as_str().unwrap_or("").len())
        .max()
        .unwrap_or(0);
    for (i, g) in groups.iter().enumerate() {
        let statuses: Vec<String> = g["statuses"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .map(|s| s.to_string())
            .collect();
        println!(
            "{:>3}  {:<width$}  {}{}  ×{}  {}",
            i + 1,
            g["method"].as_str().unwrap_or("?"),
            g["host"].as_str().unwrap_or("?"),
            g["path"].as_str().unwrap_or("?"),
            g["count"],
            if statuses.is_empty() {
                "-".to_owned()
            } else {
                statuses.join(",")
            },
        );
    }
    if let Some(noise) = out["noise"].as_object().filter(|n| !n.is_empty()) {
        let parts: Vec<String> = noise.iter().map(|(k, v)| format!("{v} {k}")).collect();
        println!(
            "left out as noise: {} (--include-noise to list them)",
            parts.join(", ")
        );
    }
}

fn print_after_save(out: &Value) {
    if let Some(env) = out["environment"].as_object() {
        let name = env.get("name").and_then(Value::as_str).unwrap_or("?");
        let base = env.get("base_url").and_then(Value::as_str).unwrap_or("?");
        let created = if env.get("created") == Some(&json!(true)) {
            " (created)"
        } else {
            ""
        };
        println!("environment {name}{created}: base_url = {base}");
    }
    for warning in out["warnings"].as_array().into_iter().flatten() {
        if let Some(warning) = warning.as_str() {
            eprintln!("warning: {warning}");
        }
    }
    for hint in out["hints"].as_array().into_iter().flatten() {
        if let Some(hint) = hint.as_str() {
            println!("note: {hint}");
        }
    }
}

fn print_import(out: &Value) {
    let dry = out["dry_run"] == true;
    let saved = out["saved"].as_array().cloned().unwrap_or_default();
    for s in &saved {
        let session = if s["browser_cookies"] == true {
            "  (browser session)"
        } else {
            ""
        };
        println!(
            "{} {}  {} {}{session}",
            if dry { "would save" } else { "saved" },
            s["id"]
                .as_str()
                .unwrap_or(s["name"].as_str().unwrap_or("?")),
            s["method"].as_str().unwrap_or("?"),
            s["url"].as_str().unwrap_or("?"),
        );
        for warning in s["warnings"].as_array().into_iter().flatten() {
            if let Some(warning) = warning.as_str() {
                eprintln!("  warning: {warning}");
            }
        }
    }
    for s in out["skipped"].as_array().into_iter().flatten() {
        println!(
            "skipped {}: {}",
            s["key"].as_str().unwrap_or("?"),
            s["reason"].as_str().unwrap_or("?")
        );
    }
    if saved.is_empty() {
        println!("nothing new to save");
    }
    print_after_save(out);
}

fn print_state(out: &Value) {
    let filter: Vec<&str> = out["domains"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let filter = if filter.is_empty() {
        "every site".to_owned()
    } else {
        filter.join(", ")
    };
    if out["active"] == true {
        println!("capturing {filter} in {} browser profile(s)", out["peers"]);
        println!(
            "list with `dispatch browser capture list`, stop with `dispatch browser capture stop`"
        );
    } else {
        println!("capture stopped; {} captured", out["count"]);
    }
}

fn print_list(out: &Value) {
    let captures = out["captures"].as_array().cloned().unwrap_or_default();
    if captures.is_empty() {
        let state = if out["active"] == true { "on" } else { "off" };
        println!("no captures (capture is {state})");
        return;
    }
    let width = stdout_is_tty().then(terminal_width);
    for c in &captures {
        println!("{}", list_line(c, width));
    }
    let total = out["total"].as_u64().unwrap_or(0);
    if total as usize > captures.len() {
        println!("({} of {total}; --limit for more)", captures.len());
    }
    println!(
        "save them with `dispatch browser capture save` (endpoints, deduplicated) or `save <id>`"
    );
}

/// The terminal's width: its size, else `$COLUMNS`, else 100.
fn terminal_width() -> usize {
    terminal_size::terminal_size()
        .map(|(w, _)| usize::from(w.0))
        .or_else(|| std::env::var("COLUMNS").ok()?.parse().ok())
        .filter(|w| *w > 0)
        .unwrap_or(100)
}

/// `https://host:8080/a/b?q=1#x` as `host:8080/a/b?…`: the query (often
/// long analytics parameters) and fragment are elided.
fn short_url(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let mut out = rest[..end].to_owned();
    if rest[end..].starts_with('?') && rest.len() > end + 1 {
        out.push_str("?…");
    }
    out
}

/// One line of `capture list`, cut to `width` characters when given.
fn list_line(c: &Value, width: Option<usize>) -> String {
    let status = match (c["status"].as_u64(), c["error"].as_str()) {
        (Some(s), _) => s.to_string(),
        (None, Some(_)) => "ERR".into(),
        (None, None) => "-".into(),
    };
    let line = format!(
        "{:<6} {:<3} {:<6} {}",
        c["id"].as_str().unwrap_or("?"),
        status,
        c["method"].as_str().unwrap_or("?"),
        short_url(c["url"].as_str().unwrap_or("?")),
    );
    match width {
        Some(w) if line.chars().count() > w => {
            let mut cut: String = line.chars().take(w.saturating_sub(1)).collect();
            cut.push('…');
            cut
        }
        _ => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_parse_ranges_lists_and_shortcuts() {
        assert_eq!(parse_picks("1,3-5", 6).unwrap(), Some(vec![0, 2, 3, 4]));
        assert_eq!(parse_picks(" 2 1 2 ", 3).unwrap(), Some(vec![1, 0]));
        assert_eq!(parse_picks("3-2", 3).unwrap(), Some(vec![1, 2]));
        assert_eq!(parse_picks("\n", 2).unwrap(), Some(vec![0, 1]));
        assert_eq!(parse_picks("all", 2).unwrap(), Some(vec![0, 1]));
        assert_eq!(parse_picks("q", 2).unwrap(), None);
        assert!(parse_picks("7", 3).is_err());
        assert!(parse_picks("x", 3).is_err());
    }

    fn save_args(argv: &[&str]) -> SaveArgs {
        #[derive(clap::Parser)]
        struct T {
            #[command(flatten)]
            save: SaveArgs,
        }
        let mut full = vec!["t"];
        full.extend_from_slice(argv);
        <T as clap::Parser>::try_parse_from(full).unwrap().save
    }

    #[test]
    fn save_picks_on_a_terminal_and_needs_a_choice_otherwise() {
        assert_eq!(selection(&save_args(&[]), true).unwrap(), Selection::Pick);
        assert_eq!(
            selection(&save_args(&["--all"]), false).unwrap(),
            Selection::Groups
        );
        assert_eq!(
            selection(&save_args(&["--match", "GET /api/*"]), false).unwrap(),
            Selection::Groups
        );
        assert_eq!(
            selection(&save_args(&["c3"]), false).unwrap(),
            Selection::One("c3".into())
        );
        let err = selection(&save_args(&[]), false).unwrap_err();
        assert_eq!(err.code, Code::USAGE);
        assert!(err.message.contains("--all"), "{}", err.message);
        assert_eq!(
            selection(&save_args(&["--pick"]), false).unwrap_err().code,
            Code::USAGE
        );
        // --json without a choice doesn't open a picker.
        assert!(selection(&save_args(&["--json"]), true).is_err());
    }

    #[test]
    fn urls_are_shortened_to_host_and_path() {
        assert_eq!(
            short_url("https://www.youtube.com/youtubei/v1/next?prettyPrint=false"),
            "www.youtube.com/youtubei/v1/next?…"
        );
        assert_eq!(
            short_url("https://api.example.com:8443/v1/users"),
            "api.example.com:8443/v1/users"
        );
        assert_eq!(short_url("https://example.com/a?"), "example.com/a");
        assert_eq!(short_url("https://example.com/a#frag"), "example.com/a");
        assert_eq!(short_url("https://example.com"), "example.com");
    }

    #[test]
    fn list_lines_elide_queries_and_fit_the_terminal() {
        let c = json!({
            "id": "c11",
            "method": "POST",
            "status": 204,
            "url": format!("https://play.google.com/log?format=json&{}", "x=1&".repeat(500)),
        });
        assert_eq!(
            list_line(&c, None),
            "c11    204 POST   play.google.com/log?…"
        );
        let cut = list_line(&c, Some(24));
        assert_eq!(cut.chars().count(), 24);
        assert_eq!(cut, "c11    204 POST   play.…");

        let failed = json!({"id": "c2", "method": "GET", "error": "net::ERR_FAILED",
                            "url": "https://example.com/x"});
        assert_eq!(
            list_line(&failed, Some(80)),
            "c2     ERR GET    example.com/x"
        );
    }
}
