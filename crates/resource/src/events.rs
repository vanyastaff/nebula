//! Resource lifecycle events.
//!
//! [`ResourceEvent`] captures significant lifecycle transitions for
//! observability and diagnostics. Events are emitted by the [`Manager`]
//! during registration, acquisition, release, and health-check operations.
//!
//! [`Manager`]: crate::manager::Manager

use std::time::Duration;

use nebula_core::{ExecutionId, ResourceKey, WorkflowId, obs::SpanId};
use nebula_credential::SecretFreeMessage;

use crate::error::ErrorKind;

/// Registry operation that transferred a resource row into terminal retirement.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetirementOrigin {
    /// A new registration replaced the row at the same exact identity.
    Replacement,
    /// An explicit [`Manager::remove`](crate::Manager::remove) or
    /// [`Manager::remove_for`](crate::Manager::remove_for) unpublished the row.
    Removal,
    /// Graceful manager shutdown retired the registry snapshot.
    Shutdown,
    /// Dropping a manager without graceful shutdown retired the remaining rows.
    ManagerDrop,
}

/// Stage of row retirement that produced a terminal failure.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetirementFailureStage {
    /// The row's background maintenance task could not be joined cleanly.
    Maintenance,
    /// A provider destroy or topology quiesce operation failed.
    TerminalCleanup,
    /// Retained lease accounting failed closed.
    ///
    /// The affected owner remains fenced because extracting it could destroy
    /// an instance which is still leased. Process restart is required to
    /// recover the process-local accounting state.
    LeaseAccounting,
}

/// A lifecycle event emitted by the resource manager.
///
/// Events are lightweight and cheap to clone. They carry enough
/// information for logging, metrics, and audit trails without
/// holding references to live resources.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum ResourceEvent {
    /// A resource was successfully registered.
    Registered {
        /// The key of the registered resource.
        key: ResourceKey,
    },
    /// A resource was unpublished from the registry.
    ///
    /// This event confirms that new lookup/acquire operations can no longer
    /// resolve the row. Physical teardown is asynchronous; a later
    /// [`ResourceTeardownFailed`](Self::ResourceTeardownFailed) reports a
    /// terminal cleanup failure.
    Removed {
        /// The key of the removed resource.
        key: ResourceKey,
    },
    /// A resource was successfully acquired.
    AcquireSuccess {
        /// The key of the acquired resource.
        key: ResourceKey,
        /// How long the acquire operation took.
        duration: Duration,
    },
    /// A checkout failed: no free lease, a topology or provider hook failed,
    /// or the row stopped serving meanwhile (credential suspension, revoke,
    /// removal, shutdown). `kind` tells which.
    ///
    /// An acquire that found its row but was refused before the checkout
    /// (credential suspension, phase, recovery gate, rate limit) publishes
    /// nothing here and counts in the acquire-error metric only. One refused at
    /// the lookup (not registered, manager already shutting down, row already
    /// revoked) counts nowhere; its caller has the typed error.
    AcquireFailed {
        /// The key of the resource that failed to acquire.
        key: ResourceKey,
        /// Typed classification of the failure, so subscribers can route on
        /// the kind (retryable / backpressure / revoked / …) without parsing
        /// the `error` string.
        kind: ErrorKind,
        /// Human-readable error description.
        error: String,
    },
    /// Queued cleanup for a released resource handle completed.
    Released {
        /// The key of the released resource.
        key: ResourceKey,
        /// How long the handle was held.
        held: Duration,
        /// Whether the handle was tainted before release.
        tainted: bool,
    },
    /// A shutdown gave up on its drain and marked the resource failed.
    ///
    /// Published only by [`DrainTimeoutPolicy::Abort`](crate::DrainTimeoutPolicy::Abort),
    /// always with `healthy: false`. It is not a feed of backend health: no
    /// failed create, check or revocation publishes it.
    HealthChanged {
        /// The key of the affected resource.
        key: ResourceKey,
        /// Whether the resource is now healthy.
        healthy: bool,
    },
    /// A resource's configuration was hot-reloaded.
    ConfigReloaded {
        /// The key of the reloaded resource.
        key: ResourceKey,
    },
    /// An acquire or a managed attempt goes ahead to try a service that did
    /// not answer the last calls; its recovery gate holds the others back.
    RetryAttempt {
        /// The key of the resource being probed.
        key: ResourceKey,
        /// 1-based attempt number (the initial attempt is not counted).
        attempt: u32,
        /// How long the gate stays closed if this probe fails. The probe
        /// itself does not wait.
        backoff: Duration,
        /// Human-readable description of the previous failure.
        error: String,
    },
    /// An acquire found no free lease or its hooks did not finish within its
    /// deadline, or a managed-call unit waited for a lease until its deadline.
    BackpressureDetected {
        /// The key of the resource under pressure.
        key: ResourceKey,
    },
    /// A recovery gate changed state. A gate shared by several resources
    /// reports under the key registered first.
    RecoveryGateChanged {
        /// The key of the resource whose gate transitioned.
        key: ResourceKey,
        /// Human-readable description of the new gate state.
        state: String,
    },
    /// A `#[credential]` slot was refreshed on this resource (engine fan-out).
    SlotRefreshed {
        /// The key of the resource whose slot was refreshed.
        key: ResourceKey,
        /// The slot name that was refreshed.
        slot: String,
    },
    /// A `#[credential]` slot's credential was revoked.
    SlotRevoked {
        /// The key of the resource whose slot was revoked.
        key: ResourceKey,
        /// The slot name that was revoked.
        slot: String,
    },
    /// The per-resource refresh hook failed or timed out.
    SlotRefreshFailed {
        /// The key of the resource whose slot refresh failed.
        key: ResourceKey,
        /// The slot name whose refresh failed.
        slot: String,
        /// Typed, credential-free failure classification.
        kind: ErrorKind,
        /// Fixed framework-selected message; never provider error text.
        message: SecretFreeMessage,
    },
    /// The per-resource revoke hook failed.
    SlotRevokeFailed {
        /// The key of the resource whose slot revoke failed.
        key: ResourceKey,
        /// The slot name whose revoke failed.
        slot: String,
        /// Typed, credential-free failure classification.
        kind: ErrorKind,
        /// Fixed framework-selected message; never provider error text.
        message: SecretFreeMessage,
    },
    /// A bound credential denies use at its current material and suspended
    /// this row: new acquires are refused and leases admitted before observe
    /// closing. Published when the row becomes suspended and when a further
    /// slot or reason is recorded while it is.
    CredentialSuspended {
        /// The suspended resource.
        key: ResourceKey,
        /// The credential slot that denies use.
        slot: String,
        /// Why the credential denies use (secret-free).
        reason: crate::error::CredentialUnavailableReason,
    },
    /// Every suspended credential slot of this row is usable again; the row
    /// admits work under a fresh admission generation.
    CredentialReopened {
        /// The reopened resource.
        key: ResourceKey,
    },
    /// Framework-owned cleanup of retained generations failed after a
    /// credential hook had already reached its independent terminal result.
    #[non_exhaustive]
    RetiredCleanupFailed {
        /// The resource whose retained generations could not be cleaned up.
        key: ResourceKey,
        /// The credential slot whose rotation displaced the generations.
        slot: String,
        /// Credential-free classification of the cleanup failure.
        kind: ErrorKind,
    },
    /// A registry row failed during manager-owned terminal retirement.
    ///
    /// One event is emitted at each failing retirement stage. The message is
    /// selected by the framework and never includes provider-supplied error
    /// text or credential material.
    #[non_exhaustive]
    ResourceTeardownFailed {
        /// Resource row whose retirement failed.
        key: ResourceKey,
        /// Operation that transferred the row into retirement.
        origin: RetirementOrigin,
        /// Retirement stage that failed.
        stage: RetirementFailureStage,
        /// Typed failure classification.
        kind: ErrorKind,
        /// Fixed, credential-free operator message.
        message: SecretFreeMessage,
    },
    /// A background pool-maintenance sweep evicted idle-timed-out,
    /// max-lifetime-exceeded, stale-fingerprint, or revoked idle instances, or
    /// ones that failed the background health check. Emitted only when at least one instance was evicted.
    MaintenanceEvicted {
        /// The key of the pool whose idle instances were evicted.
        key: ResourceKey,
        /// Number of instances evicted in this maintenance cycle.
        evicted: usize,
    },
    /// A lease was still held past its [`Provider::max_hold_duration`]
    /// deadline — leak/hang detection (HikariCP `leakDetectionThreshold`
    /// equivalent). Emitted by the hold-deadline watchdog while the guard is
    /// still alive; the lease is NOT forcibly released (warn-only).
    ///
    /// [`Provider::max_hold_duration`]: crate::resource::Provider::max_hold_duration
    HoldDeadlineExceeded {
        /// The key of the resource whose lease overran its hold deadline.
        key: ResourceKey,
        /// How long the lease has been held when the watchdog fired.
        held: Duration,
        /// The configured hold deadline that was exceeded.
        deadline: Duration,
        /// The execution id of the [`ResourceContext`](crate::context::ResourceContext)
        /// that acquired this lease, if the scope carried one — names which
        /// execution to go blame for the leak.
        execution_id: Option<ExecutionId>,
        /// The workflow id of the acquiring context's scope, if present.
        workflow_id: Option<WorkflowId>,
        /// The tracing span id active at acquire time, if the acquiring
        /// context carried one — lets a trace backend jump straight from
        /// this event to the acquiring span.
        span_id: Option<SpanId>,
    },
    /// The resource's rate limit started making callers wait or refusing
    /// them. Published on the transition only, never per call.
    RateLimitEngaged {
        /// The limited resource.
        key: ResourceKey,
    },
    /// The resource's rate limit is admitting callers without waiting again.
    RateLimitCleared {
        /// The limited resource.
        key: ResourceKey,
    },
    /// A provider's `Retry-After` pushed the resource's limit schedule back.
    RateLimitPenalized {
        /// The limited resource.
        key: ResourceKey,
        /// The applied pause, after the policy's cap.
        retry_after: Duration,
    },
    /// The shared rate-limit store is unreachable; the limit fails closed.
    RateLimitStoreUnavailable {
        /// The limited resource.
        key: ResourceKey,
    },
    /// The shared rate-limit store answers again.
    RateLimitStoreRecovered {
        /// The limited resource.
        key: ResourceKey,
    },
    /// A managed call unit failed after an attempt may have reached the
    /// provider, and its operation's effect is not replay safe: the caller
    /// got [`crate::ErrorKind::OutcomeUnknown`]
    /// and must reconcile before acting again. Published once per such unit,
    /// never for units that settled cleanly.
    OperationOutcomeUnknown {
        /// The resource the unit ran against.
        key: ResourceKey,
    },
}

impl ResourceEvent {
    /// Returns the resource key associated with this event.
    pub fn key(&self) -> Option<&ResourceKey> {
        match self {
            Self::Registered { key }
            | Self::Removed { key }
            | Self::AcquireSuccess { key, .. }
            | Self::AcquireFailed { key, .. }
            | Self::Released { key, .. }
            | Self::HealthChanged { key, .. }
            | Self::ConfigReloaded { key }
            | Self::RetryAttempt { key, .. }
            | Self::BackpressureDetected { key }
            | Self::RecoveryGateChanged { key, .. }
            | Self::SlotRefreshed { key, .. }
            | Self::SlotRevoked { key, .. }
            | Self::SlotRefreshFailed { key, .. }
            | Self::SlotRevokeFailed { key, .. }
            | Self::CredentialSuspended { key, .. }
            | Self::CredentialReopened { key }
            | Self::RetiredCleanupFailed { key, .. }
            | Self::ResourceTeardownFailed { key, .. }
            | Self::MaintenanceEvicted { key, .. }
            | Self::HoldDeadlineExceeded { key, .. }
            | Self::RateLimitEngaged { key }
            | Self::RateLimitCleared { key }
            | Self::RateLimitPenalized { key, .. }
            | Self::RateLimitStoreUnavailable { key }
            | Self::RateLimitStoreRecovered { key }
            | Self::OperationOutcomeUnknown { key } => Some(key),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_events_carry_no_credential_data() {
        let k = ResourceKey::new("k").expect("valid key");

        let refreshed = ResourceEvent::SlotRefreshed {
            key: k.clone(),
            slot: "db".into(),
        };
        assert_eq!(refreshed.key().map(ResourceKey::as_str), Some("k"));

        let revoked = ResourceEvent::SlotRevoked {
            key: k.clone(),
            slot: "db".into(),
        };
        assert_eq!(revoked.key().map(ResourceKey::as_str), Some("k"));

        let failed = ResourceEvent::SlotRefreshFailed {
            key: k.clone(),
            slot: "db".into(),
            kind: ErrorKind::Transient,
            message: SecretFreeMessage::new("credential refresh hook failed"),
        };
        assert_eq!(failed.key().map(ResourceKey::as_str), Some("k"));
        let ResourceEvent::SlotRefreshFailed { message, .. } = &failed else {
            unreachable!()
        };
        assert_eq!(message.as_str(), "credential refresh hook failed");

        let revoke_failed = ResourceEvent::SlotRevokeFailed {
            key: k,
            slot: "db".into(),
            kind: ErrorKind::Transient,
            message: SecretFreeMessage::new("credential revoke hook failed"),
        };
        assert_eq!(revoke_failed.key().map(ResourceKey::as_str), Some("k"));
        let ResourceEvent::SlotRevokeFailed { message, .. } = &revoke_failed else {
            unreachable!()
        };
        assert_eq!(message.as_str(), "credential revoke hook failed");
    }
}
