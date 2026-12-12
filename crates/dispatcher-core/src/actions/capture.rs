//! `capture.list` and `capture.clear`: the values `[capture]` kept for a
//! run (see [`CaptureStore`]). Secret values are never returned.

use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::send::CaptureOutput;
use crate::action::{Action, ActionContext, ActionError, SideEffect};
use crate::state::CaptureStore;

/// Input of `capture.list` and `capture.clear`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CaptureRunInput {
    /// The run name given to request.send.
    #[schemars(length(min = 1, max = 200))]
    pub run: String,
}

/// Output of `capture.list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListCapturesOutput {
    /// The run's values, oldest first. Secret ones have no `value`.
    pub captures: Vec<CaptureOutput>,
}

/// `capture.list`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListCaptures;

impl Action for ListCaptures {
    const ID: &'static str = "capture.list";
    const TITLE: &'static str = "List Captured Values";
    const DESCRIPTION: &'static str = "List the values request.send's [capture] kept for a `run`: \
their names, and the values of those that aren't secrets (credentials are never returned).";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = CaptureRunInput;
    type Output = ListCapturesOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: CaptureRunInput,
    ) -> BoxFuture<'static, Result<ListCapturesOutput, ActionError>> {
        async move {
            let store = cx.service::<CaptureStore>()?;
            let captures = store
                .vars(&input.run)
                .into_iter()
                .map(|(name, var)| CaptureOutput {
                    name,
                    secret: var.secret,
                    value: (!var.secret).then(|| var.value.expose().to_owned()),
                })
                .collect();
            Ok(ListCapturesOutput { captures })
        }
        .boxed()
    }
}

/// Output of `capture.clear`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClearCapturesOutput {
    /// How many values were forgotten.
    pub cleared: usize,
}

/// `capture.clear`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClearCaptures;

impl Action for ClearCaptures {
    const ID: &'static str = "capture.clear";
    const TITLE: &'static str = "Clear Captured Values";
    const DESCRIPTION: &'static str = "Forget every value request.send's [capture] kept for a \
`run` (dispatch run clears its own run when it ends; the app clears its run when the environment changes).";
    // `Read` on purpose: it only forgets in-memory values of a run (no file,
    // no network, nothing becomes reachable), and `dispatch run` calls it
    // when it ends, also when an agent runs it: it must never wait for an
    // approval.
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = CaptureRunInput;
    type Output = ClearCapturesOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: CaptureRunInput,
    ) -> BoxFuture<'static, Result<ClearCapturesOutput, ActionError>> {
        async move {
            let store = cx.service::<CaptureStore>()?;
            Ok(ClearCapturesOutput {
                cleared: store.clear(&input.run),
            })
        }
        .boxed()
    }
}
