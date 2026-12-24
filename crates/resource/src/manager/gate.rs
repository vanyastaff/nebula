//! The recovery gate as the acquire pipeline sees it: how a caller gets past
//! it, and what a failed checkout tells it.
//!
//! The caller holds one [`Pass`] from the moment the gate lets it through
//! until its provider call has ended, so of the callers that wait for a dead
//! service exactly one tries it (#322).

use std::time::{Duration, Instant};

use crate::{
    error::{Error, ErrorKind},
    recovery::gate::{Health, MIN_SILENCE, PAUSED, Pass},
    resource::Provider,
    runtime::managed::ManagedResource,
};

impl<R: Provider> ManagedResource<R> {
    /// Waits until the row's recovery gate lets the caller through, never
    /// past `deadline` (see [`RecoveryGate::pass`](crate::RecoveryGate)).
    ///
    /// # Errors
    ///
    /// `Exhausted`, with the time of the next try, when the gate stays closed
    /// for longer than a caller waits.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: a caller that waits holds nothing.
    pub(crate) async fn pass_gate(&self, deadline: Option<Instant>) -> Result<Pass, Error> {
        let Some(gate) = &self.recovery_gate else {
            return Ok(Pass::ungated());
        };
        gate.pass(deadline).await.map_err(|retry_after| {
            Error::exhausted(PAUSED, Some(retry_after))
                .with_detail(PAUSED)
                .with_resource_key(crate::key_of::<R>())
        })
    }

    /// As [`pass_gate`](Self::pass_gate) without the wait; `None` where it
    /// would begin.
    pub(crate) fn try_pass_gate(&self) -> Option<Pass> {
        match &self.recovery_gate {
            None => Some(Pass::ungated()),
            Some(gate) => gate.try_pass().ok(),
        }
    }
}

/// Tells the gate of `pass` how a checkout failed, `took` after it began.
///
/// Only what the service did counts. This process's own state (a full pool, a
/// revoked or suspended credential, a shutdown) says nothing about it: the
/// attempt of a closed gate goes to the next caller. A provider that refuses
/// for good, or asks to slow down, did answer.
pub(super) fn settle_failed_checkout(pass: Pass, error: &Error, took: Duration) {
    match error.kind() {
        ErrorKind::Transient => pass.fail(&error.to_string()),
        // The hooks ran out of time: the service did not answer them, unless
        // the caller gave them none.
        ErrorKind::Backpressure if took >= MIN_SILENCE => pass.fail(&error.to_string()),
        ErrorKind::Backpressure
        | ErrorKind::Cancelled
        | ErrorKind::Revoked
        | ErrorKind::CredentialUnavailable { .. } => drop(pass),
        _ => pass.settle(Health::Unknown),
    }
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;
