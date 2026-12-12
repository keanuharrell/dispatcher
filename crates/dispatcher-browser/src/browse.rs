//! The agent browsing actions (ARCHITECTURE.md §8d, "Actions"):
//! `browser.session.*`, `browser.navigate`, `browser.snapshot`,
//! `browser.click`, `browser.type`, `browser.screenshot`,
//! `browser.wait_for` and `browser.eval`.
//!
//! The approval rules live in [`crate::BrowserPolicy`]; handlers re-check
//! the page's host for agents, since the page can navigate between the
//! policy check and the action.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use dispatcher_core::action::{Action, ActionContext, ActionError, Caller, SideEffect};
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bridge::BrowserBridge;
use crate::cdp::session::{
    CdpSession, MAX_INLINE_SCREENSHOT, MAX_TYPE_CHARS, PageState, SessionInfo, WaitCondition,
    WaitUntil, check_url, host_of,
};
use crate::cdp::snapshot::{DEFAULT_MAX_CHARS, MAX_MAX_CHARS};

fn bridge(cx: &ActionContext) -> Result<Arc<BrowserBridge>, ActionError> {
    Ok(Arc::clone(&*cx.service::<Arc<BrowserBridge>>()?))
}

fn session(cx: &ActionContext, selector: Option<&str>) -> Result<Arc<CdpSession>, ActionError> {
    bridge(cx)?.cdp().get(selector)
}

fn is_agent(caller: &Caller) -> bool {
    matches!(caller, Caller::Agent { .. } | Caller::Mcp { .. })
}

/// After a read: the page may have moved to a host the agent isn't
/// approved for while it was being read.
fn post_check(s: &CdpSession, caller: &Caller, url: &str) -> Result<(), ActionError> {
    if !is_agent(caller) {
        return Ok(());
    }
    match host_of(url) {
        Some(host) if !s.agents_may_use(&host) => s.check_access(caller),
        _ => Ok(()),
    }
}

/// Only a session selector.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionInput {
    /// The browser session, e.g. "s1"; optional when exactly one runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

// --- browser.session.start / stop / list ----------------------------------

/// Input of `browser.session.start`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StartSessionInput {
    /// The browser profile (its own cookies and logins, kept between
    /// sessions): 1-32 of a-z, 0-9, '-', '_'. Default "default".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Run without a window. Default false: the user sees what happens and
    /// can log in themselves.
    #[serde(default)]
    pub headless: bool,
}

/// Output of `browser.session.start`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StartSessionOutput {
    #[serde(flatten)]
    pub info: SessionInfo,
    /// What to do next.
    pub hint: String,
}

/// `browser.session.start`.
#[derive(Debug, Clone, Copy, Default)]
pub struct StartSession;

impl Action for StartSession {
    const ID: &'static str = "browser.session.start";
    const TITLE: &'static str = "Browser: Start a Browser Session";
    const DESCRIPTION: &'static str = "Launch a Dispatcher-controlled Chrome with its own profile (not the user's everyday browser; it starts logged out unless the user logged in to that profile before). Returns the session id for browser.navigate, browser.snapshot, browser.click, browser.type, browser.screenshot, browser.wait_for. One session per profile.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = StartSessionInput;
    type Output = StartSessionOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: StartSessionInput,
    ) -> BoxFuture<'static, Result<StartSessionOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            let profile = input.profile.as_deref().unwrap_or("default");
            let session = bridge.cdp().start(profile, input.headless).await?;
            Ok(StartSessionOutput {
                hint: format!(
                    "open a page with browser.navigate {{\"session\": \"{}\", \"url\": \"https://…\"}}, then read it with browser.snapshot",
                    session.id()
                ),
                info: session.info(),
            })
        }
        .boxed()
    }
}

/// Output of `browser.session.stop`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StopSessionOutput {
    pub session: String,
    pub stopped: bool,
}

/// `browser.session.stop`.
#[derive(Debug, Clone, Copy, Default)]
pub struct StopSession;

impl Action for StopSession {
    const ID: &'static str = "browser.session.stop";
    const TITLE: &'static str = "Browser: Stop a Browser Session";
    const DESCRIPTION: &'static str = "Close a Dispatcher-controlled browser. Its profile (cookies, logins) is kept for the next session.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = SessionInput;
    type Output = StopSessionOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: SessionInput,
    ) -> BoxFuture<'static, Result<StopSessionOutput, ActionError>> {
        async move {
            let id = bridge(&cx)?.cdp().stop(input.session.as_deref()).await?;
            Ok(StopSessionOutput {
                session: id,
                stopped: true,
            })
        }
        .boxed()
    }
}

/// Output of `browser.session.list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListSessionsOutput {
    /// Oldest first.
    pub sessions: Vec<SessionInfo>,
    /// Where profiles and screenshots live.
    pub data_dir: Option<String>,
}

/// `browser.session.list`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListSessions;

impl Action for ListSessions {
    const ID: &'static str = "browser.session.list";
    const TITLE: &'static str = "Browser: Browser Sessions";
    const DESCRIPTION: &'static str = "The running Dispatcher-controlled browsers: session id, profile, current URL and title, and the hosts agents were approved for.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = crate::actions::Empty;
    type Output = ListSessionsOutput;

    fn run(
        &self,
        cx: ActionContext,
        _: crate::actions::Empty,
    ) -> BoxFuture<'static, Result<ListSessionsOutput, ActionError>> {
        async move {
            let bridge = bridge(&cx)?;
            Ok(ListSessionsOutput {
                sessions: bridge.cdp().list().iter().map(|s| s.info()).collect(),
                data_dir: bridge.cdp().data_dir().map(|d| d.display().to_string()),
            })
        }
        .boxed()
    }
}

// --- browser.navigate -----------------------------------------------------

/// Input of `browser.navigate`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NavigateInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// An http(s) URL (or about:blank).
    #[schemars(length(min = 1))]
    pub url: String,
    /// When to return: "load" (default), "domcontentloaded" or "none".
    #[serde(default)]
    pub wait: WaitUntil,
    /// How long to wait, default 30000, at most 120000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 120_000))]
    pub timeout_ms: Option<u64>,
}

/// Output of `browser.navigate`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NavigateOutput {
    #[serde(flatten)]
    pub page: PageState,
    /// The document's HTTP status, when seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Whether the page finished loading before the timeout.
    pub loaded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// `browser.navigate`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Navigate;

impl Action for Navigate {
    const ID: &'static str = "browser.navigate";
    const TITLE: &'static str = "Browser: Open a URL";
    const DESCRIPTION: &'static str = "Open an http(s) URL in a Dispatcher browser session's page and wait for it to load. For agents, each new host needs the user's approval once per session (unless the user allowed agents on that domain); after that, browser.snapshot/click/type work on pages of that host. Returns the final URL (after redirects), title and HTTP status. Next: browser.snapshot.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    type Input = NavigateInput;
    type Output = NavigateOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: NavigateInput,
    ) -> BoxFuture<'static, Result<NavigateOutput, ActionError>> {
        async move {
            let url = check_url(&input.url)?;
            let s = session(&cx, input.session.as_deref())?;
            // The policy let this caller open the host (asked, granted, or
            // `agents = "allow"`): remember it for the session.
            if is_agent(cx.caller())
                && let Some(host) = url.host_str()
            {
                s.approve_host(&host.to_ascii_lowercase());
            }
            let timeout = Duration::from_millis(input.timeout_ms.unwrap_or(30_000).min(120_000));
            let nav = s.navigate(&url, input.wait, timeout).await?;
            let mut hint = None;
            if is_agent(cx.caller())
                && let Some(host) = host_of(&nav.page.url)
                && !s.agents_may_use(&host)
            {
                hint = Some(format!(
                    "the page redirected to {host}, which needs the user's approval: call \
                     browser.navigate with {} to ask",
                    nav.page.url
                ));
            } else if !nav.loaded {
                hint = Some(
                    "the page had not finished loading; browser.wait_for can wait for content"
                        .into(),
                );
            }
            Ok(NavigateOutput {
                page: nav.page,
                status: nav.status,
                loaded: nav.loaded,
                hint,
            })
        }
        .boxed()
    }
}

// --- browser.snapshot -----------------------------------------------------

/// Input of `browser.snapshot`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Longest snapshot in characters, default 12000, at most 100000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 100, max = 100_000))]
    pub max_chars: Option<usize>,
}

/// Output of `browser.snapshot`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SnapshotOutput {
    #[serde(flatten)]
    pub page: PageState,
    /// The page as an outline: `- role "name" [ref=e42]`, one line per
    /// element, indented by nesting.
    pub snapshot: String,
    /// How many elements have a ref (for browser.click / browser.type).
    pub refs: usize,
    /// Whether the outline was cut at max_chars.
    pub truncated: bool,
}

/// `browser.snapshot`.
#[derive(Debug, Clone, Copy, Default)]
pub struct TakeSnapshot;

impl Action for TakeSnapshot {
    const ID: &'static str = "browser.snapshot";
    const TITLE: &'static str = "Browser: Page Snapshot";
    const DESCRIPTION: &'static str = "Read the page of a Dispatcher browser session as an accessibility outline, sized for an LLM: headings, text, links, buttons and form fields, one per line, e.g. `- link \"Sign in\" [ref=e42]`. Pass a ref to browser.click or browser.type. Refs stay valid until the page changes; take a new snapshot after navigating. Password fields never show their value.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = SnapshotInput;
    type Output = SnapshotOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: SnapshotInput,
    ) -> BoxFuture<'static, Result<SnapshotOutput, ActionError>> {
        async move {
            let s = session(&cx, input.session.as_deref())?;
            s.check_access(cx.caller())?;
            let max = input
                .max_chars
                .unwrap_or(DEFAULT_MAX_CHARS)
                .clamp(100, MAX_MAX_CHARS);
            let (page, snap) = s.snapshot(max).await?;
            post_check(&s, cx.caller(), &page.url)?;
            Ok(SnapshotOutput {
                page,
                snapshot: snap.text,
                refs: snap.refs,
                truncated: snap.truncated,
            })
        }
        .boxed()
    }
}

// --- browser.click / browser.type -----------------------------------------

/// Input of `browser.click`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClickInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// An element ref from browser.snapshot, e.g. "e42".
    #[serde(rename = "ref")]
    #[schemars(length(min = 2))]
    pub element: String,
}

/// Output of `browser.click` and `browser.type`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InteractOutput {
    #[serde(flatten)]
    pub page: PageState,
    /// Whether the page navigated (take a new snapshot: old refs are gone).
    pub navigated: bool,
}

/// `browser.click`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Click;

impl Action for Click {
    const ID: &'static str = "browser.click";
    const TITLE: &'static str = "Browser: Click";
    const DESCRIPTION: &'static str = "Click an element of the page by its ref from browser.snapshot (a real mouse click at its centre). Waits for a navigation it starts. Returns the URL and title afterwards and whether the page navigated.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    type Input = ClickInput;
    type Output = InteractOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ClickInput,
    ) -> BoxFuture<'static, Result<InteractOutput, ActionError>> {
        async move {
            let s = session(&cx, input.session.as_deref())?;
            s.check_access(cx.caller())?;
            let (page, navigated) = s.click(&input.element).await?;
            Ok(InteractOutput { page, navigated })
        }
        .boxed()
    }
}

/// Input of `browser.type`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TypeInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// A text field's ref from browser.snapshot, e.g. "e57".
    #[serde(rename = "ref")]
    #[schemars(length(min = 2))]
    pub element: String,
    /// The text to type (at most 10000 characters).
    #[schemars(length(max = 10_000))]
    pub text: String,
    /// Empty the field first. Default false.
    #[serde(default)]
    pub clear: bool,
    /// Press Enter afterwards (submits most forms). Default false.
    #[serde(default)]
    pub submit: bool,
}

/// `browser.type`.
#[derive(Debug, Clone, Copy, Default)]
pub struct TypeText;

impl Action for TypeText {
    const ID: &'static str = "browser.type";
    const TITLE: &'static str = "Browser: Type Text";
    const DESCRIPTION: &'static str = "Type text into a text field by its ref from browser.snapshot; `clear` empties it first, `submit` presses Enter. Refused for password, one-time-code and payment-card fields: credentials are never typed through Dispatcher, the user types them in the browser window.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    type Input = TypeInput;
    type Output = InteractOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: TypeInput,
    ) -> BoxFuture<'static, Result<InteractOutput, ActionError>> {
        async move {
            if input.text.chars().count() > MAX_TYPE_CHARS {
                return Err(ActionError::invalid_input(format!(
                    "text is longer than {MAX_TYPE_CHARS} characters"
                )));
            }
            let s = session(&cx, input.session.as_deref())?;
            s.check_access(cx.caller())?;
            let (page, navigated) = s
                .type_text(&input.element, &input.text, input.clear, input.submit)
                .await?;
            Ok(InteractOutput { page, navigated })
        }
        .boxed()
    }
}

// --- browser.screenshot ---------------------------------------------------

/// Screenshot formats.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    #[default]
    Png,
    Jpeg,
}

/// Input of `browser.screenshot`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// "png" (default) or "jpeg" (smaller).
    #[serde(default)]
    pub format: ImageFormat,
    /// The whole page instead of the visible part.
    #[serde(default)]
    pub full_page: bool,
    /// Also return the image as base64 (only when at most 1 MiB).
    #[serde(default)]
    pub inline: bool,
}

/// Output of `browser.screenshot`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScreenshotOutput {
    #[serde(flatten)]
    pub page: PageState,
    /// The image file (readable by tools on this machine).
    pub path: String,
    pub mime_type: String,
    pub bytes: usize,
    /// The image, when `inline` and small enough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// `browser.screenshot`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Screenshot;

impl Action for Screenshot {
    const ID: &'static str = "browser.screenshot";
    const TITLE: &'static str = "Browser: Screenshot";
    const DESCRIPTION: &'static str = "Capture the page of a Dispatcher browser session as an image file (PNG or JPEG; the visible part or the full page). Returns the file path; `inline: true` also returns base64 when the image is at most 1 MiB. Prefer browser.snapshot for reading text.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ScreenshotInput;
    type Output = ScreenshotOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ScreenshotInput,
    ) -> BoxFuture<'static, Result<ScreenshotOutput, ActionError>> {
        async move {
            let s = session(&cx, input.session.as_deref())?;
            s.check_access(cx.caller())?;
            let shot = s
                .screenshot(input.format == ImageFormat::Jpeg, input.full_page)
                .await?;
            let page = s.page_state().await?;
            post_check(&s, cx.caller(), &page.url)?;
            let (base64, note) = match (input.inline, shot.bytes <= MAX_INLINE_SCREENSHOT) {
                (true, true) => (Some(BASE64.encode(&shot.data)), None),
                (true, false) => (
                    None,
                    Some(format!(
                        "the image is {} bytes, over the 1 MiB inline limit; read it from `path`, or use format \"jpeg\"",
                        shot.bytes
                    )),
                ),
                (false, _) => (None, None),
            };
            Ok(ScreenshotOutput {
                page,
                path: shot.path.display().to_string(),
                mime_type: shot.mime_type.to_owned(),
                bytes: shot.bytes,
                base64,
                note,
            })
        }
        .boxed()
    }
}

// --- browser.wait_for -----------------------------------------------------

/// Input of `browser.wait_for`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitForInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Text that must appear on the page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// A CSS selector that must match an element.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    /// A substring the page URL must contain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_contains: Option<String>,
    /// Default 10000, at most 60000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 60_000))]
    pub timeout_ms: Option<u64>,
}

/// Output of `browser.wait_for`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WaitForOutput {
    #[serde(flatten)]
    pub page: PageState,
    pub elapsed_ms: u64,
}

/// `browser.wait_for`.
#[derive(Debug, Clone, Copy, Default)]
pub struct WaitFor;

impl Action for WaitFor {
    const ID: &'static str = "browser.wait_for";
    const TITLE: &'static str = "Browser: Wait For";
    const DESCRIPTION: &'static str = "Wait until the page shows some text, has an element matching a CSS selector, and/or its URL contains a substring (all given conditions must hold). Fails after timeout_ms (default 10000).";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = WaitForInput;
    type Output = WaitForOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: WaitForInput,
    ) -> BoxFuture<'static, Result<WaitForOutput, ActionError>> {
        async move {
            let condition = WaitCondition {
                text: input.text.filter(|t| !t.is_empty()),
                selector: input.selector.filter(|t| !t.is_empty()),
                url_contains: input.url_contains.filter(|t| !t.is_empty()),
            };
            if condition.text.is_none()
                && condition.selector.is_none()
                && condition.url_contains.is_none()
            {
                return Err(ActionError::invalid_input(
                    "give at least one of text, selector and url_contains",
                ));
            }
            let s = session(&cx, input.session.as_deref())?;
            s.check_access(cx.caller())?;
            let timeout = Duration::from_millis(input.timeout_ms.unwrap_or(10_000).min(60_000));
            let (page, elapsed) = s.wait_for(&condition, timeout).await?;
            post_check(&s, cx.caller(), &page.url)?;
            Ok(WaitForOutput {
                page,
                elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            })
        }
        .boxed()
    }
}

// --- browser.eval -----------------------------------------------------------

/// Input of `browser.eval`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EvalInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// A JavaScript expression, evaluated in the page (promises are
    /// awaited). Its value is returned as JSON.
    #[schemars(length(min = 1, max = 100_000))]
    pub expression: String,
}

/// Output of `browser.eval`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EvalOutput {
    pub session: String,
    /// The value, as JSON (cut to a string when over 64 KiB).
    pub value: Value,
    /// The JavaScript type: "object", "string", "number", "undefined", …
    #[serde(rename = "type")]
    pub kind: String,
    pub truncated: bool,
}

/// `browser.eval`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Eval;

impl Action for Eval {
    const ID: &'static str = "browser.eval";
    const TITLE: &'static str = "Browser: Run JavaScript in the Page";
    const DESCRIPTION: &'static str = "Evaluate a JavaScript expression in the page of a Dispatcher browser session and return its value. For agents the user approves every call (it can never be allowed for the whole session): prefer browser.snapshot, browser.click and browser.type.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    type Input = EvalInput;
    type Output = EvalOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: EvalInput,
    ) -> BoxFuture<'static, Result<EvalOutput, ActionError>> {
        async move {
            let s = session(&cx, input.session.as_deref())?;
            let (value, kind, truncated) = s.eval(&input.expression).await?;
            Ok(EvalOutput {
                session: s.id().to_owned(),
                value,
                kind,
                truncated,
            })
        }
        .boxed()
    }
}

/// Actions on the page: agents may run them only on hosts approved in the
/// session (or `agents = "allow"`).
pub const PAGE_ACTIONS: &[&str] = &[
    "browser.snapshot",
    "browser.click",
    "browser.type",
    "browser.screenshot",
    "browser.wait_for",
];

/// Summary for logs: a session id or the only session.
pub fn describe_session(input: &Value) -> String {
    input
        .get("session")
        .and_then(Value::as_str)
        .map(|s| format!("browser session {s}"))
        .unwrap_or_else(|| "the browser session".to_owned())
}
