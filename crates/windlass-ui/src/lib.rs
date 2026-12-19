//! Windlass app shell: the GPUI pieces every agent-ready local app shares.
//!
//! - [`ui`]: the wrapper around `gpui-component` (widgets, dialogs,
//!   notifications, the dark theme). It is the only module of this crate
//!   that imports `gpui-component`.
//! - [`palette`]: the command palette, fed by the app's entries (usually one
//!   per registry action).
//! - [`approvals`]: the stack of approval cards, answering the kernel's
//!   `approval.*` actions; the app words what only it knows through an
//!   [`ApprovalPresenter`](approvals::ApprovalPresenter).
//! - [`status`]: status-bar pieces (the backend lamp, the approvals badge).
//!
//! The app reaches its backend through an [`ActionClient`].

pub mod approvals;
pub mod palette;
pub mod status;
pub mod ui;

use futures::future::BoxFuture;
use serde_json::Value;
use windlass_core::action::ActionError;

/// How shell views run registry actions: the app's handle on its backend
/// (a daemon connection or an embedded registry), invoking as the window's
/// own caller.
pub trait ActionClient: 'static {
    /// Runs `action` with a JSON input.
    fn invoke(&self, action: &str, input: Value) -> BoxFuture<'static, Result<Value, ActionError>>;
}
