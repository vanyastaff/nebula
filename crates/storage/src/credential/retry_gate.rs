#[cfg(any(test, feature = "sqlite", feature = "postgres"))]
use std::num::NonZeroU8;

use chrono::{DateTime, Utc};
#[cfg(any(feature = "sqlite", feature = "postgres"))]
use nebula_storage_port::CredentialMaterialTransition;
use nebula_storage_port::{
    CredentialPersistenceError, RefreshRetryAdmission, RefreshRetryBlock, RefreshRetryDelay,
    RefreshRetryGate, RefreshRetryTransition,
};
#[cfg(any(test, feature = "sqlite", feature = "postgres"))]
use nebula_storage_port::{
    RefreshRetryDiagnosticCode, RefreshRetryEvidence, RefreshRetryKind, RefreshRetryPhase,
    RefreshRetryProjection,
};

#[cfg(any(test, feature = "sqlite", feature = "postgres"))]
pub(crate) const MODE_NEVER: &str = "never";
#[cfg(any(test, feature = "sqlite", feature = "postgres"))]
pub(crate) const MODE_NOT_BEFORE: &str = "not_before";
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const TRANSITION_PRESERVE: i16 = 0;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const TRANSITION_CLEAR: i16 = 1;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const TRANSITION_SET_NEVER: i16 = 2;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const TRANSITION_SET_AFTER: i16 = 3;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const TRANSITION_SET_OUTCOME_UNKNOWN: i16 = 4;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
#[derive(Default)]
pub(crate) struct EncodedTransition<'a> {
    pub(crate) code: i16,
    pub(crate) delay_seconds: Option<i64>,
    pub(crate) phase: Option<&'static str>,
    pub(crate) kind: Option<&'static str>,
    pub(crate) diagnostic_code: Option<&'a str>,
    pub(crate) unknown_attempts: Option<i32>,
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn encode_transition<'a>(
    transition: &'a RefreshRetryTransition,
) -> Result<EncodedTransition<'a>, CredentialPersistenceError> {
    let seconds = |delay: &RefreshRetryDelay| {
        i64::try_from(delay.as_secs()).map_err(|_| CredentialPersistenceError::CorruptRecord)
    };
    let proven = |code, evidence: &'a RefreshRetryEvidence| EncodedTransition {
        code,
        phase: Some(phase_code(evidence.phase())),
        kind: Some(kind_code(evidence.kind())),
        diagnostic_code: evidence
            .diagnostic_code()
            .map(RefreshRetryDiagnosticCode::as_str),
        ..EncodedTransition::default()
    };
    Ok(match transition {
        RefreshRetryTransition::Preserve => EncodedTransition {
            code: TRANSITION_PRESERVE,
            ..EncodedTransition::default()
        },
        RefreshRetryTransition::Clear => EncodedTransition {
            code: TRANSITION_CLEAR,
            ..EncodedTransition::default()
        },
        RefreshRetryTransition::SetNever { evidence } => proven(TRANSITION_SET_NEVER, evidence),
        RefreshRetryTransition::SetAfter { delay, evidence } => EncodedTransition {
            delay_seconds: Some(seconds(delay)?),
            ..proven(TRANSITION_SET_AFTER, evidence)
        },
        RefreshRetryTransition::SetOutcomeUnknown { delay, attempts } => EncodedTransition {
            code: TRANSITION_SET_OUTCOME_UNKNOWN,
            delay_seconds: Some(seconds(delay)?),
            unknown_attempts: Some(i32::from(attempts.get())),
            ..EncodedTransition::default()
        },
    })
}

/// Encode the gate half of an explicit material-authority transition.
///
/// Advancing material always encodes `Clear`; callers cannot attach an
/// old-epoch gate because that combination is absent from the port type.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn encode_material_transition(
    transition: &CredentialMaterialTransition,
) -> Result<EncodedTransition<'_>, CredentialPersistenceError> {
    match transition {
        CredentialMaterialTransition::Preserve { refresh_retry } => {
            encode_transition(refresh_retry)
        },
        CredentialMaterialTransition::Expire | CredentialMaterialTransition::Rewrite { .. } => {
            encode_transition(&RefreshRetryTransition::Preserve)
        },
        CredentialMaterialTransition::Advance { .. } => Ok(EncodedTransition {
            code: TRANSITION_CLEAR,
            ..EncodedTransition::default()
        }),
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn phase_code(phase: RefreshRetryPhase) -> &'static str {
    match phase {
        RefreshRetryPhase::BeforeDispatch => "before_dispatch",
        RefreshRetryPhase::ProviderConfirmedNotApplied => "provider_confirmed_not_applied",
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn kind_code(kind: RefreshRetryKind) -> &'static str {
    match kind {
        RefreshRetryKind::TransientNetwork => "transient_network",
        RefreshRetryKind::ProviderUnavailable => "provider_unavailable",
        RefreshRetryKind::ProtocolError => "protocol_error",
    }
}

#[cfg(any(test, feature = "sqlite", feature = "postgres"))]
pub(crate) fn decode_evidence(
    phase: &str,
    kind: &str,
    diagnostic_code: Option<String>,
) -> Result<RefreshRetryEvidence, CredentialPersistenceError> {
    let phase = match phase {
        "before_dispatch" => RefreshRetryPhase::BeforeDispatch,
        "provider_confirmed_not_applied" => RefreshRetryPhase::ProviderConfirmedNotApplied,
        _ => return Err(CredentialPersistenceError::CorruptRecord),
    };
    let kind = match kind {
        "transient_network" => RefreshRetryKind::TransientNetwork,
        "provider_unavailable" => RefreshRetryKind::ProviderUnavailable,
        "protocol_error" => RefreshRetryKind::ProtocolError,
        _ => return Err(CredentialPersistenceError::CorruptRecord),
    };
    let diagnostic_code = diagnostic_code
        .map(RefreshRetryDiagnosticCode::parse)
        .transpose()
        .map_err(|_| CredentialPersistenceError::CorruptRecord)?;
    Ok(RefreshRetryEvidence::new(phase, kind, diagnostic_code))
}

/// The gate columns of one row.
///
/// The `refresh_retry_*` columns hold a refusal with its proof, the
/// `refresh_unknown_*` columns an attempt without one. A row never has both.
#[cfg(any(test, feature = "sqlite", feature = "postgres"))]
#[derive(Default)]
pub(crate) struct StoredGate {
    pub(crate) mode: Option<String>,
    pub(crate) not_before: Option<DateTime<Utc>>,
    pub(crate) phase: Option<String>,
    pub(crate) kind: Option<String>,
    pub(crate) diagnostic_code: Option<String>,
    pub(crate) unknown_attempts: Option<i64>,
    pub(crate) unknown_not_before: Option<DateTime<Utc>>,
}

#[cfg(any(test, feature = "sqlite", feature = "postgres"))]
pub(crate) fn decode_gate(
    stored: StoredGate,
) -> Result<Option<RefreshRetryGate>, CredentialPersistenceError> {
    let unknown = match (stored.unknown_attempts, stored.unknown_not_before) {
        (None, None) => None,
        (Some(attempts), Some(not_before)) => Some(RefreshRetryGate::OutcomeUnknown {
            not_before,
            attempts: NonZeroU8::try_from(
                u8::try_from(attempts).map_err(|_| CredentialPersistenceError::CorruptRecord)?,
            )
            .map_err(|_| CredentialPersistenceError::CorruptRecord)?,
        }),
        _ => return Err(CredentialPersistenceError::CorruptRecord),
    };
    match (
        stored.mode.as_deref(),
        stored.not_before,
        stored.phase,
        stored.kind,
        stored.diagnostic_code,
        unknown,
    ) {
        (None, None, None, None, None, unknown) => Ok(unknown),
        (Some(MODE_NEVER), None, Some(phase), Some(kind), code, None) => {
            Ok(Some(RefreshRetryGate::Never {
                evidence: decode_evidence(&phase, &kind, code)?,
            }))
        },
        (Some(MODE_NOT_BEFORE), Some(not_before), Some(phase), Some(kind), code, None) => {
            Ok(Some(RefreshRetryGate::NotBefore {
                not_before,
                evidence: decode_evidence(&phase, &kind, code)?,
            }))
        },
        _ => Err(CredentialPersistenceError::CorruptRecord),
    }
}

#[cfg(any(test, feature = "sqlite", feature = "postgres"))]
pub(crate) fn decode_projection(
    mode: Option<String>,
    not_before: Option<DateTime<Utc>>,
    unknown_not_before: Option<DateTime<Utc>>,
    backend_now: DateTime<Utc>,
) -> Result<Option<RefreshRetryProjection>, CredentialPersistenceError> {
    let not_before = match (mode.as_deref(), not_before, unknown_not_before) {
        (None, None, None) => return Ok(None),
        (Some(MODE_NEVER), None, None) => return Ok(Some(RefreshRetryProjection::Never)),
        (Some(MODE_NOT_BEFORE), Some(not_before), None) | (None, None, Some(not_before)) => {
            not_before
        },
        _ => return Err(CredentialPersistenceError::CorruptRecord),
    };
    Ok((not_before > backend_now).then_some(RefreshRetryProjection::NotBefore { not_before }))
}

pub(crate) fn evaluate_gate(
    gate: Option<&RefreshRetryGate>,
    now: DateTime<Utc>,
) -> Result<RefreshRetryAdmission, CredentialPersistenceError> {
    let Some(gate) = gate else {
        return Ok(RefreshRetryAdmission::Open);
    };
    let remaining = |not_before: &DateTime<Utc>| {
        not_before
            .signed_duration_since(now)
            .to_std()
            .map_err(|_| CredentialPersistenceError::CorruptRecord)
            .and_then(|duration| {
                RefreshRetryDelay::new(duration)
                    .map_err(|_| CredentialPersistenceError::CorruptRecord)
            })
    };
    if gate
        .not_before()
        .is_some_and(|not_before| not_before <= now)
    {
        return Ok(RefreshRetryAdmission::Open);
    }
    Ok(RefreshRetryAdmission::Blocked(match gate {
        RefreshRetryGate::Never { evidence } => RefreshRetryBlock::Never {
            evidence: evidence.clone(),
        },
        RefreshRetryGate::NotBefore {
            not_before,
            evidence,
        } => RefreshRetryBlock::After {
            remaining: remaining(not_before)?,
            evidence: evidence.clone(),
        },
        RefreshRetryGate::OutcomeUnknown {
            not_before,
            attempts,
        } => RefreshRetryBlock::OutcomeUnknown {
            remaining: remaining(not_before)?,
            attempts: *attempts,
        },
    }))
}

#[cfg(any(test, feature = "credential-in-memory"))]
pub(crate) fn apply_transition(
    current: Option<&RefreshRetryGate>,
    transition: &RefreshRetryTransition,
    now: DateTime<Utc>,
) -> Result<Option<RefreshRetryGate>, CredentialPersistenceError> {
    let after = |delay: &RefreshRetryDelay| {
        let seconds = i64::try_from(delay.as_secs())
            .map_err(|_| CredentialPersistenceError::CorruptRecord)?;
        now.checked_add_signed(chrono::Duration::seconds(seconds))
            .ok_or(CredentialPersistenceError::CorruptRecord)
    };
    Ok(match transition {
        RefreshRetryTransition::Preserve => current.cloned(),
        RefreshRetryTransition::Clear => None,
        RefreshRetryTransition::SetNever { evidence } => Some(RefreshRetryGate::Never {
            evidence: evidence.clone(),
        }),
        RefreshRetryTransition::SetAfter { delay, evidence } => Some(RefreshRetryGate::NotBefore {
            not_before: after(delay)?,
            evidence: evidence.clone(),
        }),
        RefreshRetryTransition::SetOutcomeUnknown { delay, attempts } => {
            Some(RefreshRetryGate::OutcomeUnknown {
                not_before: after(delay)?,
                attempts: *attempts,
            })
        },
    })
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn evidence() -> RefreshRetryEvidence {
        RefreshRetryEvidence::new(
            RefreshRetryPhase::BeforeDispatch,
            RefreshRetryKind::TransientNetwork,
            None,
        )
    }

    /// A row as the columns hold it. `None` leaves a column empty.
    fn proven(mode: &str, phase: Option<&str>, kind: &str, code: Option<&str>) -> StoredGate {
        StoredGate {
            mode: Some(mode.to_owned()),
            phase: phase.map(str::to_owned),
            kind: Some(kind.to_owned()),
            diagnostic_code: code.map(str::to_owned),
            ..StoredGate::default()
        }
    }

    fn unknown(attempts: Option<i64>, not_before: Option<DateTime<Utc>>) -> StoredGate {
        StoredGate {
            unknown_attempts: attempts,
            unknown_not_before: not_before,
            ..StoredGate::default()
        }
    }

    #[test]
    fn persisted_codec_rejects_unknown_and_incomplete_tuples() {
        let sent = Some("before_dispatch");
        let network = "transient_network";
        let now = Some(Utc::now());
        for stored in [
            proven("future", sent, network, None),
            proven("never", None, network, None),
            proven("not_before", sent, network, None),
            proven("never", sent, "future_kind", None),
            proven("never", sent, network, Some("free form")),
            unknown(Some(1), None),
            unknown(None, now),
            unknown(Some(0), now),
            unknown(Some(256), now),
            unknown(Some(-1), now),
            StoredGate {
                unknown_attempts: Some(1),
                unknown_not_before: now,
                ..proven("never", sent, network, None)
            },
        ] {
            assert_eq!(
                decode_gate(stored),
                Err(CredentialPersistenceError::CorruptRecord)
            );
        }
    }

    #[test]
    fn a_pause_without_proof_is_read_from_its_own_columns() {
        let now = Utc::now();
        assert_eq!(
            decode_gate(unknown(Some(255), Some(now))),
            Ok(Some(RefreshRetryGate::OutcomeUnknown {
                not_before: now,
                attempts: NonZeroU8::MAX,
            }))
        );
        assert_eq!(decode_gate(StoredGate::default()), Ok(None));
    }

    #[test]
    fn admission_rounds_remaining_up_and_opens_expired_gate() {
        let now = Utc
            .timestamp_opt(1_700_000_000, 0)
            .single()
            .expect("test timestamp");
        let future = RefreshRetryGate::NotBefore {
            not_before: now + chrono::Duration::milliseconds(1_001),
            evidence: evidence(),
        };
        assert!(matches!(
            evaluate_gate(Some(&future), now),
            Ok(RefreshRetryAdmission::Blocked(RefreshRetryBlock::After {
                remaining,
                ..
            })) if remaining.as_secs() == 2
        ));

        let expired = RefreshRetryGate::NotBefore {
            not_before: now,
            evidence: evidence(),
        };
        assert_eq!(
            evaluate_gate(Some(&expired), now),
            Ok(RefreshRetryAdmission::Open)
        );

        let attempts = NonZeroU8::new(3).expect("three is not zero");
        let paused = |milliseconds| RefreshRetryGate::OutcomeUnknown {
            not_before: now + chrono::Duration::milliseconds(milliseconds),
            attempts,
        };
        assert_eq!(
            evaluate_gate(Some(&paused(1_001)), now),
            Ok(RefreshRetryAdmission::Blocked(
                RefreshRetryBlock::OutcomeUnknown {
                    remaining: RefreshRetryDelay::from_seconds(2).expect("two seconds"),
                    attempts,
                }
            ))
        );
        assert_eq!(
            evaluate_gate(Some(&paused(0)), now),
            Ok(RefreshRetryAdmission::Open)
        );
    }

    #[test]
    fn management_projection_uses_absolute_time_and_hides_expired_gates() {
        let now = Utc
            .timestamp_opt(1_700_000_000, 0)
            .single()
            .expect("test timestamp");
        let future = now + chrono::Duration::seconds(30);

        let mode = |mode: &str| Some(mode.to_owned());

        let paused = Ok(Some(RefreshRetryProjection::NotBefore {
            not_before: future,
        }));
        assert_eq!(
            decode_projection(mode("not_before"), Some(future), None, now),
            paused
        );
        assert_eq!(decode_projection(None, None, Some(future), now), paused);
        assert_eq!(
            decode_projection(mode("not_before"), Some(now), None, now),
            Ok(None)
        );
        assert_eq!(decode_projection(None, None, Some(now), now), Ok(None));
        assert_eq!(
            decode_projection(mode("never"), None, None, now),
            Ok(Some(RefreshRetryProjection::Never))
        );
        assert_eq!(
            decode_projection(mode("never"), None, Some(future), now),
            Err(CredentialPersistenceError::CorruptRecord)
        );
    }
}
