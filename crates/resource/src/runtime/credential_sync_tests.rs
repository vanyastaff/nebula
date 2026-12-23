use std::sync::atomic::{AtomicBool, AtomicUsize};

use futures::FutureExt as _;

use super::*;
use crate::{
    Component, HasCredentialSlots, Metadata, Resident, ResourceContext, kind,
    topology::ResidentProvider,
};

/// Its refresh hook waits forever until `answers` is set.
#[derive(Default)]
struct Parked {
    answers: AtomicBool,
    hooks: AtomicUsize,
    /// Refreshes that landed so far.
    refreshed: AtomicU64,
    /// Whether another one lands while a hook runs.
    refreshes_meanwhile: AtomicBool,
}

impl Component for Parked {
    type Kind = kind::Resource;
    type Config = bool;

    const KEY: &'static str = "parked-hook";

    fn metadata() -> Metadata {
        Metadata::new(crate::metadata_name!("parked-hook"), "")
    }
}

#[async_trait::async_trait]
impl Provider for Parked {
    type Instance = ();
    type Topology = Resident<Self>;

    async fn create(&self, _: &bool, _: &ResourceContext) -> Result<(), Error> {
        Ok(())
    }

    async fn on_credential_refresh(&self, _: &str, (): &()) -> Result<CredentialRefresh, Error> {
        self.hooks.fetch_add(1, Ordering::SeqCst);
        if !self.answers.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.refreshes_meanwhile.load(Ordering::SeqCst) {
            self.refreshed.fetch_add(1, Ordering::SeqCst);
        }
        Ok(CredentialRefresh::Applied)
    }
}

impl HasCredentialSlots for Parked {
    fn declares_credential_slots() -> bool {
        true
    }

    fn credential_slot_names() -> &'static [&'static str] {
        &["db"]
    }

    fn credential_slot_epoch(&self) -> u64 {
        1 + self.refreshed.load(Ordering::SeqCst)
    }
}

impl ResidentProvider for Parked {}

/// The outer bound on a dispatch, or a cancelled acquire, drops the hook where
/// it stands. Nothing after the await runs then, so the instance must already
/// count as unconfirmed.
#[tokio::test(start_paused = true)]
async fn a_dropped_hook_leaves_the_instance_unconfirmed() {
    let resource = Parked::default();
    let sync = CredentialSync::new(1);
    assert!(sync.is_current(1));

    assert!(
        sync.deliver(&resource, &(), "db", true)
            .now_or_never()
            .is_none()
    );
    assert!(!sync.is_current(1));
    assert!(sync.catch_up(&resource, &()).now_or_never().is_none());
    assert!(!sync.is_current(1) && !sync.needs_replacing());

    resource.answers.store(true, Ordering::SeqCst);
    assert!(sync.catch_up(&resource, &()).await);
    assert!(sync.is_current(1));
    assert_eq!(resource.hooks.load(Ordering::SeqCst), 3);
}

/// The hook may have read the slot before the later refresh, so the instance
/// is known to work with the earlier credential only.
#[tokio::test]
async fn a_refresh_landing_while_the_hook_runs_is_not_taken_as_applied() {
    let resource = Parked {
        answers: true.into(),
        refreshes_meanwhile: true.into(),
        ..Parked::default()
    };
    let delivered = CredentialSync::new(0);
    delivered
        .deliver(&resource, &(), "db", true)
        .await
        .expect("the hook answers");
    assert_eq!(resource.credential_slot_epoch(), 2);
    assert!(delivered.is_current(1) && !delivered.is_current(2));

    let caught_up = CredentialSync::new(0);
    assert!(caught_up.catch_up(&resource, &()).await);
    assert_eq!(resource.credential_slot_epoch(), 3);
    assert!(caught_up.is_current(2) && !caught_up.is_current(3));
}
