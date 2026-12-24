//! Recovery-gate admission machinery for the [`Manager`](super::Manager)
//! acquire path (#322).
//!
//! Splits the old "check_recovery_gate → trigger_recovery_on_failure" pair
//! into a single CAS-based pre-acquire admission with end-to-end ticket
//! ownership.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    error::{Error, ErrorKind},
    recovery::gate::{GateState, RecoveryGate, RecoveryTicket, TryBeginError},
};

/// Outcome of the pre-acquire gate admission check (#322).
///
/// The old `check_recovery_gate` → `trigger_recovery_on_failure` split was
/// a stampede hazard: after the backoff expired, every caller's `state()`
/// read returned the same snapshot and all of them proceeded through to
/// hit the dead backend. The gate was only advanced to `InProgress` *after*
/// failure, in `trigger_recovery_on_failure`, which is too late.
///
/// This enum pushes the CAS-based single-probe claim into the pre-acquire
/// check: either the caller is granted a ticket (`Probe`) that must be
/// resolved end-to-end with the acquire result, or the gate was idle/absent
/// (`Open`), or we got a typed error out directly.
pub(super) enum GateAdmission {
    /// No gate attached. Proceed normally; no ticket ownership.
    Open,
    /// Gate attached and currently healthy (`Idle`). Proceed without a
    /// ticket, but retain the gate so a retryable acquire error can mark it
    /// failed and open the backoff window for subsequent callers.
    OpenGated(Arc<RecoveryGate>),
    /// This caller has been granted the single recovery slot. The acquire
    /// **must** consume the ticket by calling `resolve()`, `fail_transient`,
    /// or `fail_permanent` based on the acquire result. Dropping it without
    /// resolution auto-fails to `GateState::Failed` via its `Drop` impl —
    /// so even a cancellation or panic in the acquire path is safe.
    ///
    /// `attempt` is the 1-based ticket attempt number, `backoff_on_fail` is
    /// the delay the gate would impose if this probe `fail_transient`s, and
    /// `last_failure` carries the prior `Failed` state's message. The
    /// `Idle` branch of [`admit_through_gate`] returns
    /// [`OpenGated`](Self::OpenGated), not [`Probe`](Self::Probe), so
    /// `last_failure` is always `Some` here today — the field is kept
    /// `Option<String>` to leave room for future admission paths that may
    /// promote without a prior message. These three fields exist so the
    /// manager can emit a truthful
    /// [`ResourceEvent::RetryAttempt`](crate::events::ResourceEvent::RetryAttempt)
    /// without re-reading state (which would race the ticket).
    Probe {
        ticket: RecoveryTicket,
        attempt: u32,
        backoff_on_fail: Duration,
        last_failure: Option<String>,
    },
}

/// Admits a caller through the optional recovery gate.
///
/// Healthy gates (`Idle`) admit immediately with no CAS so regular traffic
/// keeps full pool concurrency. Only callers entering while the gate is in a
/// retryable `Failed` state claim a probe ticket.
pub(super) fn admit_through_gate(gate: &Option<Arc<RecoveryGate>>) -> Result<GateAdmission, Error> {
    let Some(gate) = gate else {
        return Ok(GateAdmission::Open);
    };

    match gate.state() {
        GateState::Idle => Ok(GateAdmission::OpenGated(Arc::clone(gate))),
        GateState::InProgress { .. } => Err(Error::transient(
            "backend recovery in progress, retry later",
        )),
        // Snapshot the prior failure message **before** `try_begin` rotates
        // the gate to `InProgress` — the message is part of the
        // soon-to-be-retired state and would be lost after the CAS lands.
        // Used to publish a truthful `ResourceEvent::RetryAttempt` once the
        // probe is granted; the manager applies its own redaction
        // discipline before this string crosses any external boundary.
        GateState::Failed {
            retry_at,
            message: prior_failure,
            ..
        } => {
            let now = Instant::now();
            if let Some(wait) = remaining_retry_wait(retry_at, now) {
                return Err(Error::exhausted("backend recovering", Some(wait)));
            }
            match gate.try_begin() {
                Ok(ticket) => {
                    let attempt = ticket.attempt();
                    let backoff_on_fail = gate.backoff_for_attempt(attempt);
                    Ok(GateAdmission::Probe {
                        ticket,
                        attempt,
                        backoff_on_fail,
                        last_failure: Some(prior_failure),
                    })
                },
                Err(TryBeginError::AlreadyInProgress(_waiter)) => Err(Error::transient(
                    "backend recovery in progress, retry later",
                )),
                Err(TryBeginError::RetryLater { retry_at }) => {
                    let wait = retry_at.saturating_duration_since(Instant::now());
                    Err(Error::exhausted("backend recovering", Some(wait)))
                },
                Err(TryBeginError::PermanentlyFailed { message }) => Err(Error::permanent(message)),
            }
        },
        GateState::PermanentlyFailed { message } => Err(Error::permanent(message)),
    }
}

/// `true` when an acquire failure says something about the backend's health.
///
/// Only [`ErrorKind::Transient`] and [`ErrorKind::Exhausted`] qualify.
/// [`ErrorKind::Backpressure`] (local capacity exhausted),
/// [`ErrorKind::Revoked`] (credential taint) and
/// [`ErrorKind::CredentialUnavailable`] (credential suspension) are
/// retryable, but they are
/// this process's own state: counting them would push a healthy backend into
/// recovery backoff and fail every acquire whenever the pool saturates.
fn is_backend_health_signal(error: &Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::Transient | ErrorKind::Exhausted { .. }
    )
}

/// Time left before a `Failed` gate admits a probe, or `None` once it is due.
///
/// The retry is due **at** `retry_at`, matching [`RecoveryGate::try_begin`],
/// which only refuses while `now < retry_at`. Taking `now` once and never
/// returning `Some(Duration::ZERO)` keeps the caller from rejecting an
/// already-due probe with an `Exhausted` error whose retry hint is zero.
fn remaining_retry_wait(retry_at: Instant, now: Instant) -> Option<Duration> {
    retry_at
        .checked_duration_since(now)
        .filter(|wait| !wait.is_zero())
}

/// Resolves the ticket granted by [`admit_through_gate`] based on the
/// acquire result. No-op when the admission was [`GateAdmission::Open`]
/// (no gate attached), so callers can always call this unconditionally.
pub(super) fn settle_gate_admission<T>(admission: GateAdmission, result: &Result<T, Error>) {
    match (admission, result) {
        (GateAdmission::Probe { ticket, .. }, Ok(_)) => ticket.resolve(),
        (GateAdmission::Probe { ticket, .. }, Err(e)) if is_backend_health_signal(e) => {
            ticket.fail_transient(e.to_string());
        },
        (GateAdmission::Probe { ticket, .. }, Err(_e)) => {
            // Local-state and non-retryable errors are not backend-health
            // signals; keep the gate open to avoid bricking acquires.
            ticket.resolve();
        },
        (GateAdmission::OpenGated(gate), Err(e)) if is_backend_health_signal(e) => {
            // First backend-health failure on healthy path opens the backoff gate.
            if let Ok(ticket) = gate.try_begin() {
                ticket.fail_transient(e.to_string());
            }
        },
        (GateAdmission::OpenGated(_) | GateAdmission::Open, _) => {},
    }
}

#[cfg(test)]
mod gate_admission_tests {
    use std::time::Duration;

    use super::*;
    use crate::recovery::gate::RecoveryGateConfig;

    fn idle_gate() -> Arc<RecoveryGate> {
        Arc::new(RecoveryGate::new(RecoveryGateConfig {
            max_attempts: 5,
            base_backoff: Duration::from_secs(1),
        }))
    }

    #[test]
    fn local_capacity_and_revoke_errors_do_not_open_the_gate() {
        for error in [
            Error::backpressure("pool full"),
            Error::revoked("tainted by revoke"),
            Error::credential_unavailable(crate::CredentialUnavailableReason::ReauthRequired),
            Error::credential_unavailable(crate::CredentialUnavailableReason::OperationBlocked),
            Error::credential_unavailable(crate::CredentialUnavailableReason::RefreshInFlight),
            Error::credential_unavailable(crate::CredentialUnavailableReason::Rebinding),
            // A credential store outage is not the backend's ill health.
            Error::credential_unavailable(crate::CredentialUnavailableReason::CheckUnavailable),
            Error::credential_unavailable(crate::CredentialUnavailableReason::Absent),
            Error::credential_unavailable(crate::CredentialUnavailableReason::Refused),
            Error::outcome_unknown("unit outcome unknown"),
        ] {
            let gate = idle_gate();
            let admission = admit_through_gate(&Some(Arc::clone(&gate))).expect("idle admits");
            settle_gate_admission::<()>(admission, &Err(error));
            assert!(
                matches!(gate.state(), GateState::Idle),
                "a local-state error must leave a healthy backend's gate idle, got {:?}",
                gate.state()
            );
        }
    }

    #[test]
    fn backend_failures_open_the_gate() {
        for error in [
            Error::transient("connection refused"),
            Error::exhausted("quota", None),
        ] {
            let gate = idle_gate();
            let admission = admit_through_gate(&Some(Arc::clone(&gate))).expect("idle admits");
            settle_gate_admission::<()>(admission, &Err(error));
            assert!(matches!(gate.state(), GateState::Failed { .. }));
        }
    }

    #[test]
    fn probe_hitting_backpressure_resolves_instead_of_extending_backoff() {
        let gate = Arc::new(RecoveryGate::new(RecoveryGateConfig {
            max_attempts: 5,
            base_backoff: Duration::ZERO,
        }));
        gate.try_begin().expect("idle").fail_transient("seed");
        let admission = admit_through_gate(&Some(Arc::clone(&gate))).expect("retry is due");
        assert!(matches!(admission, GateAdmission::Probe { .. }));
        settle_gate_admission::<()>(admission, &Err(Error::backpressure("pool full")));
        assert!(matches!(gate.state(), GateState::Idle));
    }

    #[test]
    fn retry_wait_expires_exactly_at_the_boundary() {
        let now = Instant::now();
        assert_eq!(remaining_retry_wait(now, now), None);
        assert_eq!(
            remaining_retry_wait(now + Duration::from_millis(1), now),
            Some(Duration::from_millis(1))
        );
        assert_eq!(
            remaining_retry_wait(now, now + Duration::from_millis(1)),
            None
        );
    }

    /// #322: after `Failed { retry_at = past }`, concurrent callers must
    /// see **exactly one** `Probe` ticket, not a stampede. The CAS-based
    /// single-probe claim lives in `admit_through_gate`. Each spawned
    /// task parks on a `Barrier` before calling so the 32 attempts
    /// really contend, instead of being serviced one at a time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn expired_failed_state_admits_only_one_probe() {
        let gate = Arc::new(RecoveryGate::new(RecoveryGateConfig {
            max_attempts: 16,
            base_backoff: Duration::from_millis(5),
        }));

        // Drive the gate into Failed { retry_at ≈ past }.
        let ticket = gate.try_begin().expect("first ticket");
        ticket.fail_transient("seed");
        tokio::time::sleep(Duration::from_millis(20)).await;

        async fn contend(
            gate: Arc<RecoveryGate>,
            barrier: Arc<tokio::sync::Barrier>,
        ) -> (u32, u32) {
            // Park here until every task is ready so we really stress
            // the CAS claim.
            barrier.wait().await;
            let some_gate: Option<Arc<RecoveryGate>> = Some(gate);
            match admit_through_gate(&some_gate) {
                Ok(GateAdmission::Probe { ticket, .. }) => {
                    // Hold the probe until the test is done counting so
                    // a second caller can't race in after a fast
                    // resolve/fail cycle.
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    drop(ticket);
                    (1, 0)
                },
                Ok(GateAdmission::Open | GateAdmission::OpenGated(_)) => (0, 1),
                Err(_) => (0, 1),
            }
        }

        let barrier = Arc::new(tokio::sync::Barrier::new(32));
        let mut handles = Vec::with_capacity(32);
        for _ in 0..32 {
            handles.push(tokio::spawn(contend(
                Arc::clone(&gate),
                Arc::clone(&barrier),
            )));
        }

        let mut probes = 0u32;
        let mut blocked = 0u32;
        for h in handles {
            let (p, b) = h.await.expect("admission task");
            probes += p;
            blocked += b;
        }

        assert_eq!(probes, 1, "exactly one Probe ticket must be granted (#322)");
        assert_eq!(
            probes + blocked,
            32,
            "every call must be accounted for: probes={probes}, blocked={blocked}",
        );
    }
}
