//! `dispatch browser`: the browser bridge (ARCHITECTURE.md §8c).
//!
//! - `status`, `domains`: what is connected and allowed;
//! - `cookies list|allow|revoke|sync`, `in-page allow|revoke`,
//!   `impersonate allow|revoke`, `agents allow|revoke`: per-domain consent
//!   (`browser.*` actions);
//! - `consents [allow|deny <id>]`: consent changes from the extension's
//!   popup waiting for your confirmation (§8c, "Confirming consent from
//!   the popup"); answering is `approval.respond`, which agents can't call;
//! - `capture ...` ([`super::browser_capture`]);
//! - `session start|stop|list` ([`super::browser_session`]) and the page
//!   commands `navigate`, `snapshot`, `click`, `type`, `screenshot`,
//!   `wait`, `eval` ([`super::browser_page`]): agent browsing over CDP
//!   (§8d), in the daemon. Parked (§14): hidden from help, and the actions
//!   exist only with `agent_browsing = true` in browser.toml;
//! - `page-auth allow|revoke`: borrowing the page's Authorization header
//!   (CDP sessions only, so hidden too);
//! - `install`, `uninstall`, `native-host` ([`super::browser_host`]).
//!
//! Actions run in the daemon when one is running (so the extension hears
//! about consent changes at once), else in this process: consent is a file,
//! but capture and cookie sync need the daemon the extension talks to.

use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::cli::GlobalArgs;
use crate::commands::{
    block_on, browser_capture, browser_host, browser_page, browser_session, code_for, invoke,
    open_daemon_state, stdout_is_tty, to_json,
};
use crate::exit::{Code, Exit};

#[derive(Debug, Args)]
pub struct BrowserArgs {
    #[command(subcommand)]
    pub command: BrowserCommand,
}

#[derive(Debug, Subcommand)]
pub enum BrowserCommand {
    /// Whether the extension is connected, the capture state and the
    /// per-domain settings.
    Status(JsonArgs),
    /// The per-domain settings in browser.toml.
    Domains(JsonArgs),
    /// Cookie sync into the OS keychain, per domain.
    #[command(subcommand)]
    Cookies(CookiesCommand),
    /// In-page requests (`mode = "in_page"`), per domain.
    #[command(name = "in-page", subcommand)]
    InPage(ConsentCommand),
    /// Impersonated requests (`mode = "impersonated"`: a browser's TLS and
    /// HTTP/2 fingerprint), per domain. For your own apps and authorized
    /// testing.
    #[command(subcommand)]
    Impersonate(ConsentCommand),
    /// Whether agents and MCP clients may use the browser on a domain
    /// without asking.
    #[command(subcommand)]
    Agents(ConsentCommand),
    /// Whether in-page requests over a Dispatcher browser session may borrow
    /// the Authorization header the page's own scripts computed (e.g.
    /// Google's SAPISIDHASH), in memory only.
    #[command(name = "page-auth", subcommand, hide = true)]
    PageAuth(ConsentCommand),
    /// Consent changes from the extension's popup waiting for your
    /// confirmation (cookie sync, in-page requests, capture of every site).
    Consents(ConsentsArgs),
    /// Record the requests the browser makes, and save them as requests.
    #[command(subcommand)]
    Capture(browser_capture::CaptureCommand),
    /// Dispatcher-controlled Chrome sessions (their own profiles), for
    /// agent browsing. Uses the daemon, starting it if needed.
    #[command(subcommand, hide = true)]
    Session(browser_session::SessionCommand),
    /// Open a URL in a session's page.
    #[command(hide = true)]
    Navigate(browser_page::NavigateArgs),
    /// Print the page as an accessibility outline with element refs.
    #[command(hide = true)]
    Snapshot(browser_page::SnapshotArgs),
    /// Click an element by its ref (from `snapshot`).
    #[command(hide = true)]
    Click(browser_page::ClickArgs),
    /// Type into a text field by its ref (never into password fields).
    #[command(hide = true)]
    Type(browser_page::TypeArgs),
    /// Save a screenshot of the page and print its path.
    #[command(hide = true)]
    Screenshot(browser_page::ScreenshotArgs),
    /// Wait for text, a CSS selector or a URL.
    #[command(hide = true)]
    Wait(browser_page::WaitArgs),
    /// Evaluate JavaScript in the page and print the value.
    #[command(hide = true)]
    Eval(browser_page::EvalArgs),
    /// Install the native-messaging host for Chrome, Chromium, Brave and
    /// Edge, so the extension can reach Dispatcher.
    Install(browser_host::InstallArgs),
    /// Remove the native-messaging host.
    Uninstall(browser_host::UninstallArgs),
    /// The native-messaging host Chrome starts (not for interactive use).
    #[command(name = "native-host", hide = true)]
    NativeHost(browser_host::NativeHostArgs),
}

#[derive(Debug, Args)]
pub struct JsonArgs {
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ConsentsArgs {
    #[command(subcommand)]
    pub command: Option<ConsentsCommand>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub enum ConsentsCommand {
    /// Apply a pending consent change (only if you asked for it in the
    /// popup).
    Allow {
        /// The consent id (from `dispatch browser consents`).
        id: String,
    },
    /// Refuse a pending consent change.
    Deny {
        /// The consent id (from `dispatch browser consents`).
        id: String,
    },
}

#[derive(Debug, Args)]
pub struct DomainArg {
    /// A domain such as example.com (covers its subdomains); a URL works too.
    pub domain: String,
}

#[derive(Debug, Subcommand)]
pub enum CookiesCommand {
    /// Domains whose cookies are synced (counts only, never values).
    List(JsonArgs),
    /// Sync this domain's cookies into the keychain.
    Allow(DomainArg),
    /// Stop syncing and delete the stored cookies.
    Revoke(DomainArg),
    /// Sync now (one domain, or every allowed one). Needs the daemon.
    Sync(SyncArgs),
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    pub domain: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum ConsentCommand {
    Allow(DomainArg),
    Revoke(DomainArg),
}

pub fn run(global: &GlobalArgs, args: &BrowserArgs) -> anyhow::Result<Code> {
    use BrowserCommand as C;
    match &args.command {
        C::Status(a) => block_on(global, status(global, a.json)),
        C::Domains(a) => block_on(
            global,
            call_print(global, "browser.domains", json!({}), a.json, print_domains),
        ),
        C::Cookies(CookiesCommand::List(a)) => block_on(
            global,
            call_print(
                global,
                "browser.cookies.list",
                json!({}),
                a.json,
                print_cookie_list,
            ),
        ),
        C::Cookies(CookiesCommand::Allow(d)) => consent(global, "browser.cookies.allow", d),
        C::Cookies(CookiesCommand::Revoke(d)) => consent(global, "browser.cookies.revoke", d),
        C::Cookies(CookiesCommand::Sync(a)) => {
            let input = match &a.domain {
                Some(d) => json!({ "domain": d }),
                None => json!({}),
            };
            block_on(
                global,
                call_print(global, "browser.cookies.sync", input, false, print_synced),
            )
        }
        C::InPage(ConsentCommand::Allow(d)) => consent(global, "browser.in_page.allow", d),
        C::InPage(ConsentCommand::Revoke(d)) => consent(global, "browser.in_page.revoke", d),
        C::Impersonate(ConsentCommand::Allow(d)) => consent(global, "browser.impersonate.allow", d),
        C::Impersonate(ConsentCommand::Revoke(d)) => {
            consent(global, "browser.impersonate.revoke", d)
        }
        C::Agents(ConsentCommand::Allow(d)) => consent(global, "browser.agents.allow", d),
        C::Agents(ConsentCommand::Revoke(d)) => consent(global, "browser.agents.revoke", d),
        C::PageAuth(ConsentCommand::Allow(d)) => consent(global, "browser.page_auth.allow", d),
        C::PageAuth(ConsentCommand::Revoke(d)) => consent(global, "browser.page_auth.revoke", d),
        C::Consents(a) => block_on(global, consents(global, a)),
        C::Capture(c) => browser_capture::run(global, c),
        C::Session(c) => browser_session::run(global, c),
        C::Navigate(a) => browser_page::navigate(global, a),
        C::Snapshot(a) => browser_page::snapshot(global, a),
        C::Click(a) => browser_page::click(global, a),
        C::Type(a) => browser_page::type_text(global, a),
        C::Screenshot(a) => browser_page::screenshot(global, a),
        C::Wait(a) => browser_page::wait(global, a),
        C::Eval(a) => browser_page::eval(global, a),
        C::Install(a) => browser_host::install(global, a),
        C::Uninstall(a) => browser_host::uninstall(a),
        C::NativeHost(a) => browser_host::native_host(global, a),
    }
}

/// Invokes `action` and prints its output as JSON or with `human`.
pub(crate) async fn call_print(
    global: &GlobalArgs,
    action: &str,
    input: Value,
    json: bool,
    human: fn(&Value),
) -> anyhow::Result<Code> {
    let output = call(global, action, input).await?;
    if json {
        println!("{}", to_json(&output, stdout_is_tty())?);
    } else {
        human(&output);
    }
    Ok(Code::OK)
}

/// Invokes `action` on the default backend; an action error becomes the
/// matching exit code, with the error's message.
pub(crate) async fn call(global: &GlobalArgs, action: &str, input: Value) -> anyhow::Result<Value> {
    let opened = open_daemon_state(global).await?;
    invoke(&*opened.backend, action, input).await.map_err(|e| {
        let kind = e
            .details
            .as_ref()
            .and_then(|d| d.get("kind"))
            .and_then(Value::as_str);
        let message = if kind == Some("not_connected") && !opened.kind.is_daemon() {
            format!(
                "{}\n(no daemon is running: start it with `dispatch daemon start`)",
                e.message
            )
        } else {
            e.message.clone()
        };
        Exit::new(code_for(e.code), message).into()
    })
}

fn consent(global: &GlobalArgs, action: &str, domain: &DomainArg) -> anyhow::Result<Code> {
    block_on(global, async {
        let output = call(global, action, json!({ "domain": domain.domain })).await?;
        let d = output["domain"].as_str().unwrap_or_default();
        let s = &output["settings"];
        println!("{d}: {}", describe(s));
        if output["deleted"] == true {
            println!("deleted the stored cookies of {d}");
        }
        Ok(Code::OK)
    })
}

/// `dispatch browser consents`: lists them (from `browser.status`), or
/// answers one through `approval.respond` (the id is the approval's).
async fn consents(global: &GlobalArgs, args: &ConsentsArgs) -> anyhow::Result<Code> {
    let (id, decision, word) = match &args.command {
        None => {
            let output = call(global, "browser.status", json!({})).await?;
            let list = output["consents"].as_array().cloned().unwrap_or_default();
            if args.json {
                let out = json!({ "consents": list });
                println!("{}", to_json(&out, stdout_is_tty())?);
            } else {
                print_consents(&list, output["bridge_socket"].is_null());
            }
            return Ok(Code::OK);
        }
        Some(ConsentsCommand::Allow { id }) => (id, "allow_once", "applied"),
        Some(ConsentsCommand::Deny { id }) => (id, "deny", "refused"),
    };
    let output = call(
        global,
        "approval.respond",
        json!({ "approval_id": id, "decision": decision }),
    )
    .await?;
    println!("{word} {id} ({})", output["action"].as_str().unwrap_or("?"));
    Ok(Code::OK)
}

fn print_consents(list: &[Value], embedded: bool) {
    if list.is_empty() {
        if embedded {
            println!(
                "no consent changes here: the extension's popup asks the daemon \
                 (`dispatch daemon start`)"
            );
        } else {
            println!("no consent changes waiting");
        }
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    for c in list {
        let id = c["id"].as_str().unwrap_or("?");
        let state = c["state"].as_str().unwrap_or("?");
        let when = if state == "pending" {
            let secs = c["expires_ms"].as_u64().unwrap_or(0).saturating_sub(now) / 1000;
            format!("pending, expires in {}m{:02}s", secs / 60, secs % 60)
        } else {
            state.to_owned()
        };
        println!("{id}  {}  ({when})", consent_text(c));
    }
    if list.iter().any(|c| c["state"] == "pending") {
        println!(
            "confirm with `dispatch browser consents allow <id>` (or in the Dispatcher app) \
             only if you asked for it in the popup; `deny <id>` refuses"
        );
    }
}

/// `turn on cookie sync for bank.example`.
fn consent_text(consent: &Value) -> String {
    let domain = consent["domain"].as_str().unwrap_or("?");
    match consent["kind"].as_str().unwrap_or("") {
        "cookies" => format!("turn on cookie sync for {domain}"),
        "in_page" => format!("allow in-page requests on {domain}"),
        "impersonate" => format!("allow impersonated requests to {domain}"),
        "agents" => format!("let agents use the browser on {domain} without asking"),
        "page_auth" => format!("let in-page requests on {domain} borrow page auth"),
        "capture" => {
            let domains: Vec<&str> = consent["domains"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if domains.is_empty() {
                "capture every site".to_owned()
            } else {
                format!("capture {}", domains.join(", "))
            }
        }
        other => other.to_owned(),
    }
}

/// `cookie sync, in-page requests, ...` or `nothing allowed`.
fn describe(settings: &Value) -> String {
    let mut parts = Vec::new();
    if settings["cookies"] == true {
        parts.push("cookie sync");
    }
    if settings["in_page"] == true {
        parts.push("in-page requests");
    }
    if settings["impersonate"] == true {
        parts.push("impersonated requests");
    }
    if settings["agents"] == "allow" {
        parts.push("agents without approval");
    }
    if settings["page_auth"] == true {
        parts.push("page auth borrowing");
    }
    if parts.is_empty() {
        "nothing allowed".into()
    } else {
        parts.join(", ")
    }
}

async fn status(global: &GlobalArgs, json: bool) -> anyhow::Result<Code> {
    let output = call(global, "browser.status", json!({})).await?;
    if json {
        println!("{}", to_json(&output, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    let peers = output["peers"].as_array().cloned().unwrap_or_default();
    if peers.is_empty() {
        println!("extension  not connected");
    } else {
        for p in &peers {
            println!(
                "extension  connected: {} {} (native host {})",
                p["extension_id"].as_str().unwrap_or("?"),
                p["version"].as_str().unwrap_or("?"),
                p["native_host_version"].as_str().unwrap_or("?"),
            );
        }
    }
    match output["bridge_socket"].as_str() {
        Some(socket) => println!("bridge     {socket}"),
        None => println!("bridge     not served (the daemon serves it)"),
    }
    let capture = &output["capture"];
    if capture["active"] == true {
        let domains: Vec<&str> = capture["domains"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let filter = if domains.is_empty() {
            "every site".to_owned()
        } else {
            domains.join(", ")
        };
        println!("capture    on ({filter}), {} captured", capture["count"]);
    } else {
        println!("capture    off, {} captured", capture["count"]);
    }
    // Agent browsing is parked (ARCHITECTURE.md §14): only mention sessions
    // when some run.
    if let n @ 1.. = output["sessions"].as_u64().unwrap_or(0) {
        println!("sessions   {n} running (`dispatch browser session list`)");
    }
    print_domains(&output);
    let waiting = output["consents"]
        .as_array()
        .map_or(0, |a| a.iter().filter(|c| c["state"] == "pending").count());
    if waiting > 0 {
        println!(
            "consents   {waiting} from the popup waiting for your confirmation \
             (`dispatch browser consents`)"
        );
    }
    if let Some(hint) = output["hint"].as_str() {
        eprintln!("hint: {hint}");
    }
    Ok(Code::OK)
}

fn print_domains(output: &Value) {
    let domains = output["domains"].as_array().cloned().unwrap_or_default();
    if domains.is_empty() {
        println!(
            "domains    none allowed (`dispatch browser cookies|in-page|impersonate allow <domain>`)"
        );
        return;
    }
    for (i, d) in domains.iter().enumerate() {
        let label = if i == 0 { "domains" } else { "" };
        println!(
            "{label:<10} {}: {}",
            d["domain"].as_str().unwrap_or("?"),
            describe(d)
        );
    }
}

fn print_cookie_list(output: &Value) {
    let domains = output["domains"].as_array().cloned().unwrap_or_default();
    if domains.is_empty() {
        println!("no domain allows cookie sync");
        return;
    }
    for d in domains {
        let synced = match d["synced"].as_object() {
            Some(s) => format!(
                "{} cookies synced",
                s.get("count").cloned().unwrap_or_default()
            ),
            None => "not synced since the daemon started".into(),
        };
        println!("{}  {synced}", d["domain"].as_str().unwrap_or("?"));
    }
}

fn print_synced(output: &Value) {
    for d in output["domains"].as_array().cloned().unwrap_or_default() {
        println!(
            "{}: {} cookies stored in the keychain",
            d["domain"].as_str().unwrap_or("?"),
            d["count"]
        );
    }
}
