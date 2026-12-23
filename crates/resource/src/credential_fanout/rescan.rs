//! Rereads an admission read asks the fan-out driver for.
//!
//! A credential refreshed by another process reaches this one by no event. The
//! first unit of work to read its availability finds material newer than its
//! row holds, and only the fan-out (or the next activation) can install it.
//! Without a request that would be the periodic scan, tens of seconds later,
//! and every unit until then would be refused.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError, Weak},
    time::Duration,
};

use nebula_credential::CredentialId;
use tokio::{sync::Notify, time::Instant};

use super::ResourceFanoutIndex;

/// One credential is reread on request at most this often: a credential that
/// does not resolve must not turn every refused unit into another read of it.
pub(crate) const RESCAN_INTERVAL: Duration = Duration::from_secs(1);

/// Credentials remembered as asked for. Past it a request is refused and the
/// periodic scan remains.
const MAX_REQUESTED: usize = 1024;

/// The requests of one index, drained by its driver.
#[derive(Debug, Default)]
pub(super) struct RescanRequests {
    state: Mutex<State>,
    requested: Notify,
}

#[derive(Debug, Default)]
struct State {
    /// Not taken by the driver yet.
    due: Vec<CredentialId>,
    /// When each credential was last asked for, kept for [`RESCAN_INTERVAL`].
    asked: HashMap<CredentialId, Instant>,
}

impl RescanRequests {
    /// Asks for one reread of `credential_id`; `true` when it is due or was
    /// asked for within the interval.
    pub(super) fn request(&self, credential_id: CredentialId) -> bool {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state
            .asked
            .get(&credential_id)
            .is_some_and(|asked| now.duration_since(*asked) < RESCAN_INTERVAL)
        {
            return true;
        }
        if state.asked.len() >= MAX_REQUESTED {
            state
                .asked
                .retain(|_, asked| now.duration_since(*asked) < RESCAN_INTERVAL);
            if state.asked.len() >= MAX_REQUESTED {
                return false;
            }
        }
        state.asked.insert(credential_id, now);
        state.due.push(credential_id);
        drop(state);
        self.requested.notify_one();
        true
    }

    /// Waits for a request and takes everything due.
    ///
    /// Cancel-safe: a dropped wait took nothing.
    pub(super) async fn take(&self) -> Vec<CredentialId> {
        loop {
            let due = std::mem::take(
                &mut self
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .due,
            );
            if !due.is_empty() {
                return due;
            }
            self.requested.notified().await;
        }
    }
}

/// The rotation indexes attached to one manager, shared with its strict
/// credential reads. Holds none of them alive.
#[derive(Debug, Default)]
pub(crate) struct AttachedIndexes(Mutex<Vec<Weak<ResourceFanoutIndex>>>);

impl AttachedIndexes {
    /// Attaches `index` once.
    pub(crate) fn attach(&self, index: &Arc<ResourceFanoutIndex>) {
        let mut attached = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        attached.retain(|index| index.strong_count() != 0);
        if !attached
            .iter()
            .any(|known| std::ptr::eq(known.as_ptr(), Arc::as_ptr(index)))
        {
            attached.push(Arc::downgrade(index));
        }
    }

    /// Every index still alive.
    pub(crate) fn live(&self) -> Vec<Arc<ResourceFanoutIndex>> {
        let mut attached = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        attached.retain(|index| index.strong_count() != 0);
        attached.iter().filter_map(Weak::upgrade).collect()
    }

    /// Whether some index has a driver that installs new material.
    pub(crate) fn has_live_driver(&self) -> bool {
        self.live()
            .iter()
            .any(|index| index.has_live_reconciliation())
    }

    /// Asks the fan-out to reread `credential_id` now; `false` when no driver
    /// would install it into a row.
    pub(crate) fn request_rescan(&self, credential_id: CredentialId) -> bool {
        self.live()
            .iter()
            .any(|index| index.request_rescan(credential_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn one_credential_is_reread_once_per_interval() {
        let requests = RescanRequests::default();
        let credential = CredentialId::new();
        assert!(requests.request(credential));
        assert!(requests.request(credential), "already due");
        assert_eq!(requests.take().await, [credential]);
        assert!(requests.request(credential), "reread a moment ago");
        assert!(
            tokio::time::timeout(RESCAN_INTERVAL / 2, requests.take())
                .await
                .is_err(),
            "nothing is due within the interval"
        );

        tokio::time::advance(RESCAN_INTERVAL).await;
        assert!(requests.request(credential));
        assert_eq!(requests.take().await, [credential]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_past_the_bound_is_refused_until_older_ones_expire() {
        let requests = RescanRequests::default();
        for _ in 0..MAX_REQUESTED {
            assert!(requests.request(CredentialId::new()));
        }
        assert!(!requests.request(CredentialId::new()));
        tokio::time::advance(RESCAN_INTERVAL).await;
        assert!(requests.request(CredentialId::new()));
    }
}
