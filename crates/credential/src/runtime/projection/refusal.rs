//! What happens to a credential whose material a service refused.
//!
//! A service can stop taking a token before its expiry: the user revoked it, an
//! administrator closed the session, or the service never said how long it
//! lives. Only the call that used the token notices. Its consumer reports the
//! refusal, and the credential is due for the refresh that would otherwise wait
//! for the expiry.
//!
//! The report may come from a worker, which has neither a provider transport nor
//! a refresh claim. It therefore refreshes nothing: it brings the expiry of the
//! row forward ([`CredentialMaterialTransition::Expire`]), and the scheduler of
//! the management runtime renews the row like any other that expired.
//!
//! A refusal is no proof that the token is bad. A node that sends a good token to
//! the wrong address gets a `401` as well, again on every run. So a refresh is
//! brought forward only when it can bring new material, and at most once in
//! [`SETTLE_TIME`]; no refusal ever asks the user for a new login by itself.

use chrono::{DateTime, TimeDelta, Utc};
use nebula_storage_port::{
    CredentialMaterialTransition, CredentialPersistenceError, CredentialReplacement,
    CredentialReplacementFence, RefreshRetryProjection, StoredCredential, StoredCredentialHead,
    StoredLiveCredential,
};
use tokio_util::sync::CancellationToken;

use super::availability::{CredentialObserveError, observe_error, read_head};
use crate::runtime::availability::{CredentialUseAvailability, classify_use};
use crate::service::head::last_validated_at;
use crate::service::ops::StoredState;
use crate::{CredentialId, CredentialKey, CredentialPersistence, CredentialRegistry, TenantScope};

/// How long new material is left alone. A token that the service refuses right
/// after it was issued is not made better by another one.
const SETTLE_TIME: TimeDelta = TimeDelta::minutes(5);

/// How often a report starts over because the row changed under it.
const MAX_ROW_REREADS: u32 = 3;

/// What a [reported refusal](super::CredentialAvailabilityObserver::report_refusal)
/// led to.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialRefusalOutcome {
    /// The credential is due for its refresh, or the refresh is running. New
    /// material usually follows within a minute.
    Refreshing,
    /// The credential already holds newer material than the refused one.
    Replaced,
    /// Nothing changed, and nothing will: the credential cannot be refreshed, it
    /// waits for a new login or an administrator, or its material is so new that
    /// the refusal says nothing about its age.
    Kept,
}

/// The material a service refused, as the consumer received it.
pub(crate) struct RefusedMaterial<'a> {
    pub(crate) scope: &'a TenantScope,
    pub(crate) credential_id: CredentialId,
    pub(crate) expected_key: CredentialKey,
    pub(crate) material_epoch: u64,
}

pub(crate) async fn report_refusal_with(
    store: &dyn CredentialPersistence,
    registry: &CredentialRegistry,
    refused: RefusedMaterial<'_>,
    cancel: CancellationToken,
) -> Result<CredentialRefusalOutcome, CredentialObserveError> {
    let report = async {
        for _ in 0..=MAX_ROW_REREADS {
            if let Some(outcome) = report_once(store, registry, &refused).await? {
                return Ok(outcome);
            }
        }
        Err(CredentialObserveError::Unavailable)
    };
    cancel
        .run_until_cancelled(report)
        .await
        .ok_or(CredentialObserveError::Cancelled)?
}

/// One look at the row; `None` when it changed before it could be marked.
async fn report_once(
    store: &dyn CredentialPersistence,
    registry: &CredentialRegistry,
    refused: &RefusedMaterial<'_>,
) -> Result<Option<CredentialRefusalOutcome>, CredentialObserveError> {
    use CredentialRefusalOutcome::{Kept, Refreshing, Replaced};

    let selector = refused.scope.selector(refused.credential_id);
    let operational_head = read_head(store, &selector, &refused.expected_key).await?;
    let head = operational_head.head();
    match classify_use(operational_head.status()) {
        CredentialUseAvailability::Denied(_) => return Ok(Some(Kept)),
        _ if head.reauth_required() => return Ok(Some(Kept)),
        _ if head.material_epoch().get() as u64 != refused.material_epoch => {
            return Ok(Some(Replaced));
        },
        CredentialUseAvailability::RefreshCrossing => return Ok(Some(Refreshing)),
        CredentialUseAvailability::Admit => {},
    }
    let Some(refresh) = registry
        .get(head.credential_key())
        .ok_or(CredentialObserveError::InvalidState)?
        .operations
        .refresh
    else {
        return Ok(Some(Kept));
    };
    if head.refresh_retry() == Some(RefreshRetryProjection::Never) {
        return Ok(Some(Kept));
    }
    let now = Utc::now();
    if has_expired(head, now) {
        return Ok(Some(Refreshing));
    }
    if last_validated_at(head.metadata()).is_some_and(|issued| now < issued + SETTLE_TIME) {
        return Ok(Some(Kept));
    }

    let stored = match store.get(&selector).await.map_err(observe_error)? {
        StoredCredential::Live(stored) => stored,
        StoredCredential::Tombstoned(_) => return Err(CredentialObserveError::Absent),
    };
    if stored.version() != head.version() {
        return Ok(None);
    }
    let can_refresh = (refresh.can_run)(StoredState::from(&stored))
        .map_err(|_| CredentialObserveError::InvalidState)?;
    if !can_refresh {
        return Ok(Some(Kept));
    }
    match store.replace(&selector, expire(&stored)).await {
        Ok(_) => {
            tracing::info!(
                credential.key = stored.credential_key(),
                credential.material_epoch = refused.material_epoch,
                "a service refused a credential before its expiry; its refresh is due now"
            );
            Ok(Some(Refreshing))
        },
        Err(CredentialPersistenceError::VersionConflict { .. }) => Ok(None),
        // A revoke took over: nothing new will come.
        Err(CredentialPersistenceError::OperationBlocked { .. }) => Ok(Some(Kept)),
        Err(error) => Err(observe_error(error)),
    }
}

/// Whether the row is already due. An expiry that a report brought forward lies
/// at or before the write that did it, so a store whose clock runs ahead of this
/// one is still understood.
fn has_expired(head: &StoredCredentialHead, now: DateTime<Utc>) -> bool {
    head.expires_at()
        .is_some_and(|expiry| expiry <= now.max(head.updated_at()))
}

fn expire(stored: &StoredLiveCredential) -> CredentialReplacement {
    CredentialReplacement::new(
        stored.version(),
        stored.name().map(str::to_owned),
        stored.reauth_required(),
        stored.metadata().clone(),
        CredentialMaterialTransition::Expire,
    )
    .with_fence(CredentialReplacementFence::new(
        stored.material_epoch(),
        stored.credential_key().to_owned(),
    ))
}
