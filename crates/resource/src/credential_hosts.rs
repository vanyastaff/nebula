//! Whether a credential may go where a row sends it.
//!
//! The owner of a credential may list the hosts it can be sent to
//! ([`AllowedHosts`](nebula_credential::AllowedHosts)); the configuration of a
//! resource says where it sends the credential of a slot
//! ([`ResourceConfig::credential_hosts`](crate::ResourceConfig::credential_hosts)).
//! The two meet at a registration, at a reload of the configuration, and at an
//! install of new material.
//! The last two run under `Manager.admission`, so a new configuration and a new
//! list cannot pass each other.

use nebula_credential::CredentialGuardMetadata;

use crate::{
    error::{CredentialUnavailableReason, Error},
    resource::{Provider, ResourceConfig as _},
};

/// What a person is told; the engine names the slot next to it.
const REFUSED: &str = "a credential may only be sent to the hosts on its list, and this resource \
                       sends it elsewhere or does not say where";

/// Checks the credential of `slot` against what `config` says about it.
pub(crate) fn check<R: Provider>(
    config: &R::Config,
    slot: &str,
    credential: &CredentialGuardMetadata,
) -> Result<(), Error> {
    let Some(allowed) = credential.allowed_hosts() else {
        return Ok(());
    };
    let hosts = config.credential_hosts(slot);
    let refused = hosts
        .iter()
        .flatten()
        .filter(|host| !allowed.allows(host))
        .count();
    if hosts.is_some() && refused == 0 {
        return Ok(());
    }
    // Counts only: names of hosts can say more about a network than belongs in
    // a log.
    tracing::debug!(
        resource.key = %crate::key_of::<R>(),
        slot,
        credential_id = %credential.credential_id(),
        says_where = hosts.is_some(),
        hosts_refused = refused,
        "the credential may only be sent to the hosts on its list"
    );
    Err(refusal::<R>(slot))
}

/// Checks every credential `resource` holds.
pub(crate) fn check_bound<R: Provider>(resource: &R, config: &R::Config) -> Result<(), Error> {
    // Nothing was ever put into a slot.
    if resource.credential_slot_epoch() == 0 {
        return Ok(());
    }
    for slot in R::credential_slot_names() {
        if let Some((_, Some(credential))) = resource.credential_slot_projection(slot) {
            check::<R>(config, slot, &credential)?;
        }
    }
    Ok(())
}

/// The refusal of the credential of `slot`.
pub(crate) fn refusal<R: Provider>(slot: &str) -> Error {
    Error::credential_unavailable(CredentialUnavailableReason::HostNotAllowed)
        .with_detail(REFUSED)
        .in_credential_slot(slot)
        .with_resource_key(crate::key_of::<R>())
}
