//! Approval prompts: a non-modal stack of cards, one per pending approval,
//! from any caller (agent sessions, MCP clients). The app places the stack
//! (in a corner of the window, say).
//!
//! Cards come from the kernel's `ApprovalRequested` events (the app passes
//! them to [`ApprovalStack::requested`]) and from `approval.list` (startup
//! and re-sync), and leave on `ApprovalResolved`, whoever answered. The
//! buttons call `approval.respond` through the app's [`ActionClient`] as the
//! window's `Ui` caller.
//!
//! What only the app knows comes from its [`ApprovalPresenter`]: how its own
//! windows and clients are named, error wording, and which approvals are
//! confirmations (a [`Confirmation`]: "Confirm" / "Decline", with a note).

use std::{
    collections::HashMap,
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use gpui::{
    Context, Entity, EventEmitter, FocusHandle, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Task,
    Window, actions, div, prelude::FluentBuilder as _, px,
};
use serde::Deserialize;
use serde_json::json;
use windlass_core::{
    action::{ActionError, ApprovalDecision, Caller, ErrorCode, PendingApproval},
    text::harness_name,
};

use crate::{
    ActionClient,
    ui::{
        self, ActiveTheme as _, Button, ButtonVariants as _, Disableable as _, Input, InputState,
        Sizable as _, StyledExt as _,
    },
};

/// The key context of a focused approval card.
pub const APPROVAL_CONTEXT: &str = "ApprovalCard";

actions!(
    windlass,
    [
        /// Answers the focused approval card with "allow once".
        AllowOnce,
        /// Denies the focused approval card.
        DenyApproval,
    ]
);

/// What a card says that only the app knows.
pub trait ApprovalPresenter: 'static {
    /// Who is asking, for the card's header ([`caller_label`] by default).
    fn caller_label(&self, caller: &Caller, session_titles: &HashMap<String, String>) -> String {
        caller_label(caller, session_titles)
    }

    /// `Some` when `approval` asks the user to confirm something they just
    /// did elsewhere: the card says "Confirm" / "Decline" and shows the
    /// note.
    fn confirmation(&self, approval: &PendingApproval) -> Option<Confirmation> {
        let _ = approval;
        None
    }

    /// One line for an error, after "Cannot answer the approval: "
    /// (the error's message by default).
    fn error_summary(&self, error: &ActionError) -> String {
        error.message.clone()
    }
}

/// The kernel's wording only.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultPresenter;

impl ApprovalPresenter for DefaultPresenter {}

/// How a confirmation card reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confirmation {
    /// The card's title, in place of the action's.
    pub title: String,
    /// Shown under the summary.
    pub note: String,
}

/// `approval.list`'s output, as far as the cards need it.
#[derive(Deserialize)]
struct ApprovalList {
    approvals: Vec<PendingApproval>,
}

/// Unix milliseconds now.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// `9:59`, `0:05`, or `expired`.
pub fn countdown(expires_ms: u64, now_ms: u64) -> String {
    if expires_ms <= now_ms {
        return "expired".to_owned();
    }
    let secs = (expires_ms - now_ms).div_ceil(1000);
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Who is asking, for the card's header: the agent session's title when
/// `session_titles` has it.
pub fn caller_label(caller: &Caller, session_titles: &HashMap<String, String>) -> String {
    match caller {
        Caller::Agent { session } => match session_titles.get(session) {
            Some(title) => format!("Agent · {title}"),
            None => format!("Agent · session {}", short(session)),
        },
        Caller::Mcp { client } => format!("MCP client · {client}"),
        Caller::Ui { client } => format!("App · {client}"),
        Caller::Cli { client } => format!("CLI · {client}"),
        Caller::AgentCli { harness } => format!("{} · via the CLI", harness_name(harness)),
    }
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// The pending approvals, oldest first. Pure; the view wraps it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pending {
    pub items: Vec<PendingApproval>,
}

impl Pending {
    /// Adds `approval` unless it is already known. Returns whether it was
    /// added.
    pub fn add(&mut self, approval: PendingApproval) -> bool {
        if self
            .items
            .iter()
            .any(|a| a.approval_id == approval.approval_id)
        {
            return false;
        }
        self.items.push(approval);
        true
    }

    pub fn remove(&mut self, approval_id: &str) -> Option<PendingApproval> {
        let ix = self
            .items
            .iter()
            .position(|a| a.approval_id == approval_id)?;
        Some(self.items.remove(ix))
    }

    /// Replaces everything with `approval.list`'s answer. Returns the ids
    /// that went away and the approvals that are new.
    pub fn sync(&mut self, list: Vec<PendingApproval>) -> (Vec<String>, Vec<PendingApproval>) {
        let gone: Vec<String> = self
            .items
            .iter()
            .filter(|a| !list.iter().any(|b| b.approval_id == a.approval_id))
            .map(|a| a.approval_id.clone())
            .collect();
        let new: Vec<PendingApproval> = list
            .iter()
            .filter(|b| !self.items.iter().any(|a| a.approval_id == b.approval_id))
            .cloned()
            .collect();
        self.items = list;
        self.items.sort_by_key(|a| a.created_ms);
        (gone, new)
    }
}

/// Tells the app about approvals coming and going and about errors to
/// show.
#[derive(Clone, Debug, PartialEq)]
pub enum ApprovalEvent {
    Added(Box<PendingApproval>),
    Removed(String),
    Error(String),
}

struct Card {
    focus: FocusHandle,
    reason: Entity<InputState>,
    show_input: bool,
    /// The input, pretty-printed once.
    pretty: SharedString,
    /// An answer is in flight; the buttons are disabled.
    answering: bool,
}

pub struct ApprovalStack {
    client: Rc<dyn ActionClient>,
    presenter: Rc<dyn ApprovalPresenter>,
    pending: Pending,
    cards: HashMap<String, Card>,
    /// Action titles from the specs, by id.
    titles: HashMap<String, String>,
    /// Agent session titles, by id.
    session_titles: HashMap<String, String>,
    /// Re-renders every second while cards show a countdown.
    ticker: Option<Task<()>>,
    tasks: Vec<Task<()>>,
    /// Decisions sent, for tests: (approval id, decision, reason).
    #[doc(hidden)]
    pub sent: Vec<(String, ApprovalDecision, Option<String>)>,
}

impl EventEmitter<ApprovalEvent> for ApprovalStack {}

impl std::fmt::Debug for ApprovalStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalStack")
            .field("pending", &self.pending)
            .finish_non_exhaustive()
    }
}

impl ApprovalStack {
    pub fn new(client: Rc<dyn ActionClient>, presenter: Rc<dyn ApprovalPresenter>) -> Self {
        Self {
            client,
            presenter,
            pending: Pending::default(),
            cards: HashMap::new(),
            titles: HashMap::new(),
            session_titles: HashMap::new(),
            ticker: None,
            tasks: Vec::new(),
            sent: Vec::new(),
        }
    }

    pub fn count(&self) -> usize {
        self.pending.items.len()
    }

    pub fn pending(&self) -> &[PendingApproval] {
        &self.pending.items
    }

    pub fn set_action_titles(&mut self, titles: HashMap<String, String>, cx: &mut Context<Self>) {
        self.titles = titles;
        cx.notify();
    }

    pub fn set_session_titles(&mut self, titles: HashMap<String, String>, cx: &mut Context<Self>) {
        self.session_titles = titles;
        cx.notify();
    }

    /// The oldest card's focus handle; focusing it makes its keybindings
    /// apply.
    pub fn first_focus(&self) -> Option<FocusHandle> {
        self.pending
            .items
            .first()
            .and_then(|a| self.cards.get(&a.approval_id))
            .map(|card| card.focus.clone())
    }

    /// The focus handle of `approval_id`'s card.
    pub fn focus_of(&self, approval_id: &str) -> Option<FocusHandle> {
        self.cards.get(approval_id).map(|card| card.focus.clone())
    }

    /// `ApprovalRequested`.
    pub fn requested(
        &mut self,
        approval: PendingApproval,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.pending.add(approval.clone()) {
            return;
        }
        self.add_card(&approval, window, cx);
        cx.emit(ApprovalEvent::Added(Box::new(approval)));
        self.start_ticker(cx);
        cx.notify();
    }

    /// `ApprovalResolved`, or our own answer went through.
    pub fn resolved(&mut self, approval_id: &str, cx: &mut Context<Self>) {
        if self.pending.remove(approval_id).is_some() {
            self.cards.remove(approval_id);
            cx.emit(ApprovalEvent::Removed(approval_id.to_owned()));
            cx.notify();
        }
    }

    /// Re-reads `approval.list` (startup, after events were dropped).
    pub fn resync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let list = self.client.invoke("approval.list", json!({}));
        let task = cx.spawn_in(window, async move |this, cx| {
            // `unsupported` when the backend has no broker: nothing to show.
            let Some(out) = list
                .await
                .ok()
                .and_then(|out| serde_json::from_value::<ApprovalList>(out).ok())
            else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                let (gone, new) = this.pending.sync(out.approvals);
                for id in gone {
                    this.cards.remove(&id);
                    cx.emit(ApprovalEvent::Removed(id));
                }
                for approval in new {
                    this.add_card(&approval, window, cx);
                    cx.emit(ApprovalEvent::Added(Box::new(approval)));
                }
                this.start_ticker(cx);
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Answers `approval_id`. A deny takes the card's reason, if typed.
    pub fn respond(
        &mut self,
        approval_id: &str,
        decision: ApprovalDecision,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(card) = self.cards.get_mut(approval_id) else {
            return;
        };
        if card.answering {
            return;
        }
        card.answering = true;
        let reason = match decision {
            ApprovalDecision::Deny => {
                Some(card.reason.read(cx).value().trim().to_owned()).filter(|r| !r.is_empty())
            }
            _ => None,
        };
        self.sent
            .push((approval_id.to_owned(), decision, reason.clone()));
        let mut input = json!({ "approval_id": approval_id, "decision": decision });
        if let Some(reason) = reason {
            input["reason"] = json!(reason);
        }
        let call = self.client.invoke("approval.respond", input);
        let presenter = Rc::clone(&self.presenter);
        let id = approval_id.to_owned();
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            this.update(cx, |this, cx| match result {
                Ok(_) => this.resolved(&id, cx),
                // Someone else answered first, or it expired.
                Err(e) if e.code == ErrorCode::NotFound => this.resolved(&id, cx),
                Err(e) => {
                    if let Some(card) = this.cards.get_mut(&id) {
                        card.answering = false;
                    }
                    cx.emit(ApprovalEvent::Error(format!(
                        "Cannot answer the approval: {}",
                        presenter.error_summary(&e)
                    )));
                    cx.notify();
                }
            })
            .ok();
        });
        self.push_task(task);
        cx.notify();
    }

    fn add_card(
        &mut self,
        approval: &PendingApproval,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let reason = ui::text_input("Reason (optional)", "", window, cx);
        let pretty = serde_json::to_string_pretty(&approval.input)
            .unwrap_or_else(|_| approval.input.to_string());
        self.cards.insert(
            approval.approval_id.clone(),
            Card {
                focus: cx.focus_handle(),
                reason,
                show_input: false,
                pretty: pretty.into(),
                answering: false,
            },
        );
    }

    fn start_ticker(&mut self, cx: &mut Context<Self>) {
        if self.ticker.is_some() || self.pending.items.is_empty() {
            return;
        }
        self.ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let more = this
                    .update(cx, |this, cx| {
                        cx.notify();
                        let more = !this.pending.items.is_empty();
                        if !more {
                            this.ticker = None;
                        }
                        more
                    })
                    .unwrap_or(false);
                if !more {
                    break;
                }
            }
        }));
    }

    fn push_task(&mut self, task: Task<()>) {
        self.tasks.retain(|t| !t.is_ready());
        self.tasks.push(task);
    }

    fn toggle_input(&mut self, approval_id: &str, cx: &mut Context<Self>) {
        if let Some(card) = self.cards.get_mut(approval_id) {
            card.show_input = !card.show_input;
            cx.notify();
        }
    }

    fn render_card(
        &self,
        approval: &PendingApproval,
        card: &Card,
        now: u64,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let id = approval.approval_id.clone();
        let confirmation = self.presenter.confirmation(approval);
        let confirm = confirmation.is_some();
        let (title, note) = match confirmation {
            Some(Confirmation { title, note }) => (title, Some(note)),
            None => (
                self.titles
                    .get(&approval.action)
                    .cloned()
                    .unwrap_or_else(|| approval.action.clone()),
                None,
            ),
        };
        let caller = self
            .presenter
            .caller_label(&approval.caller, &self.session_titles);
        let left = countdown(approval.expires_ms, now);
        let urgent = approval.expires_ms.saturating_sub(now) < 60_000;
        let (allow_id, session_id, deny_id) = (id.clone(), id.clone(), id.clone());
        let (once_key, deny_key, toggle_id) = (id.clone(), id.clone(), id.clone());
        let busy = card.answering;
        ui::v_flex()
            .id(SharedString::from(format!("approval-{id}")))
            .key_context(APPROVAL_CONTEXT)
            .track_focus(&card.focus)
            .on_action(cx.listener(move |this, _: &AllowOnce, window, cx| {
                this.respond(&once_key, ApprovalDecision::AllowOnce, window, cx);
            }))
            .on_action(cx.listener(move |this, _: &DenyApproval, window, cx| {
                this.respond(&deny_key, ApprovalDecision::Deny, window, cx);
            }))
            .w(px(380.))
            .p_3()
            .gap_2()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.warning)
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .shadow_lg()
            .child(
                ui::h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(div().flex_1().truncate().child(caller))
                    .child(
                        div()
                            .text_color(if urgent {
                                theme.danger
                            } else {
                                theme.muted_foreground
                            })
                            .child(left),
                    ),
            )
            .child(
                ui::h_flex()
                    .gap_2()
                    .child(div().text_sm().font_semibold().child(title))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(approval.action.clone()),
                    ),
            )
            .child(div().text_sm().child(approval.summary.clone()))
            .when_some(note, |el, note| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(note),
                )
            })
            .when_some(
                approval
                    .grant_scope
                    .clone()
                    .filter(|s| s.contains(' ') && approval.grantable),
                |el, scope| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("Allow for session covers {scope}")),
                    )
                },
            )
            .child(
                Button::new(SharedString::from(format!("toggle-{id}")))
                    .ghost()
                    .xsmall()
                    .label(if card.show_input {
                        "Hide input"
                    } else {
                        "Show input"
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_input(&toggle_id, cx))),
            )
            .when(card.show_input, |el| {
                el.child(
                    div()
                        .id(SharedString::from(format!("input-{id}")))
                        .max_h(px(180.))
                        .overflow_y_scroll()
                        .p_2()
                        .rounded(theme.radius)
                        .bg(theme.muted)
                        .font_family(theme.mono_font_family.clone())
                        .text_xs()
                        .child(card.pretty.clone()),
                )
            })
            .child(Input::new(&card.reason).xsmall())
            .child(
                ui::h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new(SharedString::from(format!("deny-{id}")))
                            .small()
                            .danger()
                            .label(if confirm { "Decline" } else { "Deny" })
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.respond(&deny_id, ApprovalDecision::Deny, window, cx);
                            })),
                    )
                    .when(approval.grantable, |el| {
                        el.child(
                            Button::new(SharedString::from(format!("session-{id}")))
                                .small()
                                .label(session_label(approval.grant_scope.as_deref()))
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.respond(
                                        &session_id,
                                        ApprovalDecision::AllowSession,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("once-{id}")))
                            .small()
                            .primary()
                            .label(if confirm { "Confirm" } else { "Allow once" })
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.respond(&allow_id, ApprovalDecision::AllowOnce, window, cx);
                            })),
                    ),
            )
    }
}

impl Render for ApprovalStack {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = now_ms();
        let cards: Vec<_> = self
            .pending
            .items
            .iter()
            .filter_map(|a| {
                let card = self.cards.get(&a.approval_id)?;
                Some(self.render_card(a, card, now, cx).into_any_element())
            })
            .collect();
        ui::v_flex().gap_2().items_end().children(cards)
    }
}

/// The "allow for session" button's label: what the grant covers.
/// `Allow docs.rs for session` for a short scope (a host); a long one (a
/// scope with conditions) is spelled out under the summary instead.
fn session_label(scope: Option<&str>) -> SharedString {
    match scope {
        Some(scope) if !scope.contains(' ') => format!("Allow {scope} for session").into(),
        _ => "Allow for session".into(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn approval(id: &str, created_ms: u64) -> PendingApproval {
        PendingApproval {
            approval_id: id.into(),
            caller: Caller::Mcp {
                client: "claude-code".into(),
            },
            action: "request.send".into(),
            summary: "Send GET /users".into(),
            input: json!({}),
            created_ms,
            expires_ms: created_ms + 600_000,
            grantable: true,
            grant_scope: None,
            context: None,
            invocation_id: None,
        }
    }

    #[test]
    fn session_button_names_its_scope() {
        assert_eq!(session_label(None), "Allow for session");
        assert_eq!(session_label(Some("docs.rs")), "Allow docs.rs for session");
        assert_eq!(
            session_label(Some("write requests to api.example.com in prod")),
            "Allow for session"
        );
    }

    #[test]
    fn countdown_formats_minutes_and_seconds() {
        assert_eq!(countdown(600_000, 0), "10:00");
        assert_eq!(countdown(5_500, 0), "0:06");
        assert_eq!(countdown(1_000, 1_000), "expired");
    }

    #[test]
    fn caller_labels_name_the_session_or_client() {
        let titles = HashMap::from([("abc".to_owned(), "Make a request".to_owned())]);
        let agent = Caller::Agent {
            session: "abc".into(),
        };
        assert_eq!(caller_label(&agent, &titles), "Agent · Make a request");
        let other = Caller::Agent {
            session: "0123456789".into(),
        };
        assert_eq!(caller_label(&other, &titles), "Agent · session 01234567");
        let mcp = Caller::Mcp {
            client: "cursor".into(),
        };
        assert_eq!(caller_label(&mcp, &titles), "MCP client · cursor");
    }

    #[test]
    fn pending_dedups_and_syncs() {
        let mut p = Pending::default();
        assert!(p.add(approval("a", 1)));
        assert!(!p.add(approval("a", 1)));
        assert!(p.add(approval("b", 2)));
        let (gone, new) = p.sync(vec![approval("c", 3), approval("b", 2)]);
        assert_eq!(gone, ["a"]);
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].approval_id, "c");
        let ids: Vec<_> = p.items.iter().map(|a| a.approval_id.as_str()).collect();
        assert_eq!(ids, ["b", "c"]);
        assert!(p.remove("b").is_some());
        assert!(p.remove("b").is_none());
    }
}
