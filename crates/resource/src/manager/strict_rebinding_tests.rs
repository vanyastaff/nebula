//! A credential refreshed by another process: no event says so here, the first
//! strict read finds the newer material. The unit then waits for the rotation
//! fan-out to install it instead of being refused.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nebula_core::{CredentialId, ScopeLevel};
use nebula_credential::{
    Capabilities, CredentialAvailability, CredentialAvailabilityObserver, CredentialBlock,
    CredentialKey, CredentialSlotResolveError, CredentialSlotResolver, ErasedCredentialGuard,
    TenantScope,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    Manager,
    strict_admission::REBIND_JOIN_WAIT,
    strict_fixtures::{
        OwnedEpochs, PinnedEpochs, ScriptedObserver, StrictResident, bind, context, credential_id,
        credential_key, guard, owned_epochs, owner, resident, row, seen, strict_manager, tenant,
    },
};
use crate::{
    AcquireOptions, CredentialUnavailableReason, Error, ErrorKind, PinSlots, Provider,
    ResourceGuard,
    call::{Cost, Effect, Operation, OperationCx, OperationError},
    credential_fanout::{Bind, ResourceFanoutDriver, ResourceFanoutIndex},
};

/// The credential as the shared store holds it: strict reads and the fan-out
/// see the same head.
struct Credential {
    head: Arc<ScriptedObserver>,
    /// What a projection yields.
    material: Mutex<Result<u64, CredentialSlotResolveError>>,
    projections: AtomicUsize,
}

impl CredentialSlotResolver for Credential {
    fn resolve_slot<'a>(
        &'a self,
        _: &'a TenantScope,
        _: CredentialId,
        _: CredentialKey,
        _: Capabilities,
        _: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<ErasedCredentialGuard, CredentialSlotResolveError>>
                + Send
                + 'a,
        >,
    > {
        self.projections.fetch_add(1, Ordering::SeqCst);
        let resolved = *self.material.lock().unwrap();
        Box::pin(async move { resolved.map(|material| guard(material, 1)) })
    }

    fn as_availability_observer(&self) -> Option<&dyn CredentialAvailabilityObserver> {
        Some(self.head.as_ref())
    }
}

/// A strict resident row bound at material 1, published in a rotation index.
struct Worker {
    manager: Arc<Manager>,
    index: Arc<ResourceFanoutIndex>,
    credential: Arc<Credential>,
}

impl Worker {
    fn new() -> Self {
        let head = ScriptedObserver::answering(seen(1, 1, CredentialAvailability::Available));
        let manager = Arc::new(strict_manager(
            Arc::clone(&head) as Arc<dyn CredentialAvailabilityObserver>,
            &Arc::default(),
        ));
        let resource = resident(&manager);
        bind(&resource.db, credential_id(), 1, 1);
        let index = Arc::new(ResourceFanoutIndex::new());
        manager.attach_rotation_index(&index);
        index.bind_with_context(
            credential_id(),
            Bind {
                resource_key: crate::key_of::<StrictResident>(),
                scope: ScopeLevel::Global,
                slot_name: "db".to_owned(),
                slot_identity: tenant(),
            },
            owner(),
            credential_key(),
        );
        Self {
            manager,
            index,
            credential: Arc::new(Credential {
                head,
                material: Mutex::new(Ok(1)),
                projections: AtomicUsize::new(0),
            }),
        }
    }

    /// Starts the fan-out and lets its first scan pass, so the next one it
    /// would run by itself is half a minute away.
    async fn start_fanout(&self) -> ResourceFanoutDriver {
        let driver = ResourceFanoutDriver::try_spawn(
            Arc::clone(&self.index),
            Arc::clone(&self.manager),
            Some(Arc::clone(&self.credential) as Arc<dyn CredentialSlotResolver>),
            None,
            None,
            Arc::new(|| {}),
        )
        .expect("fan-out starts");
        tokio::time::sleep(Duration::from_millis(10)).await;
        driver
    }

    /// Another process refreshes the credential.
    fn refreshed_elsewhere(&self, resolves: Result<u64, CredentialSlotResolveError>) {
        *self.credential.material.lock().unwrap() = resolves;
        self.credential
            .head
            .answer(seen(2, 1, CredentialAvailability::Available));
    }

    async fn acquire(
        &self,
        options: AcquireOptions,
    ) -> Result<ResourceGuard<StrictResident>, Error> {
        self.manager
            .acquire_for_identity::<StrictResident>(&context(), &options, &tenant())
            .await
    }

    fn installed(&self) -> Option<u64> {
        row::<StrictResident>(&self.manager)
            .resource
            .db
            .material_epoch()
    }
}

fn is_rebinding(error: &Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::CredentialUnavailable {
            reason: CredentialUnavailableReason::Rebinding
        }
    )
}

#[tokio::test(start_paused = true)]
async fn a_refresh_by_another_process_delays_an_acquire_and_ends_no_lease() {
    let worker = Worker::new();
    let _driver = worker.start_fanout().await;
    let running = worker
        .acquire(AcquireOptions::default())
        .await
        .expect("acquire");

    worker.refreshed_elsewhere(Ok(2));
    let started = Instant::now();
    let next = worker
        .acquire(AcquireOptions::default())
        .await
        .expect("the fan-out installs the new material");

    assert!(started.elapsed() < REBIND_JOIN_WAIT);
    assert_eq!(worker.installed(), Some(2));
    assert!(!next.is_closing());
    assert!(!running.is_closing(), "a refresh ends no admitted work");
}

/// Yields the material the call was made with.
#[derive(serde::Serialize, serde::Deserialize)]
struct MaterialInUse;

impl<R: Provider + PinSlots<Pinned = PinnedEpochs>> Operation<R> for MaterialInUse {
    type Output = OwnedEpochs;
    const KEY: &'static str = "test.material";
    const EFFECT: Effect = Effect::Read;

    async fn run(self, cx: &mut OperationCx<'_, R>) -> Result<OwnedEpochs, OperationError> {
        let attempt = cx.attempt(Cost::FREE).await?;
        let pinned = owned_epochs(attempt.credentials());
        attempt.finish(&Ok::<(), OperationError>(())).await;
        Ok(pinned)
    }
}

#[tokio::test(start_paused = true)]
async fn the_handle_of_a_running_turn_goes_on_with_the_new_material() {
    let worker = Worker::new();
    let _driver = worker.start_fanout().await;
    let handle = worker
        .manager
        .handle_for_identity::<StrictResident>(&context(), &tenant())
        .expect("row handle");
    let used = |material| vec![("db".to_owned(), Some(material))];
    assert_eq!(handle.submit(MaterialInUse).await.expect("call"), used(1));

    worker.refreshed_elsewhere(Ok(2));

    assert_eq!(handle.submit(MaterialInUse).await.expect("call"), used(2));
}

/// Nobody would install the material, so waiting for it is pointless.
#[tokio::test(start_paused = true)]
async fn without_a_running_fanout_newer_material_is_refused_at_once() {
    let worker = Worker::new();
    worker.refreshed_elsewhere(Ok(2));
    let started = Instant::now();
    let error = worker
        .acquire(AcquireOptions::default())
        .await
        .expect_err("the row stays behind");
    assert!(is_rebinding(&error), "{error:?}");
    assert_eq!(started.elapsed(), Duration::ZERO);
}

/// The activation of a stored row installs the material before the fan-out
/// could: that ends the wait too, not only the fan-out's next try.
#[tokio::test(start_paused = true)]
async fn an_install_by_an_activation_wakes_the_waiting_acquire() {
    let worker = Worker::new();
    let _driver = worker.start_fanout().await;
    worker.refreshed_elsewhere(Err(CredentialSlotResolveError::Unavailable));
    let key = crate::key_of::<StrictResident>();
    let started = Instant::now();
    let (acquired, ()) = tokio::join!(worker.acquire(AcquireOptions::default()), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let ticket = worker
            .manager
            .credential_gate_ticket(&key, &ScopeLevel::Global, &tenant())
            .expect("ticket");
        let update = worker
            .manager
            .install_credential_row(
                &key,
                &ScopeLevel::Global,
                &tenant(),
                "db",
                ticket,
                guard(2, 1),
            )
            .expect("the activation installs");
        assert_eq!(update, crate::SlotUpdate::Installed);
    });
    drop(acquired.expect("the row holds the new material"));
    assert!(started.elapsed() < Duration::from_millis(100));
}

/// The fan-out's first try may fail or come too early; the waiting unit asks
/// for another one.
#[tokio::test(start_paused = true)]
async fn a_reread_that_failed_is_asked_for_again_within_the_wait() {
    let worker = Worker::new();
    let _driver = worker.start_fanout().await;
    worker.refreshed_elsewhere(Err(CredentialSlotResolveError::Unavailable));
    let (acquired, ()) = tokio::join!(worker.acquire(AcquireOptions::default()), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        worker.refreshed_elsewhere(Ok(2));
    });
    drop(acquired.expect("the second reread installs the material"));
}

/// Many callers meet a credential that does not resolve: each is refused after
/// a bounded wait, and together they do not flood the credential source.
#[tokio::test(start_paused = true)]
async fn material_that_does_not_resolve_is_reread_at_most_once_a_second() {
    let worker = Worker::new();
    let _driver = worker.start_fanout().await;
    worker.refreshed_elsewhere(Err(CredentialSlotResolveError::Unavailable));
    let before = worker.credential.projections.load(Ordering::SeqCst);

    let started = Instant::now();
    let refused =
        futures::future::join_all((0..50).map(|_| worker.acquire(AcquireOptions::default()))).await;

    assert_eq!(started.elapsed(), REBIND_JOIN_WAIT);
    for outcome in refused {
        let error = outcome.expect_err("the row stays behind");
        assert!(is_rebinding(&error), "{error:?}");
    }
    let rereads = worker.credential.projections.load(Ordering::SeqCst) - before;
    assert!((1..=3).contains(&rereads), "{rereads} rereads");
}

#[tokio::test(start_paused = true)]
async fn the_wait_for_new_material_keeps_to_the_callers_deadline() {
    let worker = Worker::new();
    let _driver = worker.start_fanout().await;
    worker.refreshed_elsewhere(Err(CredentialSlotResolveError::Unavailable));
    let budget = Duration::from_millis(100);
    let started = Instant::now();
    // The remaining budget is measured on the real clock.
    let deadline = std::time::Instant::now() + budget;
    let error = worker
        .acquire(AcquireOptions::default().with_deadline(deadline))
        .await
        .expect_err("the row stays behind");
    assert!(started.elapsed() <= budget + Duration::from_millis(1));
    assert!(
        is_rebinding(&error) || matches!(error.kind(), ErrorKind::Backpressure),
        "{error:?}"
    );
}

/// While the fan-out rereads a replaced credential it takes the row out of
/// service. A unit arriving then waits instead of failing.
#[tokio::test(start_paused = true)]
async fn an_acquire_waits_out_the_fanouts_reread_of_the_row() {
    let worker = Worker::new();
    let _driver = worker.start_fanout().await;
    let fenced = row::<StrictResident>(&worker.manager);
    fenced.set_phase(crate::state::ResourcePhase::Initializing);
    let (acquired, ()) = tokio::join!(worker.acquire(AcquireOptions::default()), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        fenced.set_phase(crate::state::ResourcePhase::Ready);
    });
    drop(acquired.expect("the row serves again within the wait"));
}

/// The reading a unit arrived with is old after the wait. What another process
/// recorded meanwhile, which no signal told this one, still refuses the unit.
#[tokio::test(start_paused = true)]
async fn a_block_recorded_during_the_wait_refuses_the_unit() {
    let worker = Worker::new();
    let _driver = worker.start_fanout().await;
    let fenced = row::<StrictResident>(&worker.manager);
    fenced.set_phase(crate::state::ResourcePhase::Initializing);
    let (refused, ()) = tokio::join!(worker.acquire(AcquireOptions::default()), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        worker.credential.head.answer(seen(
            1,
            2,
            CredentialAvailability::Blocked(CredentialBlock::ReauthRequired),
        ));
        fenced.set_phase(crate::state::ResourcePhase::Ready);
    });
    let error = refused.expect_err("the credential needs a new login");
    assert!(
        matches!(
            error.kind(),
            ErrorKind::CredentialUnavailable {
                reason: CredentialUnavailableReason::ReauthRequired
            }
        ),
        "{error:?}"
    );
}

/// Without a fan-out nothing would bring the row back into service.
#[tokio::test(start_paused = true)]
async fn without_a_running_fanout_a_row_out_of_service_refuses_at_once() {
    let worker = Worker::new();
    row::<StrictResident>(&worker.manager).set_phase(crate::state::ResourcePhase::Initializing);
    let started = Instant::now();
    let error = worker
        .acquire(AcquireOptions::default())
        .await
        .expect_err("the row is out of service");
    assert_eq!(error.kind(), &ErrorKind::Backpressure);
    assert_eq!(started.elapsed(), Duration::ZERO);
}
