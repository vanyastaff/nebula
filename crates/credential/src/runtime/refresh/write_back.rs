//! Durable write-back of refreshed material.
//!
//! A refresh holds the credential's claim across the provider call, so no other
//! state can land meanwhile. Two other writes can. A rename or a tag edit only
//! bumps the row version, and the management path allows it while a refresh is
//! in flight. A change of the hosts the credential may be sent to is refused
//! while one is, but it can pass that check just before the refresh begins, and
//! it moves the material epoch. A write-back fenced only by the pre-provider row
//! would then fail after the provider already consumed the old refresh token,
//! losing the rotated one. This module fences the write-back on the state
//! instead, and re-bases it onto the row that is there when only the display
//! fields or the list of hosts moved.

use nebula_storage_port::{
    CredentialCommit, CredentialPersistence, CredentialPersistenceError, CredentialReplacement,
    CredentialReplacementFence, CredentialSelector, StoredCredential, StoredLiveCredential,
};

use crate::{
    AllowedHosts,
    state_envelope::{allowed_hosts, same_state},
};

/// How many races one write-back absorbs before giving up.
///
/// Each retry re-reads the row, so the bound only matters under a sustained
/// stream of renames; exhausting it reports the last conflict unchanged.
const MAX_REBASES: usize = 3;

/// Whether what a refresh of `observed` brought still belongs to `current`: the
/// row holds the state the refresh was sent with, and nobody decided about it
/// meanwhile.
///
/// The same epoch says so. A moved one says that the state was replaced, even by
/// the same bytes, or that it needs a new login. The one exception is a change
/// of the list of hosts, which stores other bytes around the same state.
pub(super) fn same_refresh_authority(
    observed: &StoredLiveCredential,
    current: &StoredLiveCredential,
) -> bool {
    current.credential_key() == observed.credential_key()
        && (current.material_epoch() == observed.material_epoch()
            || !current.reauth_required()
                && current.data() != observed.data()
                && same_state(current.data(), observed.data()))
}

/// Persist refreshed material built by `build` against `stored`.
///
/// Returns the commit together with the row it was based on, whose display
/// fields are the ones now on record.
///
/// `build` receives the live row the replacement is based on with the hosts that
/// row allows, and must copy its display fields (name, metadata), its version
/// and that list. The replacement is fenced on the material epoch and
/// credential key of that row, so a concurrent change of the state still fails
/// closed. When the row moved but its state is the one the refresh started from,
/// the row is re-read and the replacement rebuilt on it: the change was one of
/// display fields or of hosts and must not cost the refreshed material.
///
/// # Errors
///
/// The replacement's own error when it is not a version conflict, when the
/// re-read row is gone or holds another state, or after [`MAX_REBASES`]
/// consecutive conflicts. [`CredentialPersistenceError::CorruptRecord`] when the
/// list of hosts of the row cannot be read.
pub(crate) async fn write_refreshed<S, F>(
    store: &S,
    selector: &CredentialSelector,
    stored: &StoredLiveCredential,
    build: F,
) -> Result<(CredentialCommit, StoredLiveCredential), CredentialPersistenceError>
where
    S: CredentialPersistence + ?Sized,
    F: Fn(&StoredLiveCredential, Option<&AllowedHosts>) -> CredentialReplacement,
{
    let mut base = stored.clone();
    let mut rebases = 0;
    loop {
        let hosts =
            allowed_hosts(base.data()).map_err(|_| CredentialPersistenceError::CorruptRecord)?;
        let fence = CredentialReplacementFence::new(
            base.material_epoch(),
            base.credential_key().to_owned(),
        );
        let replacement = build(&base, hosts.as_ref()).with_fence(fence);
        let error = match store.replace(selector, replacement).await {
            Ok(commit) => return Ok((commit, base)),
            Err(error @ CredentialPersistenceError::VersionConflict { .. }) => error,
            Err(error) => return Err(error),
        };
        if rebases == MAX_REBASES {
            return Err(error);
        }
        let current = match store.get(selector).await {
            Ok(StoredCredential::Live(current)) => current,
            Ok(StoredCredential::Tombstoned(_)) | Err(_) => return Err(error),
        };
        if !same_refresh_authority(stored, &current) {
            return Err(error);
        }
        base = current;
        rebases += 1;
    }
}
