//! An in-memory single-row store that applies one scripted concurrent write.

use std::time::Duration;

use chrono::{DateTime, Utc};
use nebula_storage_port::store::{CredentialOperationKind, CredentialOperationStatus};
use nebula_storage_port::{
    CredentialAdmissionEpoch, CredentialAlreadyExistsKey, CredentialCommit, CredentialCreate,
    CredentialMaterialEpoch, CredentialMaterialTransition, CredentialOwner, CredentialPersistence,
    CredentialPersistenceError, CredentialReplacement, CredentialReplacementFence,
    CredentialSelector, CredentialTombstone, RefreshRetryAdmission, RefreshRetryBlock,
    RefreshRetryDelay, RefreshRetryEvidence, RefreshRetryGate, RefreshRetryKind, RefreshRetryPhase,
    RefreshRetrySnapshot, RefreshRetryTransition, SecretBytes, StoredCredential,
    StoredCredentialHead, StoredCredentialOperationalHead, StoredLiveCredential,
    StoredTombstonedCredential,
};
use parking_lot::Mutex;
use serde_json::{Map, Value};

use super::fixtures::{limited_payload, test_owner};
use crate::{AllowedHosts, CredentialId};

/// A write by another replica that lands inside the operation under test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Race {
    /// A rename between the first material load and the reload before dispatch.
    RenameBeforeDispatch,
    /// A byte-identical material replacement in that same window.
    MaterialBeforeDispatch,
    /// Such a replacement whose own refresh was then refused for good.
    GatedMaterialBeforeDispatch,
    /// A reauthentication flag in that same window, without a new epoch.
    ReauthBeforeDispatch,
    /// A revoke in that same window.
    RevokeBeforeDispatch,
    /// A byte-identical material replacement just before the first replacement.
    MaterialBeforeFirstWrite,
    /// A reauthentication decision just before the first replacement.
    ReauthBeforeFirstWrite,
    /// A permanent retry gate just before the first replacement.
    GateBeforeFirstWrite,
    /// A revoke just before the first replacement.
    RevokeBeforeFirstWrite,
    /// A limit to this host just before the first replacement.
    HostsBeforeFirstWrite(&'static str),
    /// The same, together with a reauthentication decision.
    HostsAndReauthBeforeFirstWrite(&'static str),
    /// A rename just before the first replacement.
    RenameBeforeFirstWrite,
    /// A rename just before every replacement.
    RenameBeforeEveryWrite,
}

impl Race {
    fn before_dispatch(
        self,
        row: &StoredLiveCredential,
    ) -> Result<Option<StoredCredential>, CredentialPersistenceError> {
        Ok(Some(match self {
            Self::RenameBeforeDispatch => renamed(row, "renamed-before-dispatch")?,
            Self::MaterialBeforeDispatch => with_new_material_epoch(row)?,
            Self::GatedMaterialBeforeDispatch => rewritten(
                row,
                Changes {
                    material_epoch: row.material_epoch().next()?,
                    refresh_retry_gate: Some(permanent_gate()),
                    ..Changes::none(row)
                },
            )?,
            Self::ReauthBeforeDispatch => rewritten(
                row,
                Changes {
                    reauth_required: true,
                    ..Changes::none(row)
                },
            )?,
            Self::RevokeBeforeDispatch => tombstone_of(row)?,
            _ => return Ok(None),
        }))
    }

    fn before_write(
        self,
        first: bool,
        row: &StoredLiveCredential,
    ) -> Result<Option<StoredCredential>, CredentialPersistenceError> {
        Ok(Some(match self {
            Self::RenameBeforeEveryWrite => renamed(row, "renamed-concurrently")?,
            Self::RenameBeforeFirstWrite if first => renamed(row, "renamed-concurrently")?,
            Self::MaterialBeforeFirstWrite if first => with_new_material_epoch(row)?,
            Self::ReauthBeforeFirstWrite if first => rewritten(
                row,
                Changes {
                    material_epoch: row.material_epoch().next()?,
                    refresh_retry_gate: None,
                    reauth_required: true,
                    ..Changes::none(row)
                },
            )?,
            Self::GateBeforeFirstWrite if first => rewritten(
                row,
                Changes {
                    refresh_retry_gate: Some(permanent_gate()),
                    ..Changes::none(row)
                },
            )?,
            Self::HostsBeforeFirstWrite(host) if first => limited(row, host, false)?,
            Self::HostsAndReauthBeforeFirstWrite(host) if first => limited(row, host, true)?,
            Self::RevokeBeforeFirstWrite if first => tombstone_of(row)?,
            _ => return Ok(None),
        }))
    }
}

/// Reads that stop working part-way through the operation under test.
#[derive(Debug, Clone, Copy)]
struct Outage {
    served: u32,
    error: CredentialPersistenceError,
}

impl Outage {
    fn check(outage: Option<Self>, read: u32) -> Result<(), CredentialPersistenceError> {
        match outage {
            Some(Self { served, error }) if read > served => Err(error),
            _ => Ok(()),
        }
    }
}

#[derive(Debug)]
pub(super) struct ScriptedStore {
    row: Mutex<StoredCredential>,
    race: Option<Race>,
    replace_error: Option<CredentialPersistenceError>,
    tombstone_error: Option<CredentialPersistenceError>,
    replacements: Mutex<u32>,
    last_fence: Mutex<Option<CredentialReplacementFence>>,
    material_reads: Mutex<u32>,
    material_outage: Option<Outage>,
    /// Served to every material read in place of the current row.
    cached_material: Option<StoredCredential>,
    retry_reads: Mutex<u32>,
    retry_outage: Option<Outage>,
    head_reads: Mutex<u32>,
    /// Operation-status reads still answering an in-flight refresh.
    refresh_in_flight_checks: Mutex<u32>,
    /// Whether that refresh commits new material once it stops answering.
    refresh_commits: bool,
    /// The backend clock. It stands still until a test advances it.
    clock: Mutex<DateTime<Utc>>,
}

impl ScriptedStore {
    pub(super) fn new(row: StoredCredential) -> Self {
        Self {
            row: Mutex::new(row),
            race: None,
            replace_error: None,
            tombstone_error: None,
            replacements: Mutex::new(0),
            last_fence: Mutex::new(None),
            material_reads: Mutex::new(0),
            material_outage: None,
            cached_material: None,
            retry_reads: Mutex::new(0),
            retry_outage: None,
            head_reads: Mutex::new(0),
            refresh_in_flight_checks: Mutex::new(0),
            refresh_commits: false,
            clock: Mutex::new(Utc::now()),
        }
    }

    pub(super) fn racing(row: StoredCredential, race: Race) -> Self {
        Self {
            race: Some(race),
            ..Self::new(row)
        }
    }

    pub(super) fn failing_replace(
        row: StoredCredential,
        replace_error: CredentialPersistenceError,
    ) -> Self {
        Self {
            replace_error: Some(replace_error),
            ..Self::new(row)
        }
    }

    /// The write that ends a confirmed revoke fails.
    pub(super) fn failing_tombstone(
        row: StoredCredential,
        tombstone_error: CredentialPersistenceError,
    ) -> Self {
        Self {
            tombstone_error: Some(tombstone_error),
            ..Self::new(row)
        }
    }

    /// Material reads fail once the first `served` of them were answered.
    pub(super) fn losing_material_reads(
        mut self,
        served: u32,
        error: CredentialPersistenceError,
    ) -> Self {
        self.material_outage = Some(Outage { served, error });
        self
    }

    /// Reads of the epoch and retry gate fail once the first `served` of them
    /// were answered.
    pub(super) fn losing_retry_reads(
        mut self,
        served: u32,
        error: CredentialPersistenceError,
    ) -> Self {
        self.retry_outage = Some(Outage { served, error });
        self
    }

    /// Material reads keep answering with the row as it is now, like a cache
    /// that does not hear about another replica's write.
    pub(super) fn caching_material(mut self) -> Self {
        self.cached_material = Some(self.snapshot());
        self
    }

    /// A refresh by another replica crosses the provider boundary for the
    /// first `checks` operation-status reads, then commits new material when
    /// `commits`.
    pub(super) fn refresh_in_flight(row: StoredCredential, checks: u32, commits: bool) -> Self {
        Self {
            refresh_in_flight_checks: Mutex::new(checks),
            refresh_commits: commits,
            ..Self::new(row)
        }
    }

    pub(super) fn snapshot(&self) -> StoredCredential {
        self.row.lock().clone()
    }

    #[track_caller]
    pub(super) fn live_snapshot(&self) -> StoredLiveCredential {
        match self.snapshot() {
            StoredCredential::Live(live) => live,
            StoredCredential::Tombstoned(_) => panic!("the scripted row must still be live"),
        }
    }

    /// Tombstone the row from outside the operation under test.
    pub(super) fn revoke(&self) {
        let mut row = self.row.lock();
        let revoked = tombstone_of(row.as_live().expect("only a live row can be revoked"))
            .expect("fixture has tombstone headroom");
        *row = revoked;
    }

    /// Commit new material from outside the operation under test.
    pub(super) fn replace_material(&self) {
        let mut row = self.row.lock();
        let replaced =
            with_new_material_epoch(row.as_live().expect("only a live row has material"))
                .expect("fixture has epoch headroom");
        *row = replaced;
    }

    pub(super) fn replacement_count(&self) -> u32 {
        *self.replacements.lock()
    }

    /// The fence the latest replacement carried.
    pub(super) fn last_fence(&self) -> Option<CredentialReplacementFence> {
        self.last_fence.lock().clone()
    }

    /// Reads that returned the encrypted-at-rest material.
    pub(super) fn material_read_count(&self) -> u32 {
        *self.material_reads.lock()
    }

    /// Reads that returned only the secret-free head.
    pub(super) fn head_read_count(&self) -> u32 {
        *self.head_reads.lock()
    }

    pub(super) fn advance_clock(&self, by: Duration) {
        let by = chrono::Duration::from_std(by).expect("test clock step is representable");
        *self.clock.lock() += by;
    }

    fn now(&self) -> DateTime<Utc> {
        *self.clock.lock()
    }

    fn status(
        &self,
        selector: &CredentialSelector,
    ) -> Result<CredentialOperationStatus, CredentialPersistenceError> {
        let mut row = self.row.lock();
        let live = select_live(&row, selector)?;
        let mut remaining = self.refresh_in_flight_checks.lock();
        if *remaining > 0 {
            *remaining -= 1;
            if *remaining > 0 || !self.refresh_commits {
                return Ok(CredentialOperationStatus::InFlight {
                    operation: CredentialOperationKind::Refresh,
                });
            }
            *row = with_new_material_epoch(live)?;
        }
        open_status(select_live(&row, selector)?)
    }

    fn retry_admission(
        &self,
        live: &StoredLiveCredential,
    ) -> Result<RefreshRetryAdmission, CredentialPersistenceError> {
        let block = match live.refresh_retry_gate() {
            None => return Ok(RefreshRetryAdmission::Open),
            Some(RefreshRetryGate::Never { evidence }) => RefreshRetryBlock::Never {
                evidence: evidence.clone(),
            },
            Some(RefreshRetryGate::NotBefore {
                not_before,
                evidence,
            }) => {
                let Some(remaining) = self.remaining(*not_before)? else {
                    return Ok(RefreshRetryAdmission::Open);
                };
                RefreshRetryBlock::After {
                    remaining,
                    evidence: evidence.clone(),
                }
            },
            Some(RefreshRetryGate::OutcomeUnknown {
                not_before,
                attempts,
            }) => {
                let Some(remaining) = self.remaining(*not_before)? else {
                    return Ok(RefreshRetryAdmission::Open);
                };
                RefreshRetryBlock::OutcomeUnknown {
                    remaining,
                    attempts: *attempts,
                }
            },
        };
        Ok(RefreshRetryAdmission::Blocked(block))
    }

    /// What is left until `not_before`, unless it has passed.
    fn remaining(
        &self,
        not_before: DateTime<Utc>,
    ) -> Result<Option<RefreshRetryDelay>, CredentialPersistenceError> {
        let remaining = not_before - self.now();
        if remaining <= chrono::Duration::zero() {
            return Ok(None);
        }
        remaining
            .to_std()
            .ok()
            .and_then(|remaining| RefreshRetryDelay::new(remaining).ok())
            .map(Some)
            .ok_or(CredentialPersistenceError::CorruptRecord)
    }

    // Synchronous so the trait futures hold no lock across an `.await`.
    fn replace_sync(
        &self,
        selector: &CredentialSelector,
        replacement: &CredentialReplacement,
    ) -> Result<CredentialCommit, CredentialPersistenceError> {
        // Counted before the row is checked, so a write aimed at a tombstone
        // still shows.
        let first = {
            let mut replacements = self.replacements.lock();
            *replacements += 1;
            *replacements == 1
        };
        *self.last_fence.lock() = replacement.fence().cloned();
        let mut row = self.row.lock();
        let current = select_live(&row, selector)?.clone();
        if let Some(error) = self.replace_error {
            return Err(error);
        }

        let expected = replacement.expected_version();
        if let Some(race) = self.race
            && let Some(raced) = race.before_write(first, &current)?
        {
            let actual = raced.version();
            *row = raced;
            return Err(CredentialPersistenceError::VersionConflict { expected, actual });
        }
        if expected != current.version() {
            return Err(CredentialPersistenceError::VersionConflict {
                expected,
                actual: current.version(),
            });
        }

        let version = current.version().next_live()?;
        let updated_at = self.now();
        let transition = replacement.material_transition();
        let (material_epoch, refresh_retry_gate) = match transition {
            CredentialMaterialTransition::Advance { .. } => {
                (current.material_epoch().next()?, None)
            },
            CredentialMaterialTransition::Preserve { refresh_retry } => (
                current.material_epoch(),
                retry_gate_after(refresh_retry, current.refresh_retry_gate(), updated_at)?,
            ),
            CredentialMaterialTransition::Expire => (
                current.material_epoch(),
                current.refresh_retry_gate().cloned(),
            ),
            CredentialMaterialTransition::Rewrite { .. } => (
                current.material_epoch().next()?,
                current.refresh_retry_gate().cloned(),
            ),
        };
        let (data, state_kind, state_version, expires_at) = match transition.material() {
            Some(material) => (
                material.data().clone(),
                material.state_kind().to_owned(),
                material.state_version(),
                material.expires_at(),
            ),
            None => (
                current.data().clone(),
                current.state_kind().to_owned(),
                current.state_version(),
                if transition.expires_material() {
                    Some(
                        current
                            .expires_at()
                            .map_or(updated_at, |at| at.min(updated_at)),
                    )
                } else {
                    current.expires_at()
                },
            ),
        };
        *row = StoredLiveCredential::new(
            current.credential_id(),
            replacement.name().map(str::to_owned),
            current.credential_key().to_owned(),
            data,
            state_kind,
            state_version,
            version,
            material_epoch,
            current.created_at(),
            updated_at,
            expires_at,
            replacement.reauth_required(),
            replacement.metadata().clone(),
            refresh_retry_gate,
        )?
        .into();
        CredentialCommit::live(
            current.credential_id(),
            version,
            current.created_at(),
            updated_at,
        )
    }
}

fn select<'a>(
    row: &'a StoredCredential,
    selector: &CredentialSelector,
) -> Result<&'a StoredCredential, CredentialPersistenceError> {
    if selector.owner() == &test_owner() && row.credential_id() == selector.credential_id() {
        Ok(row)
    } else {
        Err(CredentialPersistenceError::NotFound)
    }
}

fn select_live<'a>(
    row: &'a StoredCredential,
    selector: &CredentialSelector,
) -> Result<&'a StoredLiveCredential, CredentialPersistenceError> {
    select(row, selector)?
        .as_live()
        .ok_or(CredentialPersistenceError::NotFound)
}

fn retry_gate_after(
    transition: &RefreshRetryTransition,
    current: Option<&RefreshRetryGate>,
    updated_at: DateTime<Utc>,
) -> Result<Option<RefreshRetryGate>, CredentialPersistenceError> {
    let after = |delay: &RefreshRetryDelay| {
        chrono::Duration::from_std(delay.get())
            .map(|delay| updated_at + delay)
            .map_err(|_| CredentialPersistenceError::CorruptRecord)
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

/// The parts of a row a concurrent writer may change.
struct Changes {
    name: Option<String>,
    metadata: Map<String, Value>,
    material_epoch: CredentialMaterialEpoch,
    refresh_retry_gate: Option<RefreshRetryGate>,
    reauth_required: bool,
    data: SecretBytes,
}

impl Changes {
    fn none(current: &StoredLiveCredential) -> Self {
        Self {
            name: current.name().map(str::to_owned),
            metadata: current.metadata().clone(),
            material_epoch: current.material_epoch(),
            refresh_retry_gate: current.refresh_retry_gate().cloned(),
            reauth_required: current.reauth_required(),
            data: current.data().clone(),
        }
    }
}

/// `current` once somebody said that it may be sent to `host` only.
fn limited(
    current: &StoredLiveCredential,
    host: &str,
    reauth_required: bool,
) -> Result<StoredCredential, CredentialPersistenceError> {
    let hosts = AllowedHosts::parse([host]).expect("the race names a host");
    rewritten(
        current,
        Changes {
            material_epoch: current.material_epoch().next()?,
            data: limited_payload(current, &hosts).into(),
            reauth_required,
            ..Changes::none(current)
        },
    )
}

/// `current` one version later.
fn rewritten(
    current: &StoredLiveCredential,
    changes: Changes,
) -> Result<StoredCredential, CredentialPersistenceError> {
    Ok(StoredLiveCredential::new(
        current.credential_id(),
        changes.name,
        current.credential_key().to_owned(),
        changes.data,
        current.state_kind().to_owned(),
        current.state_version(),
        current.version().next_live()?,
        changes.material_epoch,
        current.created_at(),
        Utc::now(),
        current.expires_at(),
        changes.reauth_required,
        changes.metadata,
        changes.refresh_retry_gate,
    )?
    .into())
}

fn permanent_gate() -> RefreshRetryGate {
    RefreshRetryGate::Never {
        evidence: RefreshRetryEvidence::new(
            RefreshRetryPhase::BeforeDispatch,
            RefreshRetryKind::ProtocolError,
            None,
        ),
    }
}

/// A material replacement that kept the same bytes: only the epoch tells it
/// apart from the material it replaced.
fn with_new_material_epoch(
    current: &StoredLiveCredential,
) -> Result<StoredCredential, CredentialPersistenceError> {
    rewritten(
        current,
        Changes {
            material_epoch: current.material_epoch().next()?,
            refresh_retry_gate: None,
            ..Changes::none(current)
        },
    )
}

fn renamed(
    current: &StoredLiveCredential,
    name: &str,
) -> Result<StoredCredential, CredentialPersistenceError> {
    let mut metadata = current.metadata().clone();
    metadata.insert(
        "display".to_owned(),
        serde_json::json!({ "description": name }),
    );
    rewritten(
        current,
        Changes {
            name: Some(name.to_owned()),
            metadata,
            ..Changes::none(current)
        },
    )
}

fn tombstone_of(
    current: &StoredLiveCredential,
) -> Result<StoredCredential, CredentialPersistenceError> {
    let now = Utc::now();
    Ok(StoredTombstonedCredential::new(
        current.credential_id(),
        current.credential_key().to_owned(),
        current.state_kind().to_owned(),
        current.state_version(),
        current.version().next_tombstone()?,
        current.created_at(),
        now,
        now,
    )
    .into())
}

/// No claim closes use in this double, so the use revision simply follows the
/// material epoch.
fn open_status(
    live: &StoredLiveCredential,
) -> Result<CredentialOperationStatus, CredentialPersistenceError> {
    Ok(CredentialOperationStatus::Open {
        version: live.version(),
        material_epoch: live.material_epoch(),
        admission_epoch: CredentialAdmissionEpoch::try_from(live.material_epoch().get())
            .map_err(|_| CredentialPersistenceError::CorruptRecord)?,
        reauth_required: live.reauth_required(),
    })
}

#[async_trait::async_trait]
impl CredentialPersistence for ScriptedStore {
    async fn get(
        &self,
        selector: &CredentialSelector,
    ) -> Result<StoredCredential, CredentialPersistenceError> {
        let read = {
            let mut reads = self.material_reads.lock();
            *reads += 1;
            *reads
        };
        Outage::check(self.material_outage, read)?;
        if let Some(cached) = &self.cached_material {
            return select(cached, selector).cloned();
        }
        let mut row = self.row.lock();
        if read == 2
            && let Some(race) = self.race
            && let Some(raced) = race.before_dispatch(select_live(&row, selector)?)?
        {
            *row = raced;
        }
        select(&row, selector).cloned()
    }

    async fn get_head(
        &self,
        selector: &CredentialSelector,
    ) -> Result<StoredCredentialHead, CredentialPersistenceError> {
        *self.head_reads.lock() += 1;
        let row = self.row.lock();
        select_live(&row, selector).map(|live| StoredCredentialHead::at(live, self.now()))
    }

    async fn get_operational_head(
        &self,
        selector: &CredentialSelector,
    ) -> Result<StoredCredentialOperationalHead, CredentialPersistenceError> {
        // The status first: it may commit the scripted refresh, and the head
        // must describe the row that status governs.
        let status = self.status(selector)?;
        let head = self.get_head(selector).await?;
        Ok(StoredCredentialOperationalHead::new(head, status))
    }

    async fn operation_status(
        &self,
        selector: &CredentialSelector,
    ) -> Result<CredentialOperationStatus, CredentialPersistenceError> {
        self.status(selector)
    }

    async fn refresh_retry_snapshot(
        &self,
        selector: &CredentialSelector,
    ) -> Result<RefreshRetrySnapshot, CredentialPersistenceError> {
        let read = {
            let mut reads = self.retry_reads.lock();
            *reads += 1;
            *reads
        };
        Outage::check(self.retry_outage, read)?;
        let row = self.row.lock();
        let live = select_live(&row, selector)?;
        Ok(RefreshRetrySnapshot::new(
            live.version(),
            live.material_epoch(),
            live.reauth_required(),
            self.retry_admission(live)?,
        ))
    }

    async fn replace(
        &self,
        selector: &CredentialSelector,
        replacement: CredentialReplacement,
    ) -> Result<CredentialCommit, CredentialPersistenceError> {
        self.replace_sync(selector, &replacement)
    }

    async fn tombstone_revoked_material(
        &self,
        selector: &CredentialSelector,
        expected_material_epoch: CredentialMaterialEpoch,
    ) -> Result<CredentialCommit, CredentialPersistenceError> {
        let mut row = self.row.lock();
        let live = select_live(&row, selector)?;
        if let Some(error) = self.tombstone_error {
            return Err(error);
        }
        if live.material_epoch() != expected_material_epoch {
            return Err(CredentialPersistenceError::OperationBlocked {
                operation: CredentialOperationKind::Revoke,
            });
        }
        let revoked = tombstone_of(live)?;
        let now = self.now();
        let commit = CredentialCommit::tombstoned(
            live.credential_id(),
            revoked.version(),
            live.created_at(),
            now,
            now,
        );
        *row = revoked;
        Ok(commit)
    }

    // The remaining operations are outside the refresh and revoke critical
    // sections. They fail so a test that reaches one by accident cannot pass.

    async fn create(
        &self,
        _selector: &CredentialSelector,
        _create: CredentialCreate,
    ) -> Result<CredentialCommit, CredentialPersistenceError> {
        Err(CredentialPersistenceError::AlreadyExists {
            key: CredentialAlreadyExistsKey::Id,
        })
    }

    async fn tombstone(
        &self,
        _selector: &CredentialSelector,
        _tombstone: CredentialTombstone,
    ) -> Result<CredentialCommit, CredentialPersistenceError> {
        Err(CredentialPersistenceError::Unavailable)
    }

    async fn list(
        &self,
        _owner: &CredentialOwner,
        _state_kind: Option<&str>,
    ) -> Result<Vec<CredentialId>, CredentialPersistenceError> {
        Err(CredentialPersistenceError::Unavailable)
    }

    async fn list_heads(
        &self,
        _owner: &CredentialOwner,
        _state_kind: Option<&str>,
    ) -> Result<Vec<StoredCredentialHead>, CredentialPersistenceError> {
        Err(CredentialPersistenceError::Unavailable)
    }

    async fn list_operational_heads(
        &self,
        _owner: &CredentialOwner,
        _state_kind: Option<&str>,
    ) -> Result<Vec<StoredCredentialOperationalHead>, CredentialPersistenceError> {
        Err(CredentialPersistenceError::Unavailable)
    }

    async fn exists(
        &self,
        selector: &CredentialSelector,
    ) -> Result<bool, CredentialPersistenceError> {
        Ok(select_live(&self.row.lock(), selector).is_ok())
    }
}
