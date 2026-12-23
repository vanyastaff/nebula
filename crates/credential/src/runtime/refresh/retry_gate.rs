//! When a refresh that did not bring new material may be sent again: the block
//! for each result, and its installation as the durable gate of the credential.

use std::{num::NonZeroU8, time::Duration};

use nebula_storage_port::{
    CredentialMaterialTransition, CredentialPersistence, CredentialPersistenceError,
    CredentialReplacement, CredentialSelector, MaterialUpdate, RefreshRetryAdmission,
    RefreshRetryBlock, RefreshRetryDelay, RefreshRetryEvidence, RefreshRetryGate,
    RefreshRetryTransition, StoredCredential, StoredLiveCredential,
};

use crate::error::{RefreshNotAppliedContext, RetryAdvice};

/// Pause before a refresh whose outcome is unknown is sent again. It doubles
/// with every attempt in a row that ends this way, up to the longest.
const FIRST_UNKNOWN_OUTCOME_PAUSE: Duration = Duration::from_mins(1);
const LONGEST_UNKNOWN_OUTCOME_PAUSE: Duration = Duration::from_mins(15);

/// The block for a refresh that was proven not to have been applied.
pub(crate) fn block_refused(
    mut context: RefreshNotAppliedContext,
    minimum_backoff: Duration,
) -> RefreshRetryBlock {
    context.apply_min_retry_backoff(minimum_backoff);
    let evidence = RefreshRetryEvidence::new(
        context.phase(),
        context.kind(),
        context.diagnostic_code().cloned(),
    );
    match context.retry() {
        RetryAdvice::Never => RefreshRetryBlock::Never { evidence },
        RetryAdvice::After(remaining) => RefreshRetryBlock::After {
            remaining,
            evidence,
        },
    }
}

/// The block for a refresh whose outcome is unknown, given the gate that let it
/// through.
///
/// The same request goes out again after the pause. If the lost one did take
/// effect at a provider that replaces the refresh token each time, the provider
/// rejects the repeat, and the credential asks for a new login.
pub(crate) fn block_unknown_outcome(
    previous: Option<&RefreshRetryGate>,
    minimum_backoff: Duration,
) -> RefreshRetryBlock {
    let attempts = match previous {
        Some(RefreshRetryGate::OutcomeUnknown { attempts, .. }) => attempts.saturating_add(1),
        _ => NonZeroU8::MIN,
    };
    let doublings = u32::from(attempts.get() - 1);
    let pause = 2_u32
        .checked_pow(doublings)
        .and_then(|factor| FIRST_UNKNOWN_OUTCOME_PAUSE.checked_mul(factor))
        .map_or(LONGEST_UNKNOWN_OUTCOME_PAUSE, |pause| {
            pause.min(LONGEST_UNKNOWN_OUTCOME_PAUSE)
        });
    RefreshRetryBlock::OutcomeUnknown {
        remaining: RefreshRetryDelay::saturating(pause.max(minimum_backoff)),
        attempts,
    }
}

fn transition_to(block: &RefreshRetryBlock) -> RefreshRetryTransition {
    match block {
        RefreshRetryBlock::Never { evidence } => RefreshRetryTransition::SetNever {
            evidence: evidence.clone(),
        },
        RefreshRetryBlock::After {
            remaining,
            evidence,
        } => RefreshRetryTransition::SetAfter {
            delay: *remaining,
            evidence: evidence.clone(),
        },
        RefreshRetryBlock::OutcomeUnknown {
            remaining,
            attempts,
        } => RefreshRetryTransition::SetOutcomeUnknown {
            delay: *remaining,
            attempts: *attempts,
        },
    }
}

const MAX_DISPLAY_RACE_RETRIES: usize = 3;

/// Result of durably installing a retry gate.
pub(crate) enum RetryGateWrite {
    /// The requested gate, or an equivalent already-authoritative gate for the
    /// same refresh material, is now durable.
    Applied(Box<RefreshRetryBlock>),
    /// A newer credential-material epoch superseded the attempted gate.
    Superseded(CredentialPersistenceError),
    /// Persistence definitely rejected the gate transition.
    DefiniteFailure(CredentialPersistenceError),
    /// A persistence write or reconciliation-read acknowledgement was
    /// genuinely ambiguous, so the transition may have committed.
    ///
    /// Bounded display-CAS churn is a definite conflict and never enters this
    /// variant. The refresh claim must be retained.
    OutcomeUnknown,
}

/// Result of durably marking an unchanged credential as requiring reauth.
pub(crate) enum ReauthWrite {
    /// The row now durably carries `reauth_required = true`.
    Applied,
    /// New credential material superseded the old reauth decision.
    Superseded(CredentialPersistenceError),
    /// Persistence definitely rejected the transition.
    DefiniteFailure(CredentialPersistenceError),
    /// A persistence commit/read acknowledgement is genuinely uncertain.
    OutcomeUnknown,
}

/// Install a retry gate without losing a concurrent display-only mutation.
///
/// A CAS conflict is re-read and retried only while the durable material epoch
/// still identifies the same refresh authority. Material replacement advances
/// that epoch even when the serialized bytes happen to be identical and
/// supersedes the old provider result. Repeated display churn is bounded and
/// fails closed so it cannot turn a result into an immediate duplicate provider
/// request.
pub(crate) async fn persist_retry_gate<S>(
    store: &S,
    selector: &CredentialSelector,
    observed: StoredLiveCredential,
    block: RefreshRetryBlock,
) -> RetryGateWrite
where
    S: CredentialPersistence + ?Sized,
{
    let transition = transition_to(&block);
    let baseline_epoch = observed.material_epoch();
    let mut current = observed;
    let mut last_conflict = None;

    for _ in 0..MAX_DISPLAY_RACE_RETRIES {
        let replacement =
            unchanged_replacement(&current, current.reauth_required(), transition.clone());
        match store.replace(selector, replacement).await {
            Ok(_) => return RetryGateWrite::Applied(Box::new(block)),
            Err(CredentialPersistenceError::OutcomeUnknown) => {
                return RetryGateWrite::OutcomeUnknown;
            },
            Err(conflict @ CredentialPersistenceError::VersionConflict { .. }) => {
                last_conflict = Some(conflict);
                let latest = match store.get(selector).await {
                    Ok(StoredCredential::Live(latest)) => latest,
                    Ok(StoredCredential::Tombstoned(_)) => {
                        return RetryGateWrite::Superseded(CredentialPersistenceError::NotFound);
                    },
                    Err(CredentialPersistenceError::OutcomeUnknown) => {
                        return RetryGateWrite::OutcomeUnknown;
                    },
                    Err(error) => return RetryGateWrite::DefiniteFailure(error),
                };
                if !same_refresh_authority(baseline_epoch, &latest) {
                    return RetryGateWrite::Superseded(conflict);
                }
                match store.refresh_retry_snapshot(selector).await {
                    Ok(snapshot) => match snapshot.admission() {
                        RefreshRetryAdmission::Blocked(block) => {
                            return RetryGateWrite::Applied(Box::new(block.clone()));
                        },
                        RefreshRetryAdmission::Open => current = latest,
                    },
                    Err(CredentialPersistenceError::OutcomeUnknown) => {
                        return RetryGateWrite::OutcomeUnknown;
                    },
                    Err(error) => return RetryGateWrite::DefiniteFailure(error),
                }
            },
            Err(error) => return RetryGateWrite::DefiniteFailure(error),
        }
    }

    RetryGateWrite::DefiniteFailure(
        last_conflict.unwrap_or(CredentialPersistenceError::CorruptRecord),
    )
}

/// Persist `reauth_required = true`, advancing refresh authority while merging
/// concurrent display-only writes.
pub(crate) async fn persist_reauth_required<S>(
    store: &S,
    selector: &CredentialSelector,
    observed: StoredLiveCredential,
) -> ReauthWrite
where
    S: CredentialPersistence + ?Sized,
{
    let baseline_epoch = observed.material_epoch();
    let mut current = observed;
    let mut last_conflict = None;

    for _ in 0..MAX_DISPLAY_RACE_RETRIES {
        let replacement = reauth_replacement(&current);
        match store.replace(selector, replacement).await {
            Ok(_) => return ReauthWrite::Applied,
            Err(CredentialPersistenceError::OutcomeUnknown) => {
                return ReauthWrite::OutcomeUnknown;
            },
            Err(conflict @ CredentialPersistenceError::VersionConflict { .. }) => {
                last_conflict = Some(conflict);
                let latest = match store.get(selector).await {
                    Ok(StoredCredential::Live(latest)) => latest,
                    Ok(StoredCredential::Tombstoned(_)) => {
                        return ReauthWrite::Superseded(CredentialPersistenceError::NotFound);
                    },
                    Err(CredentialPersistenceError::OutcomeUnknown) => {
                        return ReauthWrite::OutcomeUnknown;
                    },
                    Err(error) => return ReauthWrite::DefiniteFailure(error),
                };
                if latest.reauth_required() {
                    return ReauthWrite::Applied;
                }
                if !same_refresh_authority(baseline_epoch, &latest) {
                    return ReauthWrite::Superseded(conflict);
                }
                current = latest;
            },
            Err(error) => return ReauthWrite::DefiniteFailure(error),
        }
    }

    ReauthWrite::DefiniteFailure(last_conflict.unwrap_or(CredentialPersistenceError::CorruptRecord))
}

fn unchanged_replacement(
    current: &StoredLiveCredential,
    reauth_required: bool,
    transition: RefreshRetryTransition,
) -> CredentialReplacement {
    CredentialReplacement::new(
        current.version(),
        current.name().map(str::to_owned),
        reauth_required,
        current.metadata().clone(),
        CredentialMaterialTransition::preserve(transition),
    )
}

/// The durable reauthentication decision advances refresh authority over the
/// stored material without rewriting it.
fn reauth_replacement(current: &StoredLiveCredential) -> CredentialReplacement {
    CredentialReplacement::new(
        current.version(),
        current.name().map(str::to_owned),
        true,
        current.metadata().clone(),
        CredentialMaterialTransition::advance(MaterialUpdate::Unchanged),
    )
}

fn same_refresh_authority(
    baseline_epoch: nebula_storage_port::CredentialMaterialEpoch,
    current: &StoredLiveCredential,
) -> bool {
    baseline_epoch == current.material_epoch()
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::error::{
        RefreshDiagnosticCode, RefreshErrorKind, RefreshFailureSpec, RefreshNotAppliedPhase,
        RetryDelay,
    };

    fn refusal(retry: RetryAdvice) -> RefreshNotAppliedContext {
        let code = RefreshDiagnosticCode::parse("oauth.server_error")
            .expect("fixed diagnostic code is valid");
        RefreshNotAppliedContext::from_spec(
            RefreshNotAppliedPhase::ProviderConfirmedNotApplied,
            RefreshFailureSpec::new(RefreshErrorKind::ProviderUnavailable, retry)
                .with_diagnostic_code(code),
        )
    }

    fn seconds(seconds: u64) -> RetryDelay {
        RetryDelay::from_seconds(seconds).expect("test delay is in range")
    }

    #[test]
    fn a_refusal_keeps_its_proof_and_its_advice() {
        let evidence = RefreshRetryEvidence::new(
            RefreshNotAppliedPhase::ProviderConfirmedNotApplied,
            RefreshErrorKind::ProviderUnavailable,
            RefreshDiagnosticCode::parse("oauth.server_error").ok(),
        );

        let after = block_refused(refusal(RetryAdvice::After(seconds(7))), Duration::ZERO);
        assert_eq!(
            transition_to(&after),
            RefreshRetryTransition::SetAfter {
                delay: seconds(7),
                evidence: evidence.clone(),
            }
        );
        let never = block_refused(refusal(RetryAdvice::Never), Duration::from_mins(1));
        assert_eq!(
            transition_to(&never),
            RefreshRetryTransition::SetNever { evidence }
        );
        // The type of the credential may ask for more patience.
        assert!(matches!(
            block_refused(refusal(RetryAdvice::After(seconds(7))), Duration::from_mins(1)),
            RefreshRetryBlock::After { remaining, .. } if remaining == seconds(60)
        ));
    }

    #[test]
    fn the_pause_after_an_unknown_outcome_doubles_up_to_a_quarter_of_an_hour() {
        let mut gate = None;
        let mut pauses = Vec::new();
        for _ in 0..300 {
            let block = block_unknown_outcome(gate.as_ref(), Duration::ZERO);
            let RefreshRetryBlock::OutcomeUnknown {
                remaining,
                attempts,
            } = block
            else {
                panic!("an unknown outcome has no proof");
            };
            assert_eq!(
                transition_to(&block),
                RefreshRetryTransition::SetOutcomeUnknown {
                    delay: remaining,
                    attempts,
                }
            );
            pauses.push(remaining.as_secs() / 60);
            gate = Some(RefreshRetryGate::OutcomeUnknown {
                not_before: Utc::now(),
                attempts,
            });
        }
        assert_eq!(pauses[..6], [1, 2, 4, 8, 15, 15]);
        assert!(pauses[6..].iter().all(|minutes| *minutes == 15));
    }

    #[test]
    fn an_unknown_outcome_after_a_refusal_counts_from_one() {
        let refused = RefreshRetryGate::NotBefore {
            not_before: Utc::now(),
            evidence: RefreshRetryEvidence::new(
                RefreshNotAppliedPhase::BeforeDispatch,
                RefreshErrorKind::TransientNetwork,
                None,
            ),
        };
        assert_eq!(
            block_unknown_outcome(Some(&refused), Duration::ZERO),
            RefreshRetryBlock::OutcomeUnknown {
                remaining: seconds(60),
                attempts: NonZeroU8::MIN,
            }
        );
        assert_eq!(
            block_unknown_outcome(None, Duration::from_hours(1)),
            RefreshRetryBlock::OutcomeUnknown {
                remaining: seconds(3600),
                attempts: NonZeroU8::MIN,
            },
            "the credential type may ask for a longer pause"
        );
    }
}
