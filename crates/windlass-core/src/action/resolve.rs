//! Target resolution: what an invocation will touch, worked out before the
//! approval policy decides (step 3 of the invoke pipeline).
//!
//! A product registers a [`TargetResolver`] per action
//! ([`RegistryBuilder::resolver`](super::RegistryBuilder::resolver), or with
//! its policy through [`ApprovalPolicy::resolvers`](super::ApprovalPolicy::resolvers)).
//! The registry runs it after input validation; the policy then decides on
//! the caller, the spec, the input and the [`TargetCheck`]
//! ([`ApprovalPolicy::decide`](super::ApprovalPolicy::decide)), and the
//! handler gets the target back ([`ActionContext::policy_check`](super::ActionContext::policy_check)).

use std::any::{Any, TypeId, type_name};
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use futures::future::{BoxFuture, ready};
use serde_json::Value;

use super::ActionSpec;
use super::context::{Caller, Services};
use super::error::ActionError;
use super::invocation::InvocationId;
use super::target::TargetCheck;
use crate::secrets::{CallerSecretEnv, SecretStore};

/// What a [`TargetResolver`] may use: who calls which action, and the
/// registry's services, except the secret store. Resolution happens before
/// anyone approved anything, so it never reads a secret.
pub struct ResolveContext<'a> {
    caller: &'a Caller,
    spec: &'a ActionSpec,
    services: &'a Services,
    invocation: &'a InvocationId,
    client_root: Option<&'a Path>,
}

impl fmt::Debug for ResolveContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolveContext")
            .field("caller", &self.caller)
            .field("action", &self.spec.id)
            .finish_non_exhaustive()
    }
}

impl<'a> ResolveContext<'a> {
    /// A context for resolving `caller`'s call of `spec`'s action: the
    /// registry builds one per call; an action that explains other calls
    /// (`policy.test`) builds its own, with its own services.
    pub fn new(
        caller: &'a Caller,
        spec: &'a ActionSpec,
        services: &'a Services,
        invocation: &'a InvocationId,
    ) -> Self {
        Self {
            caller,
            spec,
            services,
            invocation,
            client_root: None,
        }
    }

    /// The directory the client works in ([`client_root`](Self::client_root)).
    #[must_use]
    pub fn with_client_root(mut self, root: Option<&'a Path>) -> Self {
        self.client_root = root;
        self
    }

    /// The directory the client works in, if it said: the policy resolves
    /// the target in the same place the handler will run.
    pub fn client_root(&self) -> Option<&Path> {
        self.client_root
    }

    /// The call being resolved.
    pub fn invocation_id(&self) -> InvocationId {
        *self.invocation
    }

    pub fn caller(&self) -> &Caller {
        self.caller
    }

    /// The action's spec, as declared.
    pub fn spec(&self) -> &ActionSpec {
        self.spec
    }

    /// The registry's service of type `T`, or an `internal` error naming
    /// the type if the app didn't install it, as
    /// [`ActionContext::service`](super::ActionContext::service). Never the
    /// secret store (`Arc<dyn SecretStore>`) or forwarded secret variables:
    /// resolution happens before anyone approved anything.
    pub fn service<T: Any + Send + Sync>(&self) -> Result<Arc<T>, ActionError> {
        let id = TypeId::of::<T>();
        if id == TypeId::of::<Arc<dyn SecretStore>>() || id == TypeId::of::<CallerSecretEnv>() {
            return Err(ActionError::internal(format!(
                "service {} is not available while resolving the target of {}",
                type_name::<T>(),
                self.spec.id
            )));
        }
        self.services.get::<T>().ok_or_else(|| {
            ActionError::internal(format!(
                "service {} is not available to the target resolver of {}",
                type_name::<T>(),
                self.spec.id
            ))
        })
    }
}

/// Works out an action's target from its input, for the policy to decide
/// on and the handler to check against. Returns
/// [`TargetCheck::NotApplicable`] when there is nothing to resolve (for this
/// caller, say), [`TargetCheck::Unresolved`] when what the input names
/// can't be found, and an error to fail the invocation before the policy
/// runs.
pub trait TargetResolver: Send + Sync {
    fn resolve<'a>(
        &'a self,
        cx: &'a ResolveContext<'a>,
        input: &'a Value,
    ) -> BoxFuture<'a, Result<TargetCheck, ActionError>>;
}

/// A [`TargetResolver`] from a synchronous function, for resolution that
/// only reads local state.
pub struct ResolveFn<F>(pub F);

impl<F> fmt::Debug for ResolveFn<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ResolveFn")
    }
}

impl<F> TargetResolver for ResolveFn<F>
where
    F: Fn(&ResolveContext<'_>, &Value) -> Result<TargetCheck, ActionError> + Send + Sync,
{
    fn resolve<'a>(
        &'a self,
        cx: &'a ResolveContext<'a>,
        input: &'a Value,
    ) -> BoxFuture<'a, Result<TargetCheck, ActionError>> {
        Box::pin(ready((self.0)(cx, input)))
    }
}

/// Resolvers for one or more actions, by action id.
pub type Resolvers = Vec<(String, Arc<dyn TargetResolver>)>;
