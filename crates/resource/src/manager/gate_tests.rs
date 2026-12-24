use super::*;
use crate::{
    CredentialUnavailableReason,
    recovery::gate::{GateState, RecoveryGate, RecoveryGateConfig},
};

/// A gate that the next failure closes.
fn strict_gate() -> RecoveryGate {
    RecoveryGate::new(RecoveryGateConfig {
        failures: std::num::NonZeroU32::MIN,
        base_backoff: Duration::ZERO,
        ..RecoveryGateConfig::DEFAULT
    })
}

fn settle(gate: &RecoveryGate, error: &Error, took: Duration) {
    let pass = gate.try_pass().expect("the attempt is due at once");
    settle_failed_checkout(pass, error, took);
}

/// Everything that says nothing about the service.
fn local_errors() -> Vec<Error> {
    let mut errors = vec![
        Error::backpressure("pool full"),
        Error::cancelled(),
        Error::revoked("tainted by revoke"),
    ];
    errors.extend(
        [
            CredentialUnavailableReason::ReauthRequired,
            CredentialUnavailableReason::OperationBlocked,
            CredentialUnavailableReason::RefreshInFlight,
            CredentialUnavailableReason::Rebinding,
            // A credential store outage is not the backend's ill health.
            CredentialUnavailableReason::CheckUnavailable,
            CredentialUnavailableReason::Absent,
            CredentialUnavailableReason::Refused,
        ]
        .map(Error::credential_unavailable),
    );
    errors
}

/// Errors of a service that is there: it refuses the login, or asks to come
/// back later.
fn answers() -> [Error; 3] {
    [
        Error::permanent("password refused"),
        Error::exhausted("too many connections", None),
        Error::outcome_unknown("unit outcome unknown"),
    ]
}

#[test]
fn local_errors_and_answers_do_not_close_the_gate() {
    for error in local_errors().into_iter().chain(answers()) {
        let gate = strict_gate();
        settle(&gate, &error, Duration::ZERO);
        assert!(
            matches!(gate.state(), GateState::Idle),
            "{error} must leave a healthy backend's gate open, got {:?}",
            gate.state()
        );
    }
}

#[test]
fn a_backend_that_cannot_be_reached_closes_the_gate() {
    let gate = strict_gate();
    settle(
        &gate,
        &Error::transient("connection refused"),
        Duration::ZERO,
    );
    assert!(matches!(gate.state(), GateState::Failed { attempt: 1, .. }));
}

/// A connect that hangs ends as `Backpressure`, like a full pool, but only
/// after the caller waited for it.
#[test]
fn a_checkout_that_ran_out_of_time_closes_the_gate_after_a_real_wait() {
    let error = Error::backpressure("hooks did not complete in time");
    let gate = strict_gate();
    settle(
        &gate,
        &error,
        MIN_SILENCE.saturating_sub(Duration::from_millis(1)),
    );
    assert!(matches!(gate.state(), GateState::Idle));
    settle(&gate, &error, MIN_SILENCE);
    assert!(matches!(gate.state(), GateState::Failed { .. }));
}

/// The attempt of a closed gate that failed on this side was never made. The
/// callers behind it must neither wait longer for it nor all go at once.
#[test]
fn an_attempt_that_failed_on_this_side_stays_to_be_made() {
    for error in local_errors() {
        let gate = strict_gate();
        settle(&gate, &Error::transient("down"), Duration::ZERO);
        settle(&gate, &error, Duration::ZERO);
        assert!(
            matches!(gate.state(), GateState::Failed { attempt: 1, .. }),
            "{error}: got {:?}",
            gate.state()
        );
        let next = gate.try_pass().expect("the attempt is still due");
        assert_eq!(next.probe().map(|(attempt, ..)| attempt), Some(2));
    }
}

/// An answer opens the gate, a refusal included: each caller then gets its
/// own.
#[test]
fn an_attempt_the_service_refused_opens_the_gate() {
    for error in answers() {
        let gate = strict_gate();
        settle(&gate, &Error::transient("down"), Duration::ZERO);
        settle(&gate, &error, Duration::ZERO);
        assert!(matches!(gate.state(), GateState::Idle), "{error}");
    }
}
