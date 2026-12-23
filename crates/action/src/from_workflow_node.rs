//! `FromWorkflowNode` — async factory trait that resolves slot bindings
//! against a workflow node definition and an action context.
//!
//! Every concrete action implementing
//! [`Action`] ALSO implements [`FromWorkflowNode`]. The engine
//! calls [`from_workflow_node`](FromWorkflowNode::from_workflow_node) once at
//! dispatch time:
//!
//! 1. Resolve each declared slot through the [`ActionContext`] helpers: a
//!    resource by the id the node selects
//!    ([`resource_handle_by_id`](crate::context::ActionContextExt::resource_handle_by_id)),
//!    a credential by its slot
//!    ([`credential_by_slot`](crate::context::ActionContextExt::credential_by_slot)).
//! 2. Assemble `Self` with the resource and credential handles.
//!
//! `#[derive(Action)]` (Phase 3 / Session 3) generates the body of
//! [`from_workflow_node`](FromWorkflowNode::from_workflow_node) automatically
//! so plugin authors never write it by hand.

use std::future::Future;

use nebula_workflow::NodeDefinition;

use crate::context::ActionContext;

/// Async factory trait — builds a typed action instance from a workflow
/// node definition + action context.
///
/// `Self::Error` is whatever the factory wants to surface; in practice the
/// derive-generated impl uses [`ActionError`](crate::ActionError) so failed
/// slot resolution flows through the existing retry/fatal classification.
///
/// # Object safety
///
/// **Not object-safe** — the trait carries `Sized` via the implementor
/// bound and an associated `Error` type. Engine dispatch calls a thin
/// non-generic wrapper ([`ActionFactory`](crate::ActionFactory) — Session 4)
/// that erases this typed surface to an [`ActionHandle`](crate::ActionHandle).
///
/// # Example (derive expansion sketch)
///
/// ```rust
/// use std::future::Future;
///
/// use nebula_action::{ActionContext, ActionError, FromWorkflowNode};
/// use nebula_workflow::NodeDefinition;
///
/// struct SendTelegram {
///     // slot fields resolved from the node + context, e.g.
///     // credential: nebula_credential::CredentialGuard<…>,
/// }
///
/// impl FromWorkflowNode for SendTelegram {
///     type Error = ActionError;
///
///     fn from_workflow_node<'a>(
///         node: &'a NodeDefinition,
///         ctx: &'a dyn ActionContext,
///     ) -> impl Future<Output = Result<Self, Self::Error>> + Send + 'a {
///         async move {
///             // `#[derive(Action)]` emits the real slot resolution here,
///             // reading `node.slot_bindings` and resolving each guard via `ctx`.
///             let _ = (node, ctx);
///             unimplemented!("derive-generated slot resolution")
///         }
///     }
/// }
///
/// // The engine only requires the trait bound; it never sees the concrete type.
/// fn assert_factory<F: FromWorkflowNode>() {}
/// assert_factory::<SendTelegram>();
/// ```
pub trait FromWorkflowNode: Sized + Send + 'static {
    /// Error returned on factory failure (typically [`ActionError`](crate::ActionError)).
    type Error: Send;

    /// Build a `Self` instance for the given node + context.
    ///
    /// Invoked once per dispatch by the engine (after registry lookup,
    /// before handler execution). Slot resolution costs (e.g., remote
    /// credential lookup) MUST be acceptable as a per-dispatch cost —
    /// the engine does not memoise the result.
    fn from_workflow_node<'a>(
        node: &'a NodeDefinition,
        ctx: &'a dyn ActionContext,
    ) -> impl Future<Output = Result<Self, Self::Error>> + Send + 'a;
}
