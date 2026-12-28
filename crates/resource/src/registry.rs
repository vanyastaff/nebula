//! Type-erased registry for managed resources.
//!
//! [`Registry`] stores managed resources indexed by [`ResourceKey`] and
//! [`TypeId`], supporting scope-aware lookup and typed downcasting.

use std::{
    any::{Any, TypeId},
    sync::Arc,
};

use async_trait::async_trait;
use dashmap::DashMap;
use indexmap::IndexMap;
use nebula_core::{ResourceKey, Scope, ScopeLevel};

use crate::{
    context::{ResourceContext, scope_levels_for_acquire},
    dedup::SlotIdentity,
    error::Error,
    options::AcquireOptions,
    resource::Provider,
    runtime::acquire_loop::{AcceptedSlotHook, SlotHookAdmission, SlotHookSettlement},
    runtime::managed::ManagedResource,
    topology_tag::TopologyTag,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectionHookState {
    Pending { epoch: u64, generation: u64 },
    Admitted { epoch: u64, generation: u64 },
}

impl ProjectionHookState {
    pub(crate) fn coordinates(self) -> (u64, u64) {
        match self {
            Self::Pending { epoch, generation } | Self::Admitted { epoch, generation } => {
                (epoch, generation)
            },
        }
    }
}

/// Type-erased trait for managed resources stored in the [`Registry`].
///
/// Every `ManagedResource<R>` implements this trait, allowing the registry
/// to store heterogeneous resource types behind a single `dyn ManagedHandle`.
///
/// This is the crate-private lifecycle authority boundary. Public lookups
/// expose [`ManagedResourceView`] instead, so callers can inspect a row but
/// cannot mutate its phase, dispatch credentials, acquire through erased
/// internals, or start terminal cleanup outside [`Manager`](crate::Manager).
///
/// `#[async_trait]` is applied because lifecycle dispatch goes through
/// `dyn ManagedHandle` at runtime; native async-fn-in-trait (RPITIT)
/// produces associated `Future` types that are not object-safe.
#[async_trait]
pub(crate) trait ManagedHandle: Send + Sync + 'static {
    /// Returns the resource key for this managed resource.
    fn resource_key(&self) -> ResourceKey;

    /// Returns a reference to `self` as `&dyn Any` for downcasting.
    fn as_any_arc(self: Arc<Self>) -> Arc<dyn Any + Send + Sync>;

    /// Returns the concrete `TypeId` used as the secondary index key.
    ///
    /// For real `ManagedResource<R>` this is `TypeId::of::<ManagedResource<R>>()`.
    /// Used by `Registry::register` to scrub stale rows from `type_index`
    /// when an entry is replaced in place (#382).
    fn managed_type_id(&self) -> TypeId;

    /// Lifecycle phase mutation — drives phase transitions on all registered
    /// resources without needing a typed handle, which matters during
    /// graceful shutdown where only the type-erased registry iteration is
    /// available.
    fn set_phase(&self, phase: crate::state::ResourcePhase);

    /// Terminal failure transition.
    ///
    /// Transitions the resource to [`ResourcePhase::Failed`] and records
    /// the supplied typed `kind` + human-readable reason in `last_error`.
    /// Used by `Manager::set_phase_all_failed` so `DrainTimeoutPolicy::Abort`
    /// can signal per-resource failure without needing typed access to each
    /// entry.
    ///
    /// [`ResourcePhase::Failed`]: crate::state::ResourcePhase::Failed
    fn set_failed(&self, kind: crate::error::ErrorKind, reason: &str);

    /// Current lifecycle phase — diagnostic-only; typed callers should prefer
    /// `ManagedResource::status().phase` after a successful downcast.
    fn phase(&self) -> crate::state::ResourcePhase;

    /// Fences publication and cancels this row's maintenance without awaiting.
    fn begin_close(&self);

    /// Aborts still-owned maintenance when terminal cleanup is abandoned.
    fn abort_maintenance(&self);

    /// Joins maintenance and destroys retained entries, not outstanding leases.
    async fn close_retained(self: Arc<Self>) -> Result<(), Error>;

    /// Joins owned maintenance outside cleanup workers to avoid dependency cycles.
    async fn join_maintenance(&self) -> Result<(), Error>;

    /// Topology tag — used by `Manager::{refresh,revoke}_slot` to label
    /// the rotation tracing span without a typed downcast.
    fn topology_tag(&self) -> TopologyTag;

    /// Resource-level taint (credential revoke).
    ///
    /// `Manager::revoke_slot` takes a `ResourceKey`, not a generic `R`, so
    /// it taints through the erased registry view. Forwards to
    /// `ManagedResource::taint`, which sets what the typed `acquire_*`
    /// funnel checks: the `slot` whose credential was revoked.
    fn taint(&self, slot: &str);

    /// The slot whose credential was revoked; `None` while the row is not
    /// tainted.
    fn revoked_slot(&self) -> Option<&str>;

    /// The state of the row's recovery gate; `None` for a row without one.
    fn gate_state(&self) -> Option<crate::GateState>;

    /// Whether credential revoke already fenced this row's refresh admission.
    fn is_tainted(&self) -> bool;

    /// Closes every admission generation of this row, including those held
    /// by outstanding leases. Idempotent. Caller holds `Manager.admission`
    /// (or `&mut Manager`).
    fn retire_admission(&self);

    /// Publishes a successor admission generation for a benign change
    /// (credential install); predecessors stay open. Returns the new
    /// sequence, or `None` once the row is retired. Caller holds
    /// `Manager.admission`.
    fn publish_admission(&self) -> Option<u64>;

    /// The credential gate's current ticket counter. Capture it before
    /// observing a credential; a reopen presenting it is refused once a
    /// suspension landed in between.
    fn credential_gate_epoch(&self) -> u64;

    /// Suspends admission because credential slot `slot` denies use at
    /// `floor`, waking phase waiters when the row becomes suspended. Caller
    /// holds `Manager.admission` and validated `slot` with
    /// [`accepts_credential_slot_name`](Self::accepts_credential_slot_name).
    fn suspend_credential(
        &self,
        slot: &str,
        reason: crate::error::CredentialUnavailableReason,
        floor: crate::runtime::admission::SuspensionFloor,
    ) -> crate::runtime::admission::SuspendTransition;

    /// Records that `slot`'s credential is usable at `observed` given the
    /// projection mark `installed`: reopens a suspended slot (when `ticket`
    /// is still current and `observed` clears its floor) or readmits an
    /// admitting row at a newer use revision. Wakes phase waiters only on a
    /// reopen. Caller holds `Manager.admission` and validated `slot`.
    fn reopen_credential(
        &self,
        slot: &str,
        ticket: u64,
        observed: crate::CredentialObservedAt,
        installed: Option<crate::runtime::admission::UseMark>,
    ) -> crate::runtime::admission::ReopenTransition;

    /// The use revision `slot` admits at: the higher of `installed` and the
    /// last revision a reopen or readmit recorded.
    fn credential_admitted(
        &self,
        _slot: &str,
        installed: Option<crate::runtime::admission::UseMark>,
    ) -> Option<crate::runtime::admission::UseMark> {
        installed
    }

    /// The row's current credential suspension, if any.
    fn credential_suspension(&self) -> Option<crate::state::CredentialSuspension>;

    /// How the row's rate limit is enforced right now (observed on its
    /// limiter; latches once `Provider::create` wraps a client).
    fn rate_limit_profile(&self) -> crate::rate_limit::RateLimitProfile;

    /// How new work on the row is admitted against its bound credentials.
    fn credential_admission_profile(&self) -> crate::CredentialAdmissionProfile;

    /// Woken on every phase, taint, suspension or credential change of this
    /// row.
    fn phase_changed(&self) -> &tokio::sync::Notify;

    /// Credential-revoke epoch bump.
    ///
    /// Bumped in the same synchronous pre-`.await` step as [`Self::taint`].
    /// Forwards to `ManagedResource::bump_revoke_epoch`, which advances the
    /// pooled topology's revoke counter so every pool return-to-idle path
    /// fences an instance authenticated with the revoked credential (a no-op
    /// for single-runtime topologies, which have no idle queue).
    fn bump_revoke_epoch(&self);

    /// Validates `slot` against this row's declared credential slot names.
    ///
    /// `true` only when `slot` matches one of
    /// [`HasCredentialSlots::credential_slot_names`](crate::resource::HasCredentialSlots::credential_slot_names).
    /// Fail-closed: a resource type that declares no credential slots at all
    /// has an empty name list, so this returns `false` for every slot name —
    /// there is no slot to rotate, so no name should ever be accepted.
    ///
    /// Called by `Manager::refresh_slot` / `taint_slot` (and their
    /// `_for_identity` variants — `revoke_slot*` calls `taint_slot*`
    /// internally) before dispatching the rotation hook, so an unknown slot
    /// name is rejected before any author code runs.
    fn accepts_credential_slot_name(&self, slot: &str) -> bool;

    /// Atomic live projection snapshot; missing adapters fail closed.
    fn credential_slot_projection(
        &self,
        _slot: &str,
    ) -> Option<(u64, Option<nebula_credential::CredentialGuardMetadata>)> {
        None
    }

    /// Conditional projection install; missing adapters fail closed.
    fn install_credential_slot_at_generation(
        &self,
        _slot: &str,
        _guard: nebula_credential::ErasedCredentialGuard,
        _expected_generation: u64,
    ) -> Result<crate::SlotUpdate, crate::SlotInstallError> {
        Err(crate::SlotInstallError::ProjectionChanged)
    }

    /// Runs a synchronous callback exactly once while the credential-slot
    /// generation is still current and the concrete slot writer is excluded.
    /// An error means the callback was not invoked.
    fn fence_credential_slot_at_generation(
        &self,
        _slot: &str,
        _expected_generation: u64,
        _fence: &mut dyn FnMut(),
    ) -> Result<(), crate::SlotInstallError> {
        Err(crate::SlotInstallError::ProjectionChanged)
    }

    /// Serializes projected installation with synchronous hook admission.
    fn pending_projection_hooks(
        &self,
    ) -> &parking_lot::Mutex<std::collections::HashMap<String, ProjectionHookState>>;

    /// Whether the row's settings send the credential of `slot` only where
    /// `credential` may go. An install of new material asks first.
    fn check_credential_hosts(
        &self,
        slot: &str,
        credential: &nebula_credential::CredentialGuardMetadata,
    ) -> Result<(), Error>;

    /// The newest use revision of `slot` the row refused because of where its
    /// settings send the credential, while that suspends the row.
    fn credential_refused_for_host(&self, slot: &str)
    -> Option<crate::runtime::admission::UseMark>;

    /// Installs a newer projected credential guard through the concrete
    /// resource's derive-generated slot dispatcher.
    fn install_credential_slot(
        &self,
        slot: &str,
        guard: nebula_credential::ErasedCredentialGuard,
    ) -> Result<crate::SlotUpdate, crate::SlotInstallError>;

    /// Clears and epoch-fences a concrete credential slot.
    fn revoke_credential_slot(
        &self,
        slot: &str,
    ) -> Result<crate::SlotUpdate, crate::SlotInstallError>;

    /// Per-slot refresh dispatch.
    ///
    /// `#[async_trait]` boxes the future for `dyn`-safety. Forwards to
    /// `ManagedResource::dispatch_slot_hook` with `refresh = true`, which
    /// borrows the live runtime per topology and invokes the resource's
    /// `&self` hook.
    ///
    /// # Cancel Safety
    ///
    /// This method is cancel-safe. The resource taint and revoke-epoch bump
    /// are applied synchronously by the caller before this future is polled.
    /// Dropping the returned future after taint leaves the resource
    /// consistently marked as tainted — no partial-taint state is possible
    /// and new acquires remain rejected.
    fn submit_on_refresh(
        self: Arc<Self>,
        slot: &str,
        timeout: std::time::Duration,
        settlement: SlotHookSettlement,
        admission: SlotHookAdmission,
    ) -> Result<AcceptedSlotHook, Error>;

    /// Per-slot revoke dispatch (symmetric to [`Self::submit_on_refresh`];
    /// forwards to `ManagedResource::dispatch_slot_hook` with `refresh = false`).
    ///
    /// # Cancel Safety
    ///
    /// This method is cancel-safe. The resource taint and revoke-epoch bump
    /// are performed synchronously before any `.await` point (in the caller's
    /// `taint_slot_for_identity` phase). Dropping the returned future after
    /// taint leaves the resource consistently marked as tainted — no
    /// partial-taint state is possible, new acquires are still rejected, and
    /// the credential is never silently un-revoked.
    fn submit_on_revoke(
        self: Arc<Self>,
        slot: &str,
        timeout: std::time::Duration,
        settlement: SlotHookSettlement,
        admission: SlotHookAdmission,
    ) -> Result<AcceptedSlotHook, Error>;

    /// Bounded drain of **this resource's own** in-flight acquires.
    ///
    /// Waits on this row's per-resource counter — *not* the manager-wide
    /// `drain_tracker` — so a revoke is isolated from in-flight traffic to
    /// unrelated resources (per-resource revoke deferral).
    /// `Err(outstanding)` carries the counter snapshot at the moment the
    /// timer fired.
    async fn wait_for_in_flight_drain(&self, timeout: std::time::Duration) -> Result<(), u64>;

    /// Current admission phase — advisory snapshot of topology availability.
    ///
    /// Distinct from the lifecycle [`ResourcePhase`](crate::state::ResourcePhase):
    /// a resource can be `Active` (lifecycle) and `Warming` (admission) until
    /// its first connection completes. The authoritative gate is
    /// [`try_reserve_gate`](Self::try_reserve_gate); this value is for
    /// diagnostics and load-balancer hints only.
    fn admission_phase(&self) -> crate::topology::AdmissionPhase;

    /// Sync capacity gate — returns `Ok(())` if a ticket could be taken, or
    /// `Err(Unavailable)` with the typed reason.
    ///
    /// Called by `Manager::acquire_any` before the async acquire dispatch to
    /// reject callers early when the topology is saturated, warming, recovering,
    /// or tainted. The ticket produced internally is dropped immediately; this
    /// method is purely a yes/no gate with a typed reason.
    ///
    /// # Errors
    ///
    /// Returns [`Unavailable`](crate::topology::Unavailable) with the typed
    /// reason (saturated / warming / recovering / tainted) when no ticket
    /// could be reserved right now.
    fn try_reserve_gate(&self) -> Result<(), crate::topology::Unavailable>;

    /// Optional load snapshot (saturation in `0.0..=1.0`, etc.).
    fn admission_load(&self) -> Option<crate::topology::Load>;

    /// Type-erased acquire for this row.
    ///
    /// Called by `Manager::acquire_any` after the single registry scope
    /// walk resolves this row; the implementation downcasts `self` to the
    /// concrete `ManagedResource<R>` and dispatches into the topology
    /// pipeline. Receives `Arc<crate::Manager>` because `ManagedResource<R>`
    /// does not own the manager; the manager passes a clone of itself.
    async fn acquire(
        self: Arc<Self>,
        mgr: Arc<crate::manager::Manager>,
        ctx: ResourceContext,
        opts: AcquireOptions,
    ) -> Result<Box<dyn Any + Send + Sync>, Error>;

    /// Type-erased row facade for this row: a boxed
    /// [`ResourceHandle<R>`](crate::call::ResourceHandle) whose units inherit
    /// `scope`.
    ///
    /// Called by `Manager::handle_any` after the single registry scope
    /// walk resolved this row. Checks out nothing: a tainted row is refused
    /// `Revoked`, anything else is the attempts' to refuse. A handle that
    /// is no `ManagedResource<R>` serves no managed rows.
    fn resource_handle_any(
        self: Arc<Self>,
        _link: crate::manager::AcquireLink,
        _ctx: &ResourceContext,
        _scope: crate::call::UnitScope,
    ) -> Result<Box<dyn Any + Send + Sync>, Error> {
        Err(Error::permanent(format!(
            "{}: this row serves no managed rows",
            self.resource_key()
        )))
    }
}

#[async_trait]
impl<R> ManagedHandle for ManagedResource<R>
where
    R: Provider + Send + Sync + 'static,
    R::Topology: crate::topology::Topology<R>,
{
    fn resource_key(&self) -> ResourceKey {
        crate::key_of::<R>()
    }

    fn begin_close(&self) {
        ManagedResource::begin_close(self);
    }

    fn abort_maintenance(&self) {
        ManagedResource::abort_maintenance(self);
    }

    async fn close_retained(self: Arc<Self>) -> Result<(), Error> {
        ManagedResource::close_retained(&self).await
    }

    async fn join_maintenance(&self) -> Result<(), Error> {
        ManagedResource::join_maintenance(self).await
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn managed_type_id(&self) -> TypeId {
        TypeId::of::<ManagedResource<R>>()
    }

    fn set_phase(&self, phase: crate::state::ResourcePhase) {
        ManagedResource::set_phase(self, phase);
    }

    fn set_failed(&self, kind: crate::error::ErrorKind, reason: &str) {
        ManagedResource::set_failed(self, kind, reason.to_owned());
    }

    fn phase(&self) -> crate::state::ResourcePhase {
        self.status().phase
    }

    fn topology_tag(&self) -> TopologyTag {
        ManagedResource::topology_tag(self)
    }

    fn taint(&self, slot: &str) {
        ManagedResource::taint(self, slot);
    }

    fn revoked_slot(&self) -> Option<&str> {
        self.revoked_slot.get().map(String::as_str)
    }

    fn gate_state(&self) -> Option<crate::GateState> {
        self.recovery_gate.as_ref().map(|gate| gate.state())
    }

    fn bump_revoke_epoch(&self) {
        ManagedResource::bump_revoke_epoch(self);
    }

    fn is_tainted(&self) -> bool {
        ManagedResource::is_tainted(self)
    }

    fn retire_admission(&self) {
        self.admission.retire();
    }

    fn publish_admission(&self) -> Option<u64> {
        self.admission.publish().map(|generation| generation.seq())
    }

    fn credential_gate_epoch(&self) -> u64 {
        self.admission.gate_epoch()
    }

    fn suspend_credential(
        &self,
        slot: &str,
        reason: crate::error::CredentialUnavailableReason,
        floor: crate::runtime::admission::SuspensionFloor,
    ) -> crate::runtime::admission::SuspendTransition {
        let transition = self.admission.suspend(slot, reason, floor);
        if matches!(
            transition,
            crate::runtime::admission::SuspendTransition::Suspended { .. }
        ) {
            self.phase_changed.notify_waiters();
            // As a taint does: an acquire that waits for the previous instance
            // to close is refused now, not when that close ends.
            self.sole_instance.wake_waiting();
        }
        transition
    }

    fn reopen_credential(
        &self,
        slot: &str,
        ticket: u64,
        observed: crate::CredentialObservedAt,
        installed: Option<crate::runtime::admission::UseMark>,
    ) -> crate::runtime::admission::ReopenTransition {
        let transition = self.admission.reopen(slot, ticket, observed, installed);
        // A readmission changes no phase: the row admitted all along.
        if matches!(
            transition,
            crate::runtime::admission::ReopenTransition::Reopened { .. }
        ) {
            self.phase_changed.notify_waiters();
        }
        transition
    }

    fn credential_admitted(
        &self,
        slot: &str,
        installed: Option<crate::runtime::admission::UseMark>,
    ) -> Option<crate::runtime::admission::UseMark> {
        self.admission.admitted(slot, installed)
    }

    fn credential_suspension(&self) -> Option<crate::state::CredentialSuspension> {
        self.admission.suspension()
    }

    fn rate_limit_profile(&self) -> crate::rate_limit::RateLimitProfile {
        self.rate_limiter.profile()
    }

    fn credential_admission_profile(&self) -> crate::CredentialAdmissionProfile {
        ManagedResource::credential_admission_profile(self)
    }

    fn phase_changed(&self) -> &tokio::sync::Notify {
        &self.phase_changed
    }

    fn accepts_credential_slot_name(&self, slot: &str) -> bool {
        R::credential_slot_names().contains(&slot)
    }

    fn credential_slot_projection(
        &self,
        slot: &str,
    ) -> Option<(u64, Option<nebula_credential::CredentialGuardMetadata>)> {
        self.resource.credential_slot_projection(slot)
    }

    fn install_credential_slot_at_generation(
        &self,
        slot: &str,
        guard: nebula_credential::ErasedCredentialGuard,
        expected_generation: u64,
    ) -> Result<crate::SlotUpdate, crate::SlotInstallError> {
        self.resource
            .install_credential_slot_at_generation(slot, guard, expected_generation)
    }

    fn fence_credential_slot_at_generation(
        &self,
        slot: &str,
        expected_generation: u64,
        fence: &mut dyn FnMut(),
    ) -> Result<(), crate::SlotInstallError> {
        self.resource
            .fence_credential_slot_at_generation(slot, expected_generation, fence)
    }

    fn pending_projection_hooks(
        &self,
    ) -> &parking_lot::Mutex<std::collections::HashMap<String, ProjectionHookState>> {
        &self.pending_projection_hooks
    }

    fn check_credential_hosts(
        &self,
        slot: &str,
        credential: &nebula_credential::CredentialGuardMetadata,
    ) -> Result<(), Error> {
        crate::credential_hosts::check::<R>(&self.config(), slot, credential)
    }

    fn credential_refused_for_host(
        &self,
        slot: &str,
    ) -> Option<crate::runtime::admission::UseMark> {
        self.admission.refused_for_host(slot)
    }

    fn install_credential_slot(
        &self,
        slot: &str,
        guard: nebula_credential::ErasedCredentialGuard,
    ) -> Result<crate::SlotUpdate, crate::SlotInstallError> {
        self.resource.install_credential_slot(slot, guard)
    }

    fn revoke_credential_slot(
        &self,
        slot: &str,
    ) -> Result<crate::SlotUpdate, crate::SlotInstallError> {
        self.resource.revoke_credential_slot(slot)
    }

    fn submit_on_refresh(
        self: Arc<Self>,
        slot: &str,
        timeout: std::time::Duration,
        settlement: SlotHookSettlement,
        admission: SlotHookAdmission,
    ) -> Result<AcceptedSlotHook, Error> {
        self.submit_slot_hook(slot, true, timeout, settlement, admission)
    }

    fn submit_on_revoke(
        self: Arc<Self>,
        slot: &str,
        timeout: std::time::Duration,
        settlement: SlotHookSettlement,
        admission: SlotHookAdmission,
    ) -> Result<AcceptedSlotHook, Error> {
        self.submit_slot_hook(slot, false, timeout, settlement, admission)
    }

    async fn wait_for_in_flight_drain(&self, timeout: std::time::Duration) -> Result<(), u64> {
        ManagedResource::wait_for_in_flight_drain(self, timeout).await
    }

    fn admission_phase(&self) -> crate::topology::AdmissionPhase {
        ManagedResource::admission_phase(self)
    }

    fn try_reserve_gate(&self) -> Result<(), crate::topology::Unavailable> {
        ManagedResource::try_reserve_gate(self)
    }

    fn admission_load(&self) -> Option<crate::topology::Load> {
        ManagedResource::admission_load(self)
    }

    async fn acquire(
        self: Arc<Self>,
        mgr: Arc<crate::manager::Manager>,
        ctx: ResourceContext,
        opts: AcquireOptions,
    ) -> Result<Box<dyn Any + Send + Sync>, Error> {
        // Single monomorphic acquire path: run the framework acquire loop
        // (`ManagedResource::run_acquire_loop`), producing a typed
        // `ResourceGuard<R>`, then box it for the erased caller.
        // `Manager::run_acquire` owns the resilience-gate + drain bookkeeping +
        // post-taint re-check; the dispatch closure runs the framework loop.
        let guard = mgr
            .clone()
            .run_acquire_dispatch::<R>(self, &ctx, &opts)
            .await?;
        Ok(Box::new(guard) as Box<dyn Any + Send + Sync>)
    }

    fn resource_handle_any(
        self: Arc<Self>,
        link: crate::manager::AcquireLink,
        ctx: &ResourceContext,
        scope: crate::call::UnitScope,
    ) -> Result<Box<dyn Any + Send + Sync>, Error> {
        let managed = crate::manager::Manager::taint_gate::<R>(self)?;
        let row = crate::call::ResourceHandle::new(managed, link, ctx).with_unit_scope(scope);
        Ok(Box::new(row) as Box<dyn Any + Send + Sync>)
    }
}

/// Read-only diagnostic view of a registered managed resource.
///
/// Registry and manager lookup APIs return this capability instead of the
/// crate-private lifecycle handle. The view deliberately exposes snapshots
/// only: lifecycle mutation, credential dispatch, erased acquire, draining,
/// and terminal cleanup remain owned by [`Manager`](crate::Manager).
#[derive(Clone)]
pub struct ManagedResourceView {
    managed: Arc<dyn ManagedHandle>,
}

impl ManagedResourceView {
    fn new(managed: Arc<dyn ManagedHandle>) -> Self {
        Self { managed }
    }

    /// Returns the stable key of the registered resource.
    pub fn resource_key(&self) -> ResourceKey {
        self.managed.resource_key()
    }

    /// Returns the current lifecycle phase snapshot.
    pub fn phase(&self) -> crate::state::ResourcePhase {
        self.managed.phase()
    }

    /// Returns the resource's topology kind.
    pub fn topology_tag(&self) -> TopologyTag {
        self.managed.topology_tag()
    }

    /// Returns the current advisory admission phase snapshot.
    pub fn admission_phase(&self) -> crate::topology::AdmissionPhase {
        self.managed.admission_phase()
    }

    /// Returns the current advisory load snapshot when the topology reports one.
    pub fn admission_load(&self) -> Option<crate::topology::Load> {
        self.managed.admission_load()
    }

    /// Returns the bound credential slots currently suspending this row, or
    /// `None` when it admits work. A suspended row refuses acquires even
    /// while its [`phase`](Self::phase) accepts them.
    pub fn credential_suspension(&self) -> Option<crate::state::CredentialSuspension> {
        self.managed.credential_suspension()
    }

    /// Returns the slot whose credential was revoked or deleted, the first
    /// one if several were. Such a row refuses every acquire for good,
    /// whatever its [`phase`](Self::phase); only registering it again replaces
    /// it.
    pub fn revoked_credential_slot(&self) -> Option<&str> {
        self.managed.revoked_slot()
    }

    /// Returns the state of the row's
    /// [recovery gate](crate::recovery::gate), or `None` when it has none.
    /// Any state but [`GateState::Idle`](crate::GateState::Idle) means that the
    /// service did not answer the last calls and that new ones are held back,
    /// whatever the row's [`phase`](Self::phase).
    pub fn gate_state(&self) -> Option<crate::GateState> {
        self.managed.gate_state()
    }

    /// Returns where the credential installed in `slot` was read: its
    /// material epoch and use revision. `None` when the slot holds none (never
    /// bound, or revoked) or the resource does not declare it.
    ///
    /// This is what the row works with. A caller that observed the credential
    /// elsewhere compares with it to tell whether the row is behind.
    pub fn installed_credential(&self, slot: &str) -> Option<crate::CredentialObservedAt> {
        let (_generation, metadata) = self.managed.credential_slot_projection(slot)?;
        metadata.as_ref().map(crate::CredentialObservedAt::from)
    }

    /// Returns how the row's rate limit is enforced right now. A row whose
    /// instance has not been created yet reports the profile it has before
    /// `Provider::create` wraps a client; see
    /// [`RateLimitProfile`](crate::rate_limit::RateLimitProfile).
    pub fn rate_limit_profile(&self) -> crate::rate_limit::RateLimitProfile {
        self.managed.rate_limit_profile()
    }

    /// Returns how new work on the row is admitted against its bound
    /// credentials; see
    /// [`CredentialAdmissionProfile`](crate::CredentialAdmissionProfile).
    pub fn credential_admission_profile(&self) -> crate::CredentialAdmissionProfile {
        self.managed.credential_admission_profile()
    }
}

impl std::fmt::Debug for ManagedResourceView {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ManagedResourceView")
            .field("resource_key", &self.resource_key())
            .field("phase", &self.phase())
            .field("topology_tag", &self.topology_tag())
            .field("admission_phase", &self.admission_phase())
            .field("credential_suspension", &self.credential_suspension())
            .field("revoked_credential_slot", &self.revoked_credential_slot())
            .field("rate_limit_profile", &self.rate_limit_profile())
            .field(
                "credential_admission_profile",
                &self.credential_admission_profile(),
            )
            .field("admission_load", &self.admission_load())
            .finish()
    }
}

/// Outcome of an **identity-agnostic** registry lookup.
///
/// The `Ambiguous` arm is the security-relevant one: when a caller that
/// does not know the resolved slot identity asks for `(key, scope)` and
/// more than one credential row exists there, the registry refuses to pick
/// one (which would alias one tenant's runtime to another). Callers map
/// `Ambiguous` to a typed deny-by-default error — fail closed, never bleed.
///
/// The slot-identity-pinned [`Registry::get_for`] lookup returns
/// [`PinnedLookup`] instead — a 2-variant type with **no
/// `Ambiguous`** arm, because a resolved [`SlotIdentity`] addresses exactly
/// one row by construction, so ambiguity is unrepresentable there rather
/// than a runtime branch a caller could mis-handle.
#[non_exhaustive]
pub enum LookupOutcome {
    /// Exactly one row matched — exposed through a read-only diagnostic view.
    Found(ManagedResourceView),
    /// No row matched the key/scope.
    NotFound,
    /// Multiple distinct credential rows exist for the resolved
    /// `(key, scope)` and the caller supplied no slot identity to
    /// disambiguate. Returns the number of competing rows for diagnostics.
    Ambiguous {
        /// How many distinct credential rows competed.
        rows: usize,
    },
}

/// Outcome of a **slot-identity-pinned** registry lookup.
///
/// A resolved [`SlotIdentity`] pins exactly one `(scope, slot_identity)`
/// row, so a pinned lookup is unambiguous *by construction*: a caller that
/// resolved tenant A's credential can only ever reach tenant A's row, never
/// tenant B's, and never "more than one matched". There is therefore **no
/// `Ambiguous` variant** — the cross-tenant-bleed failure mode the
/// identity-agnostic [`LookupOutcome::Ambiguous`] guards against cannot
/// occur on this path, so it is made type-unrepresentable rather than a
/// runtime arm that downstream code must remember to fail closed on. An
/// unknown pin is [`PinnedLookup::NotFound`] (never an accidental alias to
/// a different tenant's row).
#[non_exhaustive]
pub enum PinnedLookup {
    /// Exactly one row matched the pinned `(scope, slot_identity)`, exposed
    /// through a read-only diagnostic view.
    Found(ManagedResourceView),
    /// No row matched the key/scope/identity. Never an alias to another
    /// resolved credential's row.
    NotFound,
}

pub(crate) enum HandleLookupOutcome {
    Found(Arc<dyn ManagedHandle>),
    NotFound,
    Ambiguous { rows: usize },
}

impl HandleLookupOutcome {
    fn into_public(self) -> LookupOutcome {
        match self {
            Self::Found(managed) => LookupOutcome::Found(ManagedResourceView::new(managed)),
            Self::NotFound => LookupOutcome::NotFound,
            Self::Ambiguous { rows } => LookupOutcome::Ambiguous { rows },
        }
    }
}

pub(crate) enum PinnedHandleLookup {
    Found(Arc<dyn ManagedHandle>),
    NotFound,
}

impl PinnedHandleLookup {
    fn into_public(self) -> PinnedLookup {
        match self {
            Self::Found(managed) => PinnedLookup::Found(ManagedResourceView::new(managed)),
            Self::NotFound => PinnedLookup::NotFound,
        }
    }
}

/// Outcome of a registry acquire lookup (same semantics as [`LookupOutcome`]).
pub(crate) enum AcquireLookupOutcome {
    /// Exactly one row matched — the already-resolved [`ManagedHandle`].
    ///
    /// The row is read from the same [`RegistryEntry`] in one scope walk so
    /// `acquire_any` downcasts it directly without re-walking the `DashMap`
    /// at the matched scope: one resolution, not two.
    Found {
        /// The managed-resource row resolved by this single scope walk.
        managed: Arc<dyn ManagedHandle>,
    },
    /// No row matched the key/scope/identity.
    NotFound,
    /// More than one row at the resolved scope without a slot identity pin.
    Ambiguous {
        /// How many distinct credential rows competed.
        rows: usize,
    },
}

/// A single entry in the registry, associating a `(scope, slot_identity)`
/// row with a managed resource. The scope half of the identity is the
/// [`ScopeRows`] map key the entry is stored under. This is a technical lookup identity, not a
/// tenant-authorization proof or permission to share a physical runtime.
///
/// `slot_identity` is the resolved per-slot credential identity (see
/// [`SlotIdentity`]). Two registrations at the same key + scope but a
/// *different* `slot_identity` are distinct rows with distinct runtimes.
/// This prevents differently bound rows from aliasing. Equality is
/// exact and structural ([`SlotIdentity`] derives `Eq`), so two distinct
/// resolved binding sets can never collapse onto one row.
struct RegistryEntry {
    slot_identity: SlotIdentity,
    managed: Arc<dyn ManagedHandle>,
}

/// Rows under one [`ResourceKey`], grouped by exact [`ScopeLevel`].
///
/// Every lookup resolves one scope level at a time, so grouping makes each
/// level an O(1) map probe plus a scan of that level's slot identities,
/// instead of a scan across every tenant's rows under the key. `IndexMap`
/// keeps first-registration order for whole-key snapshots (shutdown,
/// removal) deterministic.
type ScopeRows = IndexMap<ScopeLevel, Vec<RegistryEntry>>;

/// Rows registered at exactly `scope` (empty when none).
fn rows_at<'a>(rows: &'a ScopeRows, scope: &ScopeLevel) -> &'a [RegistryEntry] {
    rows.get(scope).map_or(&[], Vec::as_slice)
}

enum ScopeFind {
    Hit { managed: Arc<dyn ManagedHandle> },
    NotFound,
    Ambiguous { rows: usize },
}

/// Result of a **pinned** scope lookup.
///
/// Deliberately 2-variant: a resolved [`SlotIdentity`] pins exactly one
/// `(scope, slot_identity)` row, so "more than one matched" is not a
/// reachable state on the pinned path — there is no `Ambiguous` variant to
/// forget to fail closed on. This is the type-level half of the
/// [`PinnedLookup`] guarantee.
enum PinnedFind {
    Hit { managed: Arc<dyn ManagedHandle> },
    NotFound,
}

/// Type-erased storage for all registered resources.
///
/// Provides two lookup paths:
/// - **By key + scope**: `get()` finds the best-matching entry for a given [`ResourceKey`] and
///   [`ScopeLevel`].
/// - **By type**: `get_typed()` uses a secondary [`TypeId`] index to select only rows of the
///   requested provider type.
pub struct Registry {
    /// Primary index: ResourceKey -> rows grouped by scope.
    entries: DashMap<ResourceKey, ScopeRows>,
    /// Secondary index: TypeId -> ResourceKey (for typed lookup).
    type_index: DashMap<TypeId, ResourceKey>,
}

/// Atomic result of registry insertion plus replacement admission.
pub(crate) enum RegistrationOutcome<T> {
    Inserted,
    Replaced {
        displaced: Arc<dyn ManagedHandle>,
        admission: T,
    },
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry")
            .field("keys", &self.entries.len())
            .finish()
    }
}

impl Registry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self {
            entries: DashMap::new(),
            type_index: DashMap::new(),
        }
    }

    /// Registers a managed resource under the given key, type, scope, and
    /// resolved slot identity.
    ///
    /// An entry is replaced in place **only** when an existing row matches
    /// the same `(scope, slot_identity)`. A registration at the same
    /// `(key, scope)` but a *different* `slot_identity` (i.e. a different
    /// resolved per-slot credential) is appended as a **distinct** row with
    /// its own runtime — it does not overwrite a differently bound row.
    /// Equal slot identities do not prove equal tenant authority: this
    /// internal registry does not authorize cross-tenant sharing.
    #[cfg(test)]
    pub(crate) fn register(
        &self,
        key: ResourceKey,
        type_id: TypeId,
        scope: ScopeLevel,
        slot_identity: SlotIdentity,
        managed: Arc<dyn ManagedHandle>,
    ) -> Option<Arc<dyn ManagedHandle>> {
        match self.register_admitted(key, type_id, scope, slot_identity, managed, || {
            Ok::<(), std::convert::Infallible>(())
        }) {
            Ok(RegistrationOutcome::Inserted) => None,
            Ok(RegistrationOutcome::Replaced { displaced, .. }) => Some(displaced),
            Err(never) => match never {},
        }
    }

    /// Registers a row after running `before_replace` immediately before an
    /// exact-identity replacement.
    ///
    /// An admission failure leaves the prior row untouched. Insertion of a
    /// brand-new identity never invokes the callback.
    pub(crate) fn register_admitted<T, E>(
        &self,
        key: ResourceKey,
        type_id: TypeId,
        scope: ScopeLevel,
        slot_identity: SlotIdentity,
        managed: Arc<dyn ManagedHandle>,
        before_replace: impl FnOnce() -> Result<T, E>,
    ) -> Result<RegistrationOutcome<T>, E> {
        // Lock order is **strictly one-way**: `entries → (release) → type_index`.
        //
        // `get_typed` takes the `type_index` shard read lock first and only
        // then touches `entries`. If `register` ever held both dashmap
        // shards simultaneously in the opposite order, two concurrent
        // callers (one here, one in `get_typed`) could each be waiting on
        // the shard the other already holds — a classic lock-ordering
        // reversal. We prevent that by doing all `entries` work in a
        // scoped block, dropping the guard, and only *then* touching
        // `type_index`.
        //
        // #382 nuance: it's not enough to compare the replaced entry's
        // prior `TypeId` to the new one. If *another* scope under the
        // same key still holds a `ManagedResource<OldR>` instance, we
        // must NOT remove `OldR -> key` from `type_index` — doing so
        // would break `get_typed::<OldR>` for that other scope. So we
        // scan the rest of the entries while still holding the guard
        // and only mark the stale row for removal if nobody else uses
        // it.
        let mut replacement = None;
        let stale_type_id = {
            let mut rows = self.entries.entry(key.clone()).or_default();

            // Row identity is `(scope, slot_identity)` — NOT `scope` alone.
            // A registration that resolved a different credential
            // (different `slot_identity`) at the same `(key, scope)` must
            // NOT replace the existing tenant's row; it becomes a separate
            // row with its own runtime.
            let at_scope = rows.entry(scope).or_default();
            if let Some(pos) = at_scope
                .iter()
                .position(|e| e.slot_identity == slot_identity)
            {
                let admission = before_replace()?;
                let prev_type_id = at_scope[pos].managed.managed_type_id();
                let previous = std::mem::replace(
                    &mut at_scope[pos],
                    RegistryEntry {
                        slot_identity,
                        managed,
                    },
                );
                replacement = Some((previous.managed, admission));

                if prev_type_id != type_id
                    && !rows
                        .values()
                        .flatten()
                        .any(|e| e.managed.managed_type_id() == prev_type_id)
                {
                    Some(prev_type_id)
                } else {
                    None
                }
            } else {
                at_scope.push(RegistryEntry {
                    slot_identity,
                    managed,
                });
                None
            }
            // entries guard drops here.
        };

        if let Some(stale) = stale_type_id {
            self.type_index.remove_if(&stale, |_, k| k == &key);
        }
        self.type_index.insert(type_id, key);
        Ok(match replacement {
            Some((displaced, admission)) => RegistrationOutcome::Replaced {
                displaced,
                admission,
            },
            None => RegistrationOutcome::Inserted,
        })
    }

    /// Revalidates the exact pinned row under the manager lifecycle admission lock.
    pub(crate) fn contains_managed(
        &self,
        key: &ResourceKey,
        managed: &Arc<dyn ManagedHandle>,
    ) -> bool {
        self.entries.get(key).is_some_and(|rows| {
            rows.values()
                .flatten()
                .any(|entry| Arc::ptr_eq(&entry.managed, managed))
        })
    }

    /// Reports whether registration would replace the exact row identity.
    ///
    /// Callers that need to reserve bounded retirement capacity use this
    /// while holding their outer admission lock, then invoke `insert`
    /// under the same lock. The predicate intentionally matches
    /// `register`'s replacement predicate exactly.
    pub(crate) fn contains_row(
        &self,
        key: &ResourceKey,
        scope: &ScopeLevel,
        slot_identity: &SlotIdentity,
    ) -> bool {
        self.entries.get(key).is_some_and(|rows| {
            rows_at(&rows, scope)
                .iter()
                .any(|entry| entry.slot_identity == *slot_identity)
        })
    }

    /// Looks up a managed resource by key and scope (slot-identity
    /// agnostic).
    ///
    /// Returns the entry whose scope matches `scope` exactly, falling back
    /// to [`ScopeLevel::Global`]. This path does **not** know the resolved
    /// slot identity, so it is **fail-closed on ambiguity**: if more than
    /// one credential row exists for the resolved scope it returns
    /// [`LookupOutcome::Ambiguous`] rather than silently picking one (which
    /// would be a cross-tenant bleed). Callers that know the resolved slot
    /// identity must use [`get_for`](Self::get_for).
    ///
    /// Untyped: returns a read-only view without a concrete-type constraint.
    /// [`get_typed`](Self::get_typed)
    /// goes through the same shared private core with the concrete-type
    /// filter so a sibling type sharing the resolved [`ResourceKey`] cannot
    /// mask a correctly-typed row.
    pub fn get(&self, key: &ResourceKey, scope: &ScopeLevel) -> LookupOutcome {
        self.get_handle(key, scope).into_public()
    }

    pub(crate) fn get_handle(&self, key: &ResourceKey, scope: &ScopeLevel) -> HandleLookupOutcome {
        self.get_inner(key, scope, None)
    }

    /// Shared identity-agnostic lookup core.
    ///
    /// `concrete_type` carries the optional concrete-type constraint:
    /// `Some(TypeId::of::<ManagedResource<R>>())` for the typed entry point
    /// [`get_typed`](Self::get_typed) (so a sibling-typed row sharing the
    /// resolved [`ResourceKey`] is skipped instead of returned and then
    /// `downcast`-failed, which would surface as a spurious `NotFound`
    /// masking a correctly-typed row at an ancestor/Global scope), `None`
    /// for the untyped [`get`](Self::get) callers. The
    /// fail-closed-on-ambiguity contract is unchanged:
    /// two same-type rows the caller cannot disambiguate still report
    /// [`LookupOutcome::Ambiguous`].
    fn get_inner(
        &self,
        key: &ResourceKey,
        scope: &ScopeLevel,
        concrete_type: Option<TypeId>,
    ) -> HandleLookupOutcome {
        let Some(entries) = self.entries.get(key) else {
            return HandleLookupOutcome::NotFound;
        };
        match Self::find_in_entries(&entries, scope, None, concrete_type) {
            ScopeFind::Hit { managed, .. } => HandleLookupOutcome::Found(managed),
            ScopeFind::NotFound => HandleLookupOutcome::NotFound,
            ScopeFind::Ambiguous { rows } => HandleLookupOutcome::Ambiguous { rows },
        }
    }

    /// Looks up the erased acquire hook for `(key, scope bag, slot_identity)`.
    ///
    /// Walks [`scope_levels_for_acquire`] from most specific to Global so
    /// org/workspace rows remain visible under execution-scoped contexts.
    ///
    /// Returns the 3-variant [`AcquireLookupOutcome`] (it **keeps**
    /// `Ambiguous`): with [`SlotIdentity::Unbound`] this walk is the
    /// identity-agnostic acquire path, so two competing rows at a level
    /// must still fail closed rather than alias one tenant's runtime. A
    /// non-`Unbound` identity pins exactly one row and cannot be ambiguous,
    /// but the variant stays because the same method serves the
    /// agnostic-`Unbound` callers.
    pub(crate) fn get_acquire_for(
        &self,
        key: &ResourceKey,
        scope: &Scope,
        slot_identity: &SlotIdentity,
    ) -> AcquireLookupOutcome {
        let Some(entries) = self.entries.get(key) else {
            return AcquireLookupOutcome::NotFound;
        };
        for level in scope_levels_for_acquire(scope) {
            // Acquire path: keyed only by `ResourceKey` (no concrete `R`),
            // so no concrete-type constraint — `None`.
            match Self::find_at_exact_scope(&entries, &level, Some(slot_identity), None) {
                ScopeFind::Hit { managed } => {
                    // `managed` came from one scope walk — carry the row out
                    // so `acquire_any` calls `managed.acquire(...)` directly
                    // instead of re-walking the `DashMap` at `level`.
                    return AcquireLookupOutcome::Found { managed };
                },
                ScopeFind::Ambiguous { rows } => {
                    return AcquireLookupOutcome::Ambiguous { rows };
                },
                ScopeFind::NotFound => {
                    if slot_identity.is_unbound()
                        && Self::scope_has_cred_bound_rows_without_unbound(&entries, &level, None)
                    {
                        return AcquireLookupOutcome::NotFound;
                    }
                    continue;
                },
            }
        }
        AcquireLookupOutcome::NotFound
    }

    /// Typed managed-resource lookup for acquire paths, pinned to a resolved
    /// slot identity.
    ///
    /// Walks [`scope_levels_for_acquire`] with the pinned finder at each
    /// level (no within-level Global fallback). Matches
    /// [`get_acquire_for`](Self::get_acquire_for) so the erased hook and
    /// typed row cannot diverge when Global and ancestor-scoped rows
    /// coexist. Returns the crate-private operational handle outcome (no
    /// `Ambiguous`): a resolved identity pins exactly one row.
    ///
    /// Constrained to the concrete `ManagedResource<R>`: `type_index` only
    /// proves the resolved [`ResourceKey`], and distinct types can share
    /// one key, so a `(scope, slot_identity)` row of a *sibling* type is
    /// skipped (the scope walk continues) instead of returned and then
    /// failing the caller's `downcast` — which would otherwise short-circuit
    /// to `NotFound` and hide a correctly-typed row at an ancestor scope.
    pub(crate) fn get_typed_for_acquire<R: Provider>(
        &self,
        scope: &Scope,
        slot_identity: &SlotIdentity,
    ) -> PinnedHandleLookup {
        let type_id = TypeId::of::<ManagedResource<R>>();
        let Some(key) = self.type_index.get(&type_id) else {
            return PinnedHandleLookup::NotFound;
        };
        let Some(entries) = self.entries.get(&*key) else {
            return PinnedHandleLookup::NotFound;
        };
        for level in scope_levels_for_acquire(scope) {
            match Self::find_pinned_at_exact_scope(&entries, &level, slot_identity, Some(type_id)) {
                PinnedFind::Hit { managed, .. } => return PinnedHandleLookup::Found(managed),
                PinnedFind::NotFound => {
                    if slot_identity.is_unbound()
                        && Self::scope_has_cred_bound_rows_without_unbound(
                            &entries,
                            &level,
                            Some(type_id),
                        )
                    {
                        return PinnedHandleLookup::NotFound;
                    }
                    continue;
                },
            }
        }
        PinnedHandleLookup::NotFound
    }

    /// [`get_typed_for_acquire`](Self::get_typed_for_acquire) without a
    /// resolved slot identity (fail-closed on ambiguity at each level).
    ///
    /// Keeps the 3-variant [`LookupOutcome`]: this is the identity-agnostic
    /// acquire walk, so it must still report `Ambiguous`.
    ///
    /// Constrained to the concrete `ManagedResource<R>`: `type_index` only
    /// proves the resolved [`ResourceKey`], and distinct types can share one
    /// key, so a sibling-typed row at an exact scope is skipped (the scope
    /// walk continues) instead of returned and then `downcast`-failed —
    /// without the filter that masks a correctly-typed ancestor/Global row.
    pub(crate) fn get_typed_for_acquire_scope<R: Provider>(
        &self,
        scope: &Scope,
    ) -> HandleLookupOutcome {
        let type_id = TypeId::of::<ManagedResource<R>>();
        let Some(key) = self.type_index.get(&type_id) else {
            return HandleLookupOutcome::NotFound;
        };
        let Some(entries) = self.entries.get(&*key) else {
            return HandleLookupOutcome::NotFound;
        };
        for level in scope_levels_for_acquire(scope) {
            match Self::find_at_exact_scope(&entries, &level, None, Some(type_id)) {
                ScopeFind::Hit { managed, .. } => return HandleLookupOutcome::Found(managed),
                ScopeFind::Ambiguous { rows } => return HandleLookupOutcome::Ambiguous { rows },
                ScopeFind::NotFound => continue,
            }
        }
        HandleLookupOutcome::NotFound
    }

    /// At `level`, cred-bound rows exist but the caller asked for the
    /// [`SlotIdentity::Unbound`] (no-resolved-slots) row.
    ///
    /// When `concrete_type` is `Some`, only rows of that concrete type
    /// count: a cred-bound row of a *sibling* type sharing the resolved
    /// [`ResourceKey`] must not block the `Unbound` lookup of the requested
    /// type from falling through to an ancestor/Global row (it is not a
    /// competing row for *this* type). `None` keeps the
    /// identity-agnostic-key semantics for untyped callers.
    fn scope_has_cred_bound_rows_without_unbound(
        entries: &ScopeRows,
        level: &ScopeLevel,
        concrete_type: Option<TypeId>,
    ) -> bool {
        rows_at(entries, level)
            .iter()
            .any(|e| !e.slot_identity.is_unbound() && Self::entry_type_matches(e, concrete_type))
    }

    /// Looks up a managed resource by key, scope, and a resolved slot
    /// identity.
    ///
    /// Selects the row whose `(scope, slot_identity)` matches exactly
    /// (scope falls back to [`ScopeLevel::Global`]). Because the row is
    /// pinned by `slot_identity` there is never ambiguity: a caller that
    /// resolved tenant A's credential can only ever reach tenant A's row.
    /// Hence the [`PinnedLookup`] return — `Ambiguous` is unrepresentable and
    /// the matched row is exposed only as a read-only view.
    pub fn get_for(
        &self,
        key: &ResourceKey,
        scope: &ScopeLevel,
        slot_identity: &SlotIdentity,
    ) -> PinnedLookup {
        self.get_handle_for(key, scope, slot_identity).into_public()
    }

    pub(crate) fn get_handle_for(
        &self,
        key: &ResourceKey,
        scope: &ScopeLevel,
        slot_identity: &SlotIdentity,
    ) -> PinnedHandleLookup {
        self.get_for_inner(key, scope, slot_identity, None)
    }

    /// The row registered at exactly `scope` with `slot_identity`, whatever
    /// its provider type — the one a registration with that identity
    /// replaces. No ancestor or Global fallback.
    pub(crate) fn exact_handle(
        &self,
        key: &ResourceKey,
        scope: &ScopeLevel,
        slot_identity: &SlotIdentity,
    ) -> Option<Arc<dyn ManagedHandle>> {
        let entries = self.entries.get(key)?;
        match Self::find_pinned_at_exact_scope(&entries, scope, slot_identity, None) {
            PinnedFind::Hit { managed } => Some(managed),
            PinnedFind::NotFound => None,
        }
    }

    /// The row registered at exactly `scope` with `slot_identity`, as a
    /// read-only view. No ancestor or Global fallback.
    pub(crate) fn exact_view(
        &self,
        key: &ResourceKey,
        scope: &ScopeLevel,
        slot_identity: &SlotIdentity,
    ) -> Option<ManagedResourceView> {
        self.exact_handle(key, scope, slot_identity)
            .map(ManagedResourceView::new)
    }

    /// The one row of provider type `R` registered at exactly `scope`, for an
    /// operation that changes the row: falling back to a shared ancestor or
    /// Global row would apply the change to every other user of it.
    pub(crate) fn typed_handle_at<R: Provider>(&self, scope: &ScopeLevel) -> HandleLookupOutcome {
        let type_id = TypeId::of::<ManagedResource<R>>();
        let Some(key) = self.type_index.get(&type_id).map(|key| key.clone()) else {
            return HandleLookupOutcome::NotFound;
        };
        let Some(entries) = self.entries.get(&key) else {
            return HandleLookupOutcome::NotFound;
        };
        match Self::find_at_exact_scope(&entries, scope, None, Some(type_id)) {
            ScopeFind::Hit { managed } => HandleLookupOutcome::Found(managed),
            ScopeFind::Ambiguous { rows } => HandleLookupOutcome::Ambiguous { rows },
            ScopeFind::NotFound => HandleLookupOutcome::NotFound,
        }
    }

    /// Shared pinned-by-`(scope, slot_identity)` lookup core.
    ///
    /// `concrete_type` carries the optional concrete-type constraint:
    /// `Some(TypeId::of::<ManagedResource<R>>())` for the typed entry
    /// points (so a sibling-typed row sharing the resolved [`ResourceKey`]
    /// is skipped instead of returned-then-`downcast`-failed), `None` for
    /// the untyped [`get_for`](Self::get_for) callers that return the
    /// erased `Arc` directly.
    fn get_for_inner(
        &self,
        key: &ResourceKey,
        scope: &ScopeLevel,
        slot_identity: &SlotIdentity,
        concrete_type: Option<TypeId>,
    ) -> PinnedHandleLookup {
        let Some(entries) = self.entries.get(key) else {
            return PinnedHandleLookup::NotFound;
        };
        match Self::find_pinned_in_entries(&entries, scope, slot_identity, concrete_type) {
            PinnedFind::Hit { managed, .. } => PinnedHandleLookup::Found(managed),
            PinnedFind::NotFound => PinnedHandleLookup::NotFound,
        }
    }

    /// Typed lookup: finds the resource row for provider type `R` and returns
    /// a read-only diagnostic view (slot-identity agnostic).
    ///
    /// Inherits [`get`](Self::get)'s fail-closed-on-ambiguity contract.
    /// Constrained to the concrete `ManagedResource<R>`: `type_index` only
    /// proves the resolved [`ResourceKey`], and distinct types can share one
    /// key, so a `(scope, slot_identity)` row of a *sibling* type under that
    /// key is skipped (the scope walk continues) rather than returned and
    /// then failing the caller's `downcast` — without the filter that would
    /// surface as a spurious `NotFound` masking a correctly-typed row at an
    /// ancestor/Global scope.
    pub fn get_typed<R: Provider>(&self, scope: &ScopeLevel) -> LookupOutcome {
        self.get_typed_handle::<R>(scope).into_public()
    }

    pub(crate) fn get_typed_handle<R: Provider>(&self, scope: &ScopeLevel) -> HandleLookupOutcome {
        let type_id = TypeId::of::<ManagedResource<R>>();
        let Some(key) = self.type_index.get(&type_id) else {
            return HandleLookupOutcome::NotFound;
        };
        self.get_inner(&key, scope, Some(type_id))
    }

    /// Removes all entries for the given key.
    ///
    /// Returns `true` if the key existed and was removed, `false` otherwise.
    /// Also removes the type index entry if it points to this key.
    ///
    /// **Blast radius:** this drops *every* row under `key` — every
    /// scope and every resolved [`SlotIdentity`], including multi-tenant
    /// siblings that differ only in resolved credential. Use
    /// [`remove_for`](Self::remove_for) to remove a single resolved row
    /// without disturbing siblings.
    pub(crate) fn remove(&self, key: &ResourceKey) -> Vec<Arc<dyn ManagedHandle>> {
        let Some((_, rows)) = self.entries.remove(key) else {
            return Vec::new();
        };
        self.type_index.retain(|_type_id, k| k != key);
        rows.into_values()
            .flatten()
            .map(|entry| entry.managed)
            .collect()
    }

    /// Removes exactly the row for `(key, scope, slot_identity)`, leaving
    /// every sibling row under `key` — other scopes, or other resolved
    /// slot identities at the same scope (multi-tenant rows) — untouched.
    ///
    /// The narrower, additive counterpart to [`remove`](Self::remove): it
    /// is the precise inverse of the single manager `register`
    /// call that created this row (row identity is `(scope,
    /// slot_identity)`, per `register`'s own doc), mirroring the same
    /// per-row pinning the `rotation`-gated credential fan-out reverse
    /// index applies via its own `unbind_resource_identity` (not
    /// intra-doc-linked here — it is feature-gated and this doc must
    /// resolve under the default build too).
    ///
    /// Transfers ownership of the removed row to the lifecycle owner.
    pub(crate) fn remove_for(
        &self,
        key: &ResourceKey,
        scope: &ScopeLevel,
        slot_identity: &SlotIdentity,
    ) -> Option<Arc<dyn ManagedHandle>> {
        // Lock order matches `register`: all `entries` work happens in a
        // scoped block so the shard guard drops before `type_index` (a
        // different DashMap) is touched — never both shards held at once.
        let (removed, stale_type_id) = {
            let mut rows = self.entries.get_mut(key)?;
            let at_scope = rows.get_mut(scope)?;
            let pos = at_scope
                .iter()
                .position(|e| e.slot_identity == *slot_identity)?;
            let removed_type_id = at_scope[pos].managed.managed_type_id();
            let removed = at_scope.remove(pos).managed;
            if at_scope.is_empty() {
                rows.shift_remove(scope);
            }
            // #382 discipline: only this concrete type's `type_index` row
            // is stale if NO other row under `key` still uses it — a
            // sibling row of the same type at another scope/identity must
            // keep `get_typed::<R>` resolving.
            let stale = !rows
                .values()
                .flatten()
                .any(|e| e.managed.managed_type_id() == removed_type_id);
            (Some(removed), stale.then_some(removed_type_id))
        };

        if let Some(stale) = stale_type_id {
            self.type_index.remove_if(&stale, |_, k| k == key);
        }
        // Tidy up an emptied `entries` row (harmless either way — an empty
        // Vec resolves every scope walk to `NotFound`, same as a missing
        // key — but this avoids leaving dead rows behind under
        // register/remove_for churn). Re-checks emptiness atomically
        // inside its own DashMap operation rather than trusting the
        // now-stale local snapshot.
        self.entries.remove_if(key, |_, v| v.is_empty());

        removed
    }

    /// Returns all registered resource keys.
    pub fn keys(&self) -> Vec<ResourceKey> {
        self.entries.iter().map(|r| r.key().clone()).collect()
    }

    /// Returns every registered managed resource across all scopes.
    ///
    /// Used by the manager to drive lifecycle transitions (e.g. shifting
    /// every resource to `Draining` / `ShuttingDown` during graceful
    /// shutdown, #387) without needing typed access to each entry.
    pub(crate) fn all_managed(&self) -> Vec<Arc<dyn ManagedHandle>> {
        let mut out = Vec::new();
        for row in &self.entries {
            for entry in row.value().values().flatten() {
                out.push(Arc::clone(&entry.managed));
            }
        }
        out
    }

    /// Returns `true` if a resource with the given key is registered.
    pub fn contains(&self, key: &ResourceKey) -> bool {
        self.entries.contains_key(key)
    }

    /// Removes all entries from the registry.
    ///
    /// Transfers every row to the lifecycle owner for terminal cleanup.
    /// The manager serializes mutations around this snapshot.
    pub(crate) fn clear(&self) -> Vec<Arc<dyn ManagedHandle>> {
        let retained = self.all_managed();
        self.entries.clear();
        self.type_index.clear();
        retained
    }

    /// Lookup at an exact [`ScopeLevel`] only (no ancestor or Global
    /// fallback).
    ///
    /// With `want_identity = Some(id)`: returns the single row at that
    /// scope whose `slot_identity == *id` (`Hit`/`NotFound` only — a
    /// resolved identity pins one row). With `want_identity = None`
    /// (identity-agnostic): `Hit` iff exactly one row exists at the scope,
    /// `Ambiguous` if two or more — the registry refuses to silently alias
    /// one tenant's runtime to another. (`rows` counts entries at that
    /// scope, not distinct `slot_identity` values.)
    ///
    /// `concrete_type` applies the optional concrete-type constraint (see
    /// [`entry_type_matches`](Self::entry_type_matches)): a sibling-typed row
    /// sharing the resolved [`ResourceKey`] is filtered out *before* the
    /// single-row / ambiguity reasoning, so it neither aliases a typed caller
    /// nor inflates the `Ambiguous` row count. `None` keeps the erased
    /// semantics.
    fn find_at_exact_scope(
        entries: &ScopeRows,
        scope: &ScopeLevel,
        want_identity: Option<&SlotIdentity>,
        concrete_type: Option<TypeId>,
    ) -> ScopeFind {
        let mut at_scope = rows_at(entries, scope)
            .iter()
            .filter(|e| Self::entry_type_matches(e, concrete_type));

        if let Some(id) = want_identity {
            return match at_scope.find(|e| &e.slot_identity == id) {
                Some(entry) => ScopeFind::Hit {
                    managed: Arc::clone(&entry.managed),
                },
                None => ScopeFind::NotFound,
            };
        }

        let Some(first) = at_scope.next() else {
            return ScopeFind::NotFound;
        };
        let extra = at_scope.count();
        if extra == 0 {
            ScopeFind::Hit {
                managed: Arc::clone(&first.managed),
            }
        } else {
            ScopeFind::Ambiguous { rows: 1 + extra }
        }
    }

    /// Scope-aware, identity-agnostic lookup within a list of entries.
    ///
    /// Resolves the effective scope first (exact match, else
    /// [`ScopeLevel::Global`] fallback) so the scope-precedence rule is
    /// applied before any reasoning — a Global-scoped row of the wrong
    /// credential must not shadow a correctly-scoped one. Returns
    /// [`ScopeFind::Hit`] iff exactly one row exists at the effective
    /// scope and [`ScopeFind::Ambiguous`] if two or more — the registry
    /// refuses to silently alias one tenant's runtime to another.
    ///
    /// `concrete_type` is applied to the effective-scope resolution itself,
    /// not only the final selection: a sibling-typed row at the requested
    /// scope must **not** anchor the effective scope there and shadow a
    /// correctly-typed ancestor/Global row of the requested type (the
    /// cross-type masking failure mode). `None` keeps the erased semantics.
    fn find_in_entries(
        entries: &ScopeRows,
        scope: &ScopeLevel,
        want_identity: Option<&SlotIdentity>,
        concrete_type: Option<TypeId>,
    ) -> ScopeFind {
        let has_typed_row = |level: &ScopeLevel| {
            rows_at(entries, level)
                .iter()
                .any(|e| Self::entry_type_matches(e, concrete_type))
        };
        // Resolve the effective scope: exact match wins; otherwise fall
        // back to Global. Scope precedence is decided BEFORE slot identity,
        // but AFTER the concrete-type filter — a wrong-typed row at the
        // requested scope must not anchor the scope and mask a correctly
        // typed Global row.
        let effective_scope = if has_typed_row(scope) {
            scope.clone()
        } else if *scope != ScopeLevel::Global && has_typed_row(&ScopeLevel::Global) {
            ScopeLevel::Global
        } else {
            return ScopeFind::NotFound;
        };

        Self::find_at_exact_scope(entries, &effective_scope, want_identity, concrete_type)
    }

    /// `true` if `entry` satisfies the optional concrete-type constraint.
    ///
    /// `type_index` only narrows a typed lookup to a [`ResourceKey`]; it
    /// does **not** prove every row under that key is the requested
    /// `ManagedResource<R>`. Distinct concrete types can share one
    /// [`ResourceKey`], so a `(scope, slot_identity)` row found under the
    /// resolved key may be a sibling type. Every typed lookup — pinned
    /// ([`get_typed_for_acquire`](Self::get_typed_for_acquire)) **and**
    /// identity-agnostic ([`get_typed`](Self::get_typed) /
    /// [`get_typed_for_acquire_scope`](Self::get_typed_for_acquire_scope)) —
    /// passes `Some(TypeId::of::<ManagedResource<R>>())` so a sibling-typed
    /// row is **skipped** (the walk continues) rather than returned and then
    /// failing the caller's `downcast` — the difference between a correct
    /// `NotFound`/ancestor-row and a spurious `NotFound` masking a
    /// correctly-typed row at a later scope. Untyped callers
    /// ([`get`](Self::get) / [`get_for`](Self::get_for) /
    /// [`get_acquire_for`](Self::get_acquire_for)) pass `None`: they hand
    /// back the erased `Arc` without downcasting, so no concrete type is
    /// implied.
    fn entry_type_matches(entry: &RegistryEntry, concrete_type: Option<TypeId>) -> bool {
        match concrete_type {
            Some(tid) => entry.managed.managed_type_id() == tid,
            None => true,
        }
    }

    /// Pinned lookup at an exact [`ScopeLevel`] (no ancestor/Global
    /// fallback).
    ///
    /// Returns the single row at that scope whose `slot_identity` equals
    /// the resolved `want_identity` **and** (when `concrete_type` is
    /// `Some`) whose stored `ManagedResource` is exactly that type. Rows of
    /// a sibling concrete type sharing the resolved [`ResourceKey`] are
    /// skipped (see [`entry_type_matches`](Self::entry_type_matches)), so a
    /// typed caller never gets a wrong-typed row that would only fail later
    /// on `downcast`. The result type ([`PinnedFind`]) has **no
    /// `Ambiguous`** variant: a resolved [`SlotIdentity`] addresses exactly
    /// one `(scope, slot_identity)` row by construction, so ambiguity is
    /// unrepresentable on the pinned path rather than a runtime branch a
    /// caller could mishandle (the cross-tenant-bleed failure mode the
    /// agnostic path guards against cannot occur here).
    fn find_pinned_at_exact_scope(
        entries: &ScopeRows,
        scope: &ScopeLevel,
        want_identity: &SlotIdentity,
        concrete_type: Option<TypeId>,
    ) -> PinnedFind {
        match rows_at(entries, scope).iter().find(|e| {
            &e.slot_identity == want_identity && Self::entry_type_matches(e, concrete_type)
        }) {
            Some(entry) => PinnedFind::Hit {
                managed: Arc::clone(&entry.managed),
            },
            None => PinnedFind::NotFound,
        }
    }

    /// Scope-aware **pinned** lookup within a list of entries.
    ///
    /// Tries the requested `scope` with `want_identity` (and, when
    /// `concrete_type` is `Some`, the concrete type) first; on `NotFound`
    /// and a non-`Global` scope it retries at [`ScopeLevel::Global`].
    /// Scope selection is therefore **identity-aware**: the Global fallback
    /// is consulted whenever the requested scope holds no row matching
    /// `want_identity`, not skipped merely because *some* (different-tenant)
    /// row exists at that scope.
    ///
    /// This keeps direct pinned lookup
    /// ([`get_for`](Self::get_for)) in agreement with the
    /// acquire-routing walk
    /// ([`get_typed_for_acquire`](Self::get_typed_for_acquire) /
    /// [`get_acquire_for`](Self::get_acquire_for)), which walks
    /// ancestor scopes down to Global with the identity pin at each level:
    /// the prior "pick the effective scope by *any* entry existing there,
    /// before consulting `want_identity`" returned `NotFound` for an
    /// exact-scope row of tenant B even though the caller's tenant-A row
    /// lived at Global and acquire would have found it.
    ///
    /// Still **fail-closed**: the only fallback is a Global row that
    /// matches `want_identity` (and the concrete type) exactly — a
    /// different tenant's row is never aliased. Unambiguous by construction
    /// (see [`PinnedFind`] / [`find_pinned_at_exact_scope`](Self::find_pinned_at_exact_scope)).
    fn find_pinned_in_entries(
        entries: &ScopeRows,
        scope: &ScopeLevel,
        want_identity: &SlotIdentity,
        concrete_type: Option<TypeId>,
    ) -> PinnedFind {
        match Self::find_pinned_at_exact_scope(entries, scope, want_identity, concrete_type) {
            PinnedFind::Hit { managed } => PinnedFind::Hit { managed },
            PinnedFind::NotFound if *scope != ScopeLevel::Global => {
                Self::find_pinned_at_exact_scope(
                    entries,
                    &ScopeLevel::Global,
                    want_identity,
                    concrete_type,
                )
            },
            PinnedFind::NotFound => PinnedFind::NotFound,
        }
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for LookupOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LookupOutcome::Found(_) => f.write_str("Found(..)"),
            LookupOutcome::NotFound => f.write_str("NotFound"),
            LookupOutcome::Ambiguous { rows } => {
                write!(f, "Ambiguous {{ rows: {rows} }}")
            },
        }
    }
}

impl std::fmt::Debug for PinnedLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PinnedLookup::Found(_) => f.write_str("Found(..)"),
            PinnedLookup::NotFound => f.write_str("NotFound"),
        }
    }
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;
