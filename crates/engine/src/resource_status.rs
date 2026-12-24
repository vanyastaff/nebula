//! Engine-side read-only resource runtime-status seam.
//!
//! [`EngineResourceStatus`] is the **read-only** projection of a stored
//! resource row's live runtime, exposed in api-safe types so a consumer
//! that must not depend on `nebula-resource` (the public API tier —
//! `deny.toml` `[[wrappers]]` forbids `nebula-api → nebula-resource`) can
//! still report runtime status.
//!
//! # Across processes
//!
//! A stored row is activated lazily inside the worker that drives an
//! execution binding it, so its runtime lives in that worker's `Manager`,
//! not in the API process asking for its status. Workers therefore publish
//! a per-row snapshot through a
//! [`ResourceStatusStore`]
//! ([`ResourceStatusPublisher`]) and the API reads it back
//! ([`StoredResourceStatus`]). A snapshot counts only while its worker's
//! heartbeat is live, so a crashed worker's rows fall out of the status on
//! their own.
//!
//! # No lifecycle mutation
//!
//! The seam exposes **only** a status read. There is no acquire / release /
//! drain / reload entry point: resource lifecycle is owned by the engine
//! and is not reachable through this seam.
//!
//! # Tenant isolation
//!
//! Reads are keyed by the row's own `(workspace, org)` scope and id, and the
//! API consults this seam only after its owned-row check. A snapshot carries
//! the lifecycle state and why a row failed — never configuration or
//! credential material.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    future::Future,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use nebula_storage_port::{
    Scope, StorageError,
    dto::{
        LiveResourceStatus, ResourceStatusFailure, ResourceStatusPhase, ResourceStatusSnapshot,
        StatusWorkerId,
    },
    store::ResourceStatusStore,
};
use tokio_util::sync::CancellationToken;

use crate::resource::{ActivatedResource, RowState, StoredResourceActivator, failure};

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Stable, non-secret runtime status of one stored resource row, aggregated
/// over every live worker that currently serves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceRuntimeStatus {
    /// Lifecycle phase as a stable lowercase token: the least healthy phase
    /// any serving worker reports (`failed` outranks `ready`).
    pub phase: &'static str,
    /// `true` iff every serving worker reports the row healthy (`ready`).
    pub healthy: bool,
    /// `true` iff at least one serving worker can accept new acquires.
    pub accepting: bool,
    /// Number of live workers serving the row; a worker whose activation of
    /// it failed reports the failure in `phase` but is not counted.
    pub instances: u32,
    /// What the workers that cannot serve the row say, each failure once.
    /// Empty unless `phase` is `failed`.
    pub failures: Vec<ResourceRuntimeFailure>,
}

/// One failure of a stored resource row, and how many workers met it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceRuntimeFailure {
    /// Why they cannot serve the row; `None` when they did not say, as a
    /// worker of an older build does not.
    pub failure: Option<ResourceStatusFailure>,
    /// Live workers that report it.
    pub workers: u32,
}

/// Why a status read could not be answered.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ResourceStatusError {
    /// The status store could not be read.
    #[error("resource status store unavailable")]
    Unavailable(#[source] StorageError),
}

/// Read-only resource runtime-status port.
///
/// `Ok(None)` means no live worker serves the row — it exists as a
/// definition but is not currently active — distinct from an unanswerable
/// read (`Err`).
pub trait EngineResourceStatus: Send + Sync {
    /// Aggregated runtime status of version `row_version` of stored row
    /// `resource_id` in `scope`.
    ///
    /// Only workers running that version count: a worker still serving an
    /// earlier version heartbeats its old snapshot until it next activates
    /// the row, and must not make an updated definition look ready.
    fn runtime_status<'a>(
        &'a self,
        scope: &'a Scope,
        resource_id: &'a str,
        row_version: u64,
    ) -> BoxFut<'a, Result<Option<ResourceRuntimeStatus>, ResourceStatusError>>;
}

/// [`EngineResourceStatus`] reading worker-published snapshots.
pub struct StoredResourceStatus {
    store: Arc<dyn ResourceStatusStore>,
}

impl StoredResourceStatus {
    /// Reads status published into `store`.
    #[must_use]
    pub fn new(store: Arc<dyn ResourceStatusStore>) -> Self {
        Self { store }
    }
}

impl fmt::Debug for StoredResourceStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredResourceStatus")
            .finish_non_exhaustive()
    }
}

impl EngineResourceStatus for StoredResourceStatus {
    fn runtime_status<'a>(
        &'a self,
        scope: &'a Scope,
        resource_id: &'a str,
        row_version: u64,
    ) -> BoxFut<'a, Result<Option<ResourceRuntimeStatus>, ResourceStatusError>> {
        Box::pin(async move {
            let mut live = self
                .store
                .live_for(scope, resource_id)
                .await
                .map_err(ResourceStatusError::Unavailable)?;
            live.retain(|status| status.snapshot.row_version == row_version);
            Ok(aggregate(&live))
        })
    }
}

/// Severity order for aggregation, least healthy first.
const SEVERITY: [ResourceStatusPhase; 7] = [
    ResourceStatusPhase::Failed,
    ResourceStatusPhase::ShuttingDown,
    ResourceStatusPhase::Draining,
    ResourceStatusPhase::Unknown,
    ResourceStatusPhase::Initializing,
    ResourceStatusPhase::Reloading,
    ResourceStatusPhase::Ready,
];

fn severity(phase: ResourceStatusPhase) -> usize {
    SEVERITY
        .iter()
        .position(|known| *known == phase)
        .unwrap_or(0)
}

/// Folds per-worker snapshots into one status; `None` when no worker serves
/// the row.
fn aggregate(live: &[LiveResourceStatus]) -> Option<ResourceRuntimeStatus> {
    let worst = live
        .iter()
        .map(|status| status.snapshot.phase)
        .min_by_key(|phase| severity(*phase))?;
    let mut failures: Vec<ResourceRuntimeFailure> = Vec::new();
    for LiveResourceStatus { snapshot, .. } in live {
        if snapshot.phase != ResourceStatusPhase::Failed {
            continue;
        }
        match failures
            .iter_mut()
            .find(|known| known.failure == snapshot.failure)
        {
            Some(known) => known.workers = known.workers.saturating_add(1),
            None => failures.push(ResourceRuntimeFailure {
                failure: snapshot.failure.clone(),
                workers: 1,
            }),
        }
    }
    Some(ResourceRuntimeStatus {
        phase: worst.as_str(),
        healthy: live.iter().all(|status| status.snapshot.healthy),
        accepting: live.iter().any(|status| status.snapshot.accepting),
        // A worker reporting a failed activation serves nothing: it shows in
        // the phase, not in the count of workers serving the row.
        instances: u32::try_from(
            live.iter()
                .filter(|status| status.snapshot.phase != ResourceStatusPhase::Failed)
                .count(),
        )
        .unwrap_or(u32::MAX),
        failures,
    })
}

/// What a snapshot says about one registered row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowStatus {
    pub(crate) phase: ResourceStatusPhase,
    pub(crate) healthy: bool,
    pub(crate) accepting: bool,
    /// Present exactly when `phase` is `failed`.
    pub(crate) failure: Option<ResourceStatusFailure>,
}

impl RowStatus {
    /// A row that cannot serve because of `failure`.
    const fn failed(failure: ResourceStatusFailure) -> Self {
        Self {
            phase: ResourceStatusPhase::Failed,
            healthy: false,
            accepting: false,
            failure: Some(failure),
        }
    }
}

/// Maps a `nebula_resource` lifecycle phase to the persisted vocabulary and
/// its `healthy` / `accepting` predicates, in one place.
///
/// `ResourcePhase` is `#[non_exhaustive]`: a variant this build does not
/// name maps to `unknown` and is conservatively reported not healthy.
///
/// `credential_denied` is why a bound credential keeps the row from serving,
/// if one does: it was revoked or deleted, needs a new login, or an operation
/// on it is unfinished. The registration keeps its lifecycle phase then (its
/// connections may be reused), so the phase alone would call a row `ready`
/// that refuses every acquire. It is reported as failed, as an activation
/// that met the same denial reports it.
///
/// `gate` is the state of the row's recovery gate. A closed one holds back
/// the calls of a row that serves otherwise, so that one is reported as failed
/// too.
pub(crate) fn project(
    phase: nebula_resource::state::ResourcePhase,
    credential_denied: Option<ResourceStatusFailure>,
    gate: Option<&nebula_resource::GateState>,
) -> RowStatus {
    use nebula_resource::{GateState, state::ResourcePhase};
    if let Some(denied) = credential_denied {
        return RowStatus::failed(denied);
    }
    let silent = gate.is_some_and(|gate| !matches!(gate, GateState::Idle));
    if silent && phase.is_accepting() {
        return RowStatus::failed(failure::service_silent());
    }
    let persisted = match phase {
        ResourcePhase::Initializing => ResourceStatusPhase::Initializing,
        ResourcePhase::Ready => ResourceStatusPhase::Ready,
        ResourcePhase::Reloading => ResourceStatusPhase::Reloading,
        ResourcePhase::Draining => ResourceStatusPhase::Draining,
        ResourcePhase::ShuttingDown => ResourceStatusPhase::ShuttingDown,
        ResourcePhase::Failed => return RowStatus::failed(failure::abandoned_in_shutdown()),
        _ => ResourceStatusPhase::Unknown,
    };
    RowStatus {
        phase: persisted,
        healthy: matches!(phase, ResourcePhase::Ready),
        accepting: phase.is_accepting(),
        failure: None,
    }
}

/// Default interval between heartbeats and status diffs.
pub const DEFAULT_STATUS_PUBLISH_INTERVAL: Duration = Duration::from_secs(10);

/// Shortest publish interval [`ResourceStatusPublisher::with_interval`]
/// accepts.
const MIN_STATUS_PUBLISH_INTERVAL: Duration = Duration::from_millis(100);

/// Longest publish interval: its three-interval lease stays within the 24 h
/// a status store keeps a heartbeat at most.
const MAX_STATUS_PUBLISH_INTERVAL: Duration = Duration::from_hours(8);

/// How long a withdrawal may take on graceful stop before it is abandoned
/// (the heartbeat then expires on its own).
const WITHDRAW_BUDGET: Duration = Duration::from_secs(5);

/// Publishes this worker's stored-resource status for [`StoredResourceStatus`]
/// readers in other processes.
///
/// Each tick renews the worker heartbeat (TTL = three intervals, so one
/// missed tick does not blank the status) and writes only rows whose status
/// changed since the last successful write. A graceful stop withdraws
/// everything this worker published.
pub struct ResourceStatusPublisher {
    store: Arc<dyn ResourceStatusStore>,
    worker: StatusWorkerId,
    interval: Duration,
    /// When the heartbeat last succeeded, to tell a lease that lapsed
    /// between two renewals (a stalled tick, a long pause) from one that held.
    renewed_at: std::sync::Mutex<Option<tokio::time::Instant>>,
}

impl fmt::Debug for ResourceStatusPublisher {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResourceStatusPublisher")
            .field("worker", &self.worker)
            .field("interval", &self.interval)
            .finish_non_exhaustive()
    }
}

pub(crate) type PublishedKey = (Scope, String);

/// This worker's stored-resource status at one instant, for
/// [`ResourceStatusPublisher`].
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct ResourceStatusView {
    /// Rows registered here, with their current status.
    pub live: Vec<(Scope, ResourceStatusSnapshot)>,
    /// Rows an activation holds right now. Their last published status
    /// stays: the registration they had may still be serving.
    pub busy: Vec<PublishedKey>,
}

impl ResourceStatusView {
    /// Reads the rows `activator` tracks and the exact `manager` row each
    /// resolved to, all in memory.
    pub(crate) fn of(
        activator: &StoredResourceActivator,
        manager: &nebula_resource::Manager,
    ) -> Self {
        let mut view = Self::default();
        let status_of = |activated: &ActivatedResource| {
            manager
                .get_row(
                    &activated.resource_key,
                    &activated.scope,
                    &activated.slot_identity,
                )
                .map(|row| {
                    let denied = match row.revoked_credential_slot() {
                        Some(slot) => Some(failure::credential_revoked(slot)),
                        None => row
                            .credential_suspension()
                            .and_then(|by| failure::credential_suspended(by.slots())),
                    };
                    project(row.phase(), denied, row.gate_state().as_ref())
                })
        };
        for state in activator.row_states() {
            let (scope, resource_id, row_version, status) = match state {
                RowState::Active(row) => {
                    let Some(status) = status_of(&row.activated) else {
                        continue;
                    };
                    (row.scope, row.resource_id, row.version, status)
                },
                RowState::Busy { scope, resource_id } => {
                    view.busy.push((scope, resource_id.to_string()));
                    continue;
                },
                RowState::Failed {
                    scope,
                    resource_id,
                    version,
                    failure,
                    suspended,
                } => {
                    let status = suspended
                        .as_ref()
                        .and_then(status_of)
                        .unwrap_or_else(|| RowStatus::failed(failure));
                    (scope, resource_id, version, status)
                },
            };
            let RowStatus {
                phase,
                healthy,
                accepting,
                failure,
            } = status;
            view.live.push((
                scope,
                ResourceStatusSnapshot {
                    resource_id: resource_id.to_string(),
                    phase,
                    healthy,
                    accepting,
                    row_version,
                    failure,
                },
            ));
        }
        view
    }
}

impl ResourceStatusPublisher {
    /// Publishes as `worker` into `store` every
    /// [`DEFAULT_STATUS_PUBLISH_INTERVAL`].
    #[must_use]
    pub fn new(store: Arc<dyn ResourceStatusStore>, worker: StatusWorkerId) -> Self {
        Self {
            store,
            worker,
            interval: DEFAULT_STATUS_PUBLISH_INTERVAL,
            renewed_at: std::sync::Mutex::new(None),
        }
    }

    /// Overrides the publish interval, clamped to 100 ms – 8 h.
    ///
    /// The heartbeat lease is three intervals, and status stores cap a lease
    /// at 24 h: past 8 h the lease the store keeps would be shorter than the
    /// one this publisher assumes, so it could miss that its rows expired.
    #[must_use]
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval.clamp(MIN_STATUS_PUBLISH_INTERVAL, MAX_STATUS_PUBLISH_INTERVAL);
        self
    }

    /// Runs until `shutdown`, then withdraws this worker's status.
    ///
    /// Store failures are logged and retried on the next tick; they never
    /// end the loop, because status is diagnostic and must not take a
    /// worker down.
    pub async fn run(self, engine: Arc<crate::WorkflowEngine>, shutdown: CancellationToken) {
        let mut published: HashMap<PublishedKey, ResourceStatusSnapshot> = HashMap::new();
        let mut ticker = tokio::time::interval(self.interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                _ = ticker.tick() => {},
            }
            // A tick is store I/O; shutdown must not wait on a hung query.
            // Dropping a tick midway leaves nothing torn: every step is
            // re-derived from the engine on the next tick, and there is none.
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                () = self.tick(&engine, &mut published) => {},
            }
        }
        let withdraw = self.store.withdraw_worker(&self.worker);
        match tokio::time::timeout(WITHDRAW_BUDGET, withdraw).await {
            Ok(Ok(())) => {},
            Ok(Err(error)) => tracing::warn!(
                target: "nebula_engine::resource_status",
                %error,
                "resource status withdrawal failed; it expires with the heartbeat"
            ),
            Err(_) => tracing::warn!(
                target: "nebula_engine::resource_status",
                "resource status withdrawal timed out; it expires with the heartbeat"
            ),
        }
    }

    pub(crate) async fn tick(
        &self,
        engine: &crate::WorkflowEngine,
        published: &mut HashMap<PublishedKey, ResourceStatusSnapshot>,
    ) {
        let Some(mut renewed) = self.renew(published).await else {
            return;
        };
        // Lifecycle maintenance belongs to the worker's independent task.
        // This projection may lag a retirement until its next successful tick.
        let view = engine.resource_status_snapshot();
        let mut seen: HashSet<PublishedKey> =
            HashSet::with_capacity(view.live.len() + view.busy.len());
        seen.extend(view.busy);
        for (scope, snapshot) in view.live {
            let key = (scope, snapshot.resource_id.clone());
            seen.insert(key.clone());
            // Many rows or a slow store can outlast the lease: it is renewed
            // every interval of publishing, not once per tick.
            if renewed.elapsed() >= self.interval {
                let Some(now) = self.renew(published).await else {
                    return;
                };
                renewed = now;
            }
            if published.get(&key) == Some(&snapshot) {
                continue;
            }
            match self.store.publish(&key.0, &self.worker, &snapshot).await {
                Ok(()) => {
                    let known = published.get(&key).map(|known| &known.failure);
                    if let Some(failure) = &snapshot.failure
                        && known != Some(&snapshot.failure)
                    {
                        tracing::warn!(
                            target: "nebula_engine::resource_status",
                            resource_id = %snapshot.resource_id,
                            row_version = snapshot.row_version,
                            reason = failure.reason().as_str(),
                            slot = failure.slot(),
                            "stored resource cannot serve"
                        );
                    }
                    published.insert(key, snapshot);
                },
                Err(error) => {
                    // The write may or may not have landed: kept as possibly
                    // stored, so it is retried, or withdrawn once it leaves.
                    invalidate(published.entry(key).or_insert(snapshot));
                    tracing::warn!(
                        target: "nebula_engine::resource_status",
                        %error,
                        "resource status publish failed; retrying next tick"
                    );
                },
            }
        }
        let retired: Vec<PublishedKey> = published
            .keys()
            .filter(|key| !seen.contains(*key))
            .cloned()
            .collect();
        for key in retired {
            if renewed.elapsed() >= self.interval {
                let Some(now) = self.renew(published).await else {
                    return;
                };
                renewed = now;
            }
            match self.store.withdraw(&key.0, &self.worker, &key.1).await {
                Ok(()) => {
                    published.remove(&key);
                },
                Err(error) => tracing::warn!(
                    target: "nebula_engine::resource_status",
                    %error,
                    "resource status withdraw failed; retrying next tick"
                ),
            }
        }
    }

    /// Renews the worker's heartbeat; returns when it was renewed, or `None`
    /// when it failed.
    ///
    /// On a failure the worker's lease may lapse before the next heartbeat
    /// lands, expiring what it published, so every cached snapshot is
    /// invalidated: the next tick republishes everything instead of trusting
    /// rows that may be gone. The keys stay cached, because those rows may
    /// also still be stored, and one that leaves meanwhile must be withdrawn.
    async fn renew(
        &self,
        published: &mut HashMap<PublishedKey, ResourceStatusSnapshot>,
    ) -> Option<tokio::time::Instant> {
        match self
            .store
            .heartbeat(&self.worker, self.interval.saturating_mul(3))
            .await
        {
            Ok(()) => {
                let now = tokio::time::Instant::now();
                let previous = self
                    .renewed_at
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .replace(now);
                // Renewed, but after the lease had already run out: what this
                // worker published may have expired meanwhile, so it is all
                // republished rather than trusted from the cache.
                if previous.is_some_and(|at| now - at > self.interval.saturating_mul(3)) {
                    published.values_mut().for_each(invalidate);
                }
                Some(now)
            },
            Err(error) => {
                tracing::warn!(
                    target: "nebula_engine::resource_status",
                    %error,
                    "resource status heartbeat failed"
                );
                // Everything cached is republished; nothing is forgotten,
                // so a row that leaves meanwhile is still withdrawn.
                published.values_mut().for_each(invalidate);
                None
            },
        }
    }
}

/// Marks a cached snapshot as possibly stale in the store: it compares
/// unequal to every real snapshot (no stored row reaches version
/// `u64::MAX`), so the next tick republishes it, while its key stays
/// cached, so a row that leaves the view is still withdrawn.
fn invalidate(snapshot: &mut ResourceStatusSnapshot) {
    snapshot.row_version = u64::MAX;
}

#[cfg(test)]
#[path = "resource_status_tests.rs"]
mod tests;
