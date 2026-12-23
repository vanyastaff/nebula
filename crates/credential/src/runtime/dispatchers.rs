//! Capability-bound calls into an integration's own revoke and probe code.
//!
//! Each helper binds the capability sub-trait (`where C: Revocable`,
//! `where C: Testable`), so a credential without the capability cannot reach
//! the operation: the call does not compile (`E0277`). They hold no policy.
//! Timeouts, coordination, events and metrics belong to the caller, because
//! they differ per operation: a revoke runs under the durable claim, a probe
//! only reads.

use crate::resolve::TestResult;
use crate::{CredentialContext, Revocable, Testable, error::CredentialError};

/// Ask the integration to revoke `state` at its provider.
pub async fn dispatch_revoke<C: Revocable>(
    state: &mut C::State,
    ctx: &CredentialContext,
) -> Result<(), CredentialError> {
    <C as Revocable>::revoke(state, ctx).await
}

/// Ask the integration to probe whether `scheme` still works.
pub async fn dispatch_test<C: Testable>(
    scheme: &C::Scheme,
    ctx: &CredentialContext,
) -> Result<TestResult, CredentialError> {
    <C as Testable>::test(scheme, ctx).await
}
