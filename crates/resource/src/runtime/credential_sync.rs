//! Keeps a reused instance in step with the credentials in its resource's
//! slots.
//!
//! A refresh puts new material into the slot at once, but an instance built
//! before it may have logged in with the old one. Every built-in topology
//! that hands one instance out more than once keeps a [`CredentialSync`] next
//! to it and applies the same rule:
//!
//! 1. the fan-out delivers [`Provider::on_credential_refresh`] to the
//!    instances it can reach ([`CredentialSync::deliver`]);
//! 2. before an instance is handed out (or pooled again), one the refresh did
//!    not reach, or whose hook failed, gets the hooks now
//!    ([`CredentialSync::catch_up`]). That includes an instance a refresh
//!    overtook while it was being created, before its first lease;
//! 3. an instance the hook answered [`CredentialRefresh::Replace`] for, or
//!    could not bring up to date, is replaced.
//!
//! So an acquire never gets an instance behind the credential its row holds,
//! whether the fan-out's delivery ran, failed, or was lost.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use crate::{
    error::Error,
    resource::{CredentialRefresh, Provider},
    topology::HookFault,
};

/// Every refresh hook delivered to the instance so far succeeded.
const CONFIRMED: u8 = 0;
/// A refresh hook started and has not succeeded: which credential the instance
/// works with is unknown.
const UNCONFIRMED: u8 = 1;
/// The instance stays on an old credential for good.
const REPLACE: u8 = 2;
/// Like [`CONFIRMED`], by the refresh hooks of every slot at this epoch: the
/// fan-out's delivery of the same refresh, which may still be on its way, has
/// nothing left to do.
const CAUGHT_UP: u8 = 3;

/// How far one instance follows the credential slots of its resource.
///
/// The owner calls it with the instance held exclusively (the idle lock, a
/// checkout, the resident's state lock); the atomics only allow that through
/// a shared borrow.
#[derive(Debug)]
pub(crate) struct CredentialSync {
    /// The [`credential_slot_epoch`] the instance is known to work with.
    /// Compared for equality only, like the epoch itself.
    ///
    /// [`credential_slot_epoch`]: crate::HasCredentialSlots::credential_slot_epoch
    epoch: AtomicU64,
    state: AtomicU8,
}

impl CredentialSync {
    /// The state of an instance created when the slots were at `built_epoch`.
    pub(crate) fn new(built_epoch: u64) -> Self {
        Self {
            epoch: AtomicU64::new(built_epoch),
            state: AtomicU8::new(CONFIRMED),
        }
    }

    /// The state of an instance whose create overlapped a slot change: it may
    /// have read either credential, so it gets the hooks before it is reused.
    pub(crate) fn unconfirmed(built_epoch: u64) -> Self {
        Self {
            epoch: AtomicU64::new(built_epoch),
            state: AtomicU8::new(UNCONFIRMED),
        }
    }

    /// Starts over for the next instance in the same place, created when the
    /// slots were at `built_epoch`.
    pub(crate) fn restart(&self, built_epoch: u64) {
        self.confirm(built_epoch, CONFIRMED);
    }

    /// The slot epoch the instance is known to work with.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Whether the instance works with the credentials at `live_epoch`.
    pub(crate) fn is_current(&self, live_epoch: u64) -> bool {
        let is_confirmed = matches!(self.state.load(Ordering::Acquire), CONFIRMED | CAUGHT_UP);
        is_confirmed && self.epoch() == live_epoch
    }

    /// Whether [`catch_up`](Self::catch_up) already ran the refresh hooks for
    /// the credentials at `live_epoch`.
    fn is_caught_up(&self, live_epoch: u64) -> bool {
        self.state.load(Ordering::Acquire) == CAUGHT_UP && self.epoch() == live_epoch
    }

    /// Whether the instance is only waiting to be replaced.
    pub(crate) fn needs_replacing(&self) -> bool {
        self.state.load(Ordering::Acquire) == REPLACE
    }

    /// Delivers the fan-out's hook for `slot` to `instance`: the refresh hook,
    /// or the revoke hook when `refresh` is `false`. An acquire that came first
    /// and [caught the instance up](Self::catch_up) leaves no refresh to
    /// deliver.
    ///
    /// # Errors
    ///
    /// The hook's own fault. After a failed refresh the instance is
    /// unconfirmed, so [`catch_up`](Self::catch_up) decides about it. The same
    /// holds when this future is dropped while the hook runs.
    pub(crate) async fn deliver<R: Provider>(
        &self,
        resource: &R,
        instance: &R::Instance,
        slot: &str,
        refresh: bool,
    ) -> Result<(), HookFault> {
        if !refresh {
            return bounded_hook::<R, _>(
                "on_credential_revoke",
                resource.on_credential_revoke(slot, instance),
            )
            .await;
        }
        if self.needs_replacing() {
            return Ok(());
        }
        // Read before the hook: a refresh landing while it runs moves the live
        // epoch past this one, and the instance is caught up again.
        let live_epoch = resource.credential_slot_epoch();
        if self.is_caught_up(live_epoch) {
            return Ok(());
        }
        let before = self.state.swap(UNCONFIRMED, Ordering::AcqRel);
        let answer = bounded_hook::<R, _>(
            "on_credential_refresh",
            resource.on_credential_refresh(slot, instance),
        )
        .await?;
        match answer {
            CredentialRefresh::Replace => self.state.store(REPLACE, Ordering::Release),
            // The epoch covers every slot, and only this one was hooked: with
            // more than one, `catch_up` confirms the instance as a whole.
            CredentialRefresh::Applied if R::credential_slot_names().len() > 1 => {
                self.state.store(before, Ordering::Release);
            },
            CredentialRefresh::Applied => self.confirm(live_epoch, CONFIRMED),
        }
        Ok(())
    }

    /// Whether `instance` may be handed out: it already works with the live
    /// credentials, or the refresh hooks of every declared slot bring it there
    /// now. `false` means it has to be replaced, and stays so.
    pub(crate) async fn catch_up<R: Provider>(&self, resource: &R, instance: &R::Instance) -> bool {
        // Before the hooks, as in `deliver`.
        let live_epoch = resource.credential_slot_epoch();
        if self.is_current(live_epoch) {
            return true;
        }
        if self.needs_replacing() {
            return false;
        }
        self.state.store(UNCONFIRMED, Ordering::Release);
        for &slot in R::credential_slot_names() {
            let answer = bounded_hook::<R, _>(
                "on_credential_refresh",
                resource.on_credential_refresh(slot, instance),
            )
            .await;
            match answer {
                Ok(CredentialRefresh::Applied) => continue,
                Ok(CredentialRefresh::Replace) => tracing::debug!(
                    resource = %crate::key_of::<R>(),
                    slot,
                    "instance keeps its old credential; replacing it"
                ),
                Err(error) => tracing::warn!(
                    resource = %crate::key_of::<R>(),
                    slot,
                    %error,
                    "credential refresh hook failed for an instance behind the live \
                     credentials; replacing it"
                ),
            }
            self.state.store(REPLACE, Ordering::Release);
            return false;
        }
        self.confirm(live_epoch, CAUGHT_UP);
        true
    }

    fn confirm(&self, live_epoch: u64, state: u8) {
        self.epoch.store(live_epoch, Ordering::Release);
        self.state.store(state, Ordering::Release);
    }
}

/// Runs one credential hook under the author-hook ceiling, with a panic turned
/// into a failure.
///
/// The ceiling times the hook alone: the caller already holds whatever lock
/// the instance needs. The dispatch as a whole has the looser
/// [`MAX_ROTATION_DISPATCH_CEILING`](crate::hook_guard::MAX_ROTATION_DISPATCH_CEILING).
async fn bounded_hook<R: Provider, T>(
    hook: &'static str,
    future: impl Future<Output = Result<T, Error>>,
) -> Result<T, HookFault> {
    // SAFETY (unwind): the hook borrows the instance only. A caught panic
    // leaves the instance unconfirmed, so it is not handed out as it is, and
    // the lock its owner holds is outside this future.
    match crate::hook_guard::guard_author_hook(
        crate::hook_guard::DEFAULT_AUTHOR_HOOK_CEILING,
        future,
    )
    .await
    {
        Ok(result) => result.map_err(HookFault::Failed),
        Err(fault) => {
            fault.observe(&crate::key_of::<R>(), "rotation");
            Err(match fault {
                crate::hook_guard::HookFault::Panicked => {
                    HookFault::Failed(Error::permanent(format!(
                        "{hook} hook panicked; caught under panic=unwind (inert under \
                         panic=abort)"
                    )))
                },
                crate::hook_guard::HookFault::TimedOut => HookFault::TimedOut,
            })
        },
    }
}

#[cfg(test)]
#[path = "credential_sync_tests.rs"]
mod tests;
