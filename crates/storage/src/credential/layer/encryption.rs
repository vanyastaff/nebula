//! Encryption layer -- encrypts data before storage, decrypts after retrieval.
//!
//! Wraps any [`CredentialPersistence`] implementation and applies AES-256-GCM
//! encryption to the live [`StoredCredential`] payload. The owner partition and
//! the credential ID are bound as Additional Authenticated Data (AAD), so
//! ciphertext copied to another credential's row, or a row moved to another
//! owner, fails to decrypt. Structural tombstones carry no data and bypass
//! cryptography entirely.
//!
//! AAD validation is mandatory — data encrypted without AAD (or with a
//! mismatched owner or credential ID) is rejected with a hard error.
//!
//! # AAD versions
//!
//! The stored envelope records which AAD it was sealed with in an `aad` field
//! next to the [`EncryptedData`] fields:
//!
//! - `2` (written by every material write): a domain tag, the owner partition,
//!   and the credential ID, each length-prefixed.
//! - absent (`1`): the credential ID alone, written before owner binding.
//!   These rows still decrypt and are re-sealed as `2` by the next write that
//!   installs material. Until then they are bound to their ID only.
//!
//! The version is not a downgrade lever: the AEAD tag covers the AAD actually
//! used, so stripping or changing `aad` on a version-2 row makes it fail to
//! decrypt.
//!
//! # Key source: [`KeyProvider`]
//!
//! The current encryption key is supplied by an
//! [`Arc<dyn KeyProvider>`](super::super::KeyProvider), **not** an `Arc<EncryptionKey>`
//! directly. Composition roots choose the provider (env var, file, KMS, …)
//! at wiring time — see `crates/storage/README.md` and
//! `docs/INTEGRATION_MODEL.md` for the key-provider seam.
//!
//! # Key rotation
//!
//! On every read the layer inspects `EncryptedData::key_id`:
//!
//! - If `key_id` matches the provider's atomic current snapshot, decrypt with that key.
//! - If `key_id` differs, look it up in the optional `legacy_keys` map and decrypt with that key.
//!   Reads never rewrite durable state. The next write that installs new material
//!   (`Advance { material: MaterialUpdate::Replace(..) }`) encrypts with the current key and
//!   advances the record version exactly once. Writes that carry no material — `Preserve` and
//!   `Advance { Unchanged }` — leave the stored ciphertext, and so its key id, byte-identical;
//!   they never rotate a record. `legacy_keys` is populated via
//!   [`EncryptionLayer::with_legacy_keys`] while an operator is migrating off an older key.

use std::{collections::HashMap, fmt, sync::Arc};

use async_trait::async_trait;
use nebula_crypto::{EncryptedData, EncryptionKey, decrypt_with_aad, encrypt_with_key_id};
use nebula_storage_port::{
    CredentialCommit, CredentialCreate, CredentialMaterial, CredentialMaterialTransition,
    CredentialOperationStatus, CredentialOwner, CredentialPersistence, CredentialPersistenceError,
    CredentialReplacement, CredentialSelector, CredentialTombstone, MaterialUpdate,
    RefreshRetrySnapshot, SecretBytes, StoredCredential, StoredCredentialHead,
    StoredCredentialOperationalHead, StoredLiveCredential,
};
use serde::{Deserialize, Serialize};

use super::super::key_provider::{KeyProvider, KeySnapshot};

/// AAD version of envelopes sealed before owner binding: the credential ID alone.
const AAD_CREDENTIAL_ID: u8 = 1;

/// AAD version that binds the owner partition and the credential ID.
const AAD_OWNER_AND_ID: u8 = 2;

/// Domain tag that opens version-2 AAD.
const AAD_DOMAIN: &[u8] = b"nebula.credential.material.v2";

/// The serialized `data` column: an [`EncryptedData`] envelope plus the AAD
/// version it was sealed with.
#[derive(Serialize, Deserialize)]
struct SealedMaterial {
    /// Absent on envelopes written before owner binding.
    #[serde(default = "legacy_aad_version")]
    aad: u8,
    #[serde(flatten)]
    envelope: EncryptedData,
}

const fn legacy_aad_version() -> u8 {
    AAD_CREDENTIAL_ID
}

/// The AAD for `version`, or `None` for a version this build does not know.
fn material_aad(
    version: u8,
    owner: &CredentialOwner,
    credential_id: nebula_core::CredentialId,
) -> Option<Vec<u8>> {
    let id = credential_id.to_string();
    match version {
        AAD_CREDENTIAL_ID => Some(id.into_bytes()),
        AAD_OWNER_AND_ID => {
            let owner = owner.as_str().as_bytes();
            let mut aad = Vec::with_capacity(AAD_DOMAIN.len() + 16 + owner.len() + id.len());
            aad.extend_from_slice(AAD_DOMAIN);
            for field in [owner, id.as_bytes()] {
                let len = u64::try_from(field.len()).ok()?;
                aad.extend_from_slice(&len.to_be_bytes());
                aad.extend_from_slice(field);
            }
            Some(aad)
        },
        _ => None,
    }
}

/// Wraps a store with AES-256-GCM encryption on the `data` field.
///
/// The current key is supplied by the configured [`KeyProvider`]. Records
/// encrypted with an older key may optionally be decrypted via `legacy_keys`
/// (populated by [`Self::with_legacy_keys`]). Reads are side-effect free;
/// every write that installs material uses the current key.
///
/// # Examples
///
/// Requires the `sqlite` feature; the async `connect` and the env-var key
/// read make this `no_run` (it still type-checks the real API):
///
/// ```rust,no_run
/// # #[cfg(feature = "sqlite")]
/// # async fn doc() -> Result<(), Box<dyn std::error::Error>> {
/// use std::sync::Arc;
///
/// use nebula_storage::credential::{EncryptionLayer, EnvKeyProvider, SqliteCredentialPersistence};
///
/// // Production: read the key from NEBULA_CRED_MASTER_KEY.
/// let provider = Arc::new(EnvKeyProvider::from_env()?);
/// let backend = SqliteCredentialPersistence::connect("sqlite://creds.db").await?;
/// let store = EncryptionLayer::new(backend, provider);
/// # let _ = store;
/// # Ok(())
/// # }
/// ```
pub struct EncryptionLayer<S> {
    inner: S,
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: HashMap<String, Arc<EncryptionKey>>,
}

impl<S> EncryptionLayer<S> {
    /// Create an encryption layer whose current key is sourced from
    /// `key_provider`.
    ///
    /// # Legacy `""` records
    ///
    /// Earlier builds of this layer aliased the key under the empty string
    /// `""` so that legacy envelopes with `key_id: ""` would silently decrypt
    /// with the current key. That alias was removed (GitHub issue #281):
    /// silent cross-identity decryption breaks the key-rotation invariant
    /// (PRODUCT_CANON §4.2 / §12.5) and makes `key_id`-based audit provenance
    /// unreliable. Deployments that still hold `""` envelopes must register
    /// the empty alias explicitly via [`with_legacy_keys`](Self::with_legacy_keys) —
    /// e.g.
    ///
    /// ```rust,no_run
    /// # #[cfg(feature = "sqlite")]
    /// # async fn doc() -> Result<(), Box<dyn std::error::Error>> {
    /// use std::sync::Arc;
    ///
    /// use nebula_crypto::EncryptionKey;
    /// use nebula_storage::credential::{EncryptionLayer, EnvKeyProvider, SqliteCredentialPersistence};
    ///
    /// let inner = SqliteCredentialPersistence::connect("sqlite://creds.db").await?;
    /// let legacy_key = Arc::new(EncryptionKey::from_bytes([0x42; 32]));
    /// EncryptionLayer::with_legacy_keys(
    ///     inner,
    ///     Arc::new(EnvKeyProvider::from_env()?), // provider drives the current key
    ///     vec![(String::new(), legacy_key)],     // explicit, audit-visible
    /// );
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// A subsequent write that installs new material will re-encrypt any
    /// successfully read `""` record with the provider's current version;
    /// material-free writes leave the envelope untouched.
    pub fn new(inner: S, key_provider: Arc<dyn KeyProvider>) -> Self {
        Self {
            inner,
            key_provider,
            legacy_keys: HashMap::new(),
        }
    }

    /// Create an encryption layer with additional decrypt-only keys for
    /// rotation support.
    ///
    /// `key_provider` supplies the current encrypt/decrypt key; `legacy_keys`
    /// contains historical keys that remain valid for reads. On read of a
    /// record whose envelope `key_id` matches a legacy entry, the layer
    /// decrypts with the legacy key without rewriting it. The next write that
    /// installs new material encrypts with the current key.
    ///
    /// Legacy entries do not include the current key — that is always the
    /// provider's concern.
    pub fn with_legacy_keys(
        inner: S,
        key_provider: Arc<dyn KeyProvider>,
        legacy_keys: Vec<(String, Arc<EncryptionKey>)>,
    ) -> Self {
        Self {
            inner,
            key_provider,
            legacy_keys: legacy_keys.into_iter().collect(),
        }
    }

    fn current_snapshot(&self) -> Result<KeySnapshot, CredentialPersistenceError> {
        self.key_provider
            .current()
            .map_err(|_| CredentialPersistenceError::Unavailable)
    }

    fn legacy_key(&self, key_id: &str) -> Result<Arc<EncryptionKey>, CredentialPersistenceError> {
        self.legacy_keys
            .get(key_id)
            .cloned()
            .ok_or(CredentialPersistenceError::CorruptRecord)
    }

    /// Decrypt a live record's material; a tombstone carries none.
    ///
    /// `owner` is the selector's owner the row was read under; a row moved to
    /// another owner was sealed under a different one and fails to decrypt.
    fn decrypt_stored(
        &self,
        owner: &CredentialOwner,
        stored: StoredCredential,
    ) -> Result<StoredCredential, CredentialPersistenceError> {
        match stored {
            StoredCredential::Live(record) => {
                let credential_id = record.credential_id();
                let plaintext = self.decrypt_data(record.data(), owner, credential_id)?;
                let refresh_retry_gate = record.refresh_retry_gate().cloned();
                StoredLiveCredential::new(
                    credential_id,
                    record.name().map(str::to_owned),
                    record.credential_key().to_owned(),
                    SecretBytes::from(plaintext),
                    record.state_kind().to_owned(),
                    record.state_version(),
                    record.version(),
                    record.material_epoch(),
                    record.created_at(),
                    record.updated_at(),
                    record.expires_at(),
                    record.reauth_required(),
                    record.metadata().clone(),
                    refresh_retry_gate,
                )
                .map(StoredCredential::Live)
            },
            tombstone @ StoredCredential::Tombstoned(_) => Ok(tombstone),
        }
    }
}

impl<S> fmt::Debug for EncryptionLayer<S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EncryptionLayer")
            .field("legacy_key_count", &self.legacy_keys.len())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl<S: CredentialPersistence> CredentialPersistence for EncryptionLayer<S> {
    async fn get(
        &self,
        selector: &CredentialSelector,
    ) -> Result<StoredCredential, CredentialPersistenceError> {
        let stored = self.inner.get(selector).await?;
        self.decrypt_stored(selector.owner(), stored)
    }

    async fn get_with_operation_status(
        &self,
        selector: &CredentialSelector,
    ) -> Result<(StoredCredential, Option<CredentialOperationStatus>), CredentialPersistenceError>
    {
        let (stored, status) = self.inner.get_with_operation_status(selector).await?;
        Ok((self.decrypt_stored(selector.owner(), stored)?, status))
    }

    async fn get_head(
        &self,
        selector: &CredentialSelector,
    ) -> Result<StoredCredentialHead, CredentialPersistenceError> {
        // The projection has no data field, so this path neither selects nor
        // decrypts credential material.
        self.inner.get_head(selector).await
    }

    async fn operation_status(
        &self,
        selector: &CredentialSelector,
    ) -> Result<CredentialOperationStatus, CredentialPersistenceError> {
        self.inner.operation_status(selector).await
    }

    async fn get_operational_head(
        &self,
        selector: &CredentialSelector,
    ) -> Result<StoredCredentialOperationalHead, CredentialPersistenceError> {
        self.inner.get_operational_head(selector).await
    }

    async fn list_operational_heads(
        &self,
        owner: &CredentialOwner,
        state_kind: Option<&str>,
    ) -> Result<Vec<StoredCredentialOperationalHead>, CredentialPersistenceError> {
        self.inner.list_operational_heads(owner, state_kind).await
    }

    async fn refresh_retry_snapshot(
        &self,
        selector: &CredentialSelector,
    ) -> Result<RefreshRetrySnapshot, CredentialPersistenceError> {
        self.inner.refresh_retry_snapshot(selector).await
    }

    async fn create(
        &self,
        selector: &CredentialSelector,
        create: CredentialCreate,
    ) -> Result<CredentialCommit, CredentialPersistenceError> {
        let encrypted = self.encrypt_data(create.data(), selector)?;
        self.inner
            .create(
                selector,
                CredentialCreate::new(
                    create.credential_key().to_owned(),
                    SecretBytes::new(encrypted),
                    create.state_kind().to_owned(),
                    create.state_version(),
                    create.name().map(str::to_owned),
                    create.expires_at(),
                    create.reauth_required(),
                    create.metadata().clone(),
                ),
            )
            .await
    }

    async fn replace(
        &self,
        selector: &CredentialSelector,
        replacement: CredentialReplacement,
    ) -> Result<CredentialCommit, CredentialPersistenceError> {
        // Only newly installed material is sealed. `Preserve`, `Expire` and
        // `Advance { Unchanged }` carry no bytes, so the stored ciphertext —
        // including its key id — stays byte-identical below this layer.
        let seal = |material: &CredentialMaterial| {
            Ok::<_, CredentialPersistenceError>(CredentialMaterial::new(
                SecretBytes::new(self.encrypt_data(material.data(), selector)?),
                material.state_kind().to_owned(),
                material.state_version(),
                material.expires_at(),
            ))
        };
        let material_transition = match replacement.material_transition() {
            CredentialMaterialTransition::Advance {
                material: MaterialUpdate::Replace(material),
            } => CredentialMaterialTransition::advance(MaterialUpdate::Replace(seal(material)?)),
            CredentialMaterialTransition::Rewrite { material } => {
                CredentialMaterialTransition::Rewrite {
                    material: seal(material)?,
                }
            },
            transition @ (CredentialMaterialTransition::Preserve { .. }
            | CredentialMaterialTransition::Expire
            | CredentialMaterialTransition::Advance {
                material: MaterialUpdate::Unchanged,
            }) => transition.clone(),
        };
        let fence = replacement.fence().cloned();
        let encrypted_replacement = CredentialReplacement::new(
            replacement.expected_version(),
            replacement.name().map(str::to_owned),
            replacement.reauth_required(),
            replacement.metadata().clone(),
            material_transition,
        );
        let encrypted_replacement = match fence {
            Some(fence) => encrypted_replacement.with_fence(fence),
            None => encrypted_replacement,
        };
        self.inner.replace(selector, encrypted_replacement).await
    }

    async fn tombstone(
        &self,
        selector: &CredentialSelector,
        tombstone: CredentialTombstone,
    ) -> Result<CredentialCommit, CredentialPersistenceError> {
        self.inner.tombstone(selector, tombstone).await
    }

    async fn tombstone_revoked_material(
        &self,
        selector: &CredentialSelector,
        expected_material_epoch: nebula_storage_port::CredentialMaterialEpoch,
    ) -> Result<CredentialCommit, CredentialPersistenceError> {
        self.inner
            .tombstone_revoked_material(selector, expected_material_epoch)
            .await
    }

    async fn list(
        &self,
        owner: &CredentialOwner,
        state_kind: Option<&str>,
    ) -> Result<Vec<nebula_core::CredentialId>, CredentialPersistenceError> {
        self.inner.list(owner, state_kind).await
    }

    async fn list_heads(
        &self,
        owner: &CredentialOwner,
        state_kind: Option<&str>,
    ) -> Result<Vec<StoredCredentialHead>, CredentialPersistenceError> {
        self.inner.list_heads(owner, state_kind).await
    }

    async fn exists(
        &self,
        selector: &CredentialSelector,
    ) -> Result<bool, CredentialPersistenceError> {
        self.inner.exists(selector).await
    }
}

impl<S> EncryptionLayer<S> {
    /// Encrypt `plaintext` with the current key under owner-bound AAD,
    /// serializing the envelope to bytes.
    fn encrypt_data(
        &self,
        plaintext: &[u8],
        selector: &CredentialSelector,
    ) -> Result<Vec<u8>, CredentialPersistenceError> {
        let current = self.current_snapshot()?;
        let aad = material_aad(AAD_OWNER_AND_ID, selector.owner(), selector.credential_id())
            .ok_or(CredentialPersistenceError::Unavailable)?;
        let envelope = encrypt_with_key_id(current.key(), current.key_id(), plaintext, &aad)
            .map_err(|_| CredentialPersistenceError::Unavailable)?;
        serde_json::to_vec(&SealedMaterial {
            aad: AAD_OWNER_AND_ID,
            envelope,
        })
        .map_err(|_| CredentialPersistenceError::Unavailable)
    }

    /// Decrypt `ciphertext` with the current or explicitly configured legacy key.
    ///
    /// AAD is always enforced, at the version the envelope records: data
    /// without AAD, or sealed for another owner or credential ID, is rejected.
    fn decrypt_data(
        &self,
        ciphertext: &[u8],
        owner: &CredentialOwner,
        credential_id: nebula_core::CredentialId,
    ) -> Result<zeroize::Zeroizing<Vec<u8>>, CredentialPersistenceError> {
        let sealed: SealedMaterial = serde_json::from_slice(ciphertext)
            .map_err(|_| CredentialPersistenceError::CorruptRecord)?;
        let aad = material_aad(sealed.aad, owner, credential_id)
            .ok_or(CredentialPersistenceError::CorruptRecord)?;
        if sealed.aad == AAD_CREDENTIAL_ID {
            tracing::debug!(
                credential.id = %credential_id,
                "credential material sealed without owner binding; the next material write re-seals it"
            );
        }
        let encrypted = sealed.envelope;

        let current = self.current_snapshot()?;

        // Data encrypted with the current key — normal path.
        if encrypted.key_id == current.key_id() {
            let plaintext = decrypt_with_aad(current.key(), &encrypted, &aad)
                .map_err(|_| CredentialPersistenceError::CorruptRecord)?;
            return Ok(plaintext);
        }

        // Data encrypted with an older key is readable during the migration
        // window, but a read must never become a hidden durable write.
        let old_key = self.legacy_key(&encrypted.key_id)?;
        decrypt_with_aad(&old_key, &encrypted, &aad)
            .map_err(|_| CredentialPersistenceError::CorruptRecord)
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use nebula_core::CredentialId;
    use nebula_credential::{AuthStyle, OAuth2State, SecretString};
    use nebula_storage_port::{
        CredentialMaterialEpoch, CredentialOwner, CredentialReplacementFence, CredentialSelector,
        CredentialTombstone, CredentialVersion, RefreshRetryAdmission, RefreshRetryBlock,
        RefreshRetryEvidence, RefreshRetryKind, RefreshRetryPhase, RefreshRetryTransition,
        StoredCredential, StoredLiveCredential,
    };

    use crate::credential::test_support::{
        make_credential, make_preserve_replacement, make_replacement,
    };
    use nebula_crypto::encrypt_with_key_id;

    use super::{super::super::key_provider::StaticKeyProvider, *};

    fn owner() -> CredentialOwner {
        crate::credential::test_owner::owner("test-owner")
    }

    fn selector(id: CredentialId) -> CredentialSelector {
        CredentialSelector::new(owner(), id)
    }

    fn version(value: i64) -> CredentialVersion {
        CredentialVersion::try_from(value).expect("test version must be valid")
    }

    fn into_live(record: StoredCredential) -> StoredLiveCredential {
        let StoredCredential::Live(record) = record else {
            panic!("test fixture must remain live");
        };
        record
    }

    fn static_provider_with_version(
        bytes: [u8; 32],
        version: &'static str,
    ) -> Arc<dyn KeyProvider> {
        Arc::new(StaticKeyProvider::with_version(
            Arc::new(EncryptionKey::from_bytes(bytes)),
            version,
        )) as Arc<dyn KeyProvider>
    }

    fn default_provider() -> Arc<dyn KeyProvider> {
        static_provider_with_version([0x42; 32], "default")
    }

    // =========================================================================
    // Single-key round-trip / AAD / rotation tests (preserved from the
    // pre-provider shape; the switch from `Arc<EncryptionKey>` to
    // `Arc<dyn KeyProvider>` is transparent to every invariant below.)
    // =========================================================================

    #[tokio::test]
    async fn round_trip_encrypts_and_decrypts() -> Result<(), CredentialPersistenceError> {
        let store = EncryptionLayer::new(
            crate::credential::test_owner::sqlite_store().await?,
            default_provider(),
        );
        let selector = selector(CredentialId::new());
        store
            .create(&selector, make_credential(b"super-secret"))
            .await?;

        let fetched = into_live(store.get(&selector).await?);
        assert_eq!(fetched.data().as_ref(), b"super-secret");
        Ok(())
    }

    #[tokio::test]
    async fn refresh_retry_state_survives_encryption_rewrites_and_reads()
    -> Result<(), CredentialPersistenceError> {
        let store = EncryptionLayer::new(
            crate::credential::test_owner::sqlite_store().await?,
            default_provider(),
        );
        let selector = selector(CredentialId::new());
        let created = store.create(&selector, make_credential(b"v1")).await?;
        let evidence = RefreshRetryEvidence::new(
            RefreshRetryPhase::BeforeDispatch,
            RefreshRetryKind::TransientNetwork,
            None,
        );
        let replacement = make_preserve_replacement(
            created.version(),
            RefreshRetryTransition::SetNever {
                evidence: evidence.clone(),
            },
        );
        let replaced = store.replace(&selector, replacement).await?;

        let live = into_live(store.get(&selector).await?);
        assert!(matches!(
            live.refresh_retry_gate(),
            Some(nebula_storage_port::RefreshRetryGate::Never { evidence: stored })
                if stored == &evidence
        ));
        let snapshot = store.refresh_retry_snapshot(&selector).await?;
        assert_eq!(snapshot.version(), replaced.version());
        assert_eq!(
            snapshot.admission(),
            &RefreshRetryAdmission::Blocked(RefreshRetryBlock::Never {
                evidence: evidence.clone(),
            })
        );

        store
            .replace(
                &selector,
                make_preserve_replacement(replaced.version(), RefreshRetryTransition::Preserve),
            )
            .await?;
        let live = into_live(store.get(&selector).await?);
        assert!(matches!(
            live.refresh_retry_gate(),
            Some(nebula_storage_port::RefreshRetryGate::Never { evidence: stored })
                if stored == &evidence
        ));
        assert_eq!(live.data().as_ref(), b"v1");
        Ok(())
    }

    /// `Preserve` carries no bytes, so the decorator has nothing to seal: the
    /// raw ciphertext below it — nonce, key id and all — stays byte-identical,
    /// and so do the other material columns.
    #[tokio::test]
    async fn preserve_leaves_inner_ciphertext_byte_identical()
    -> Result<(), CredentialPersistenceError> {
        let inner = crate::credential::test_owner::sqlite_store().await?;
        let store = EncryptionLayer::new(inner.clone(), default_provider());
        let selector = selector(CredentialId::new());
        let created = store.create(&selector, make_credential(b"v1")).await?;
        let raw_before = into_live(inner.get(&selector).await?);

        let committed = store
            .replace(
                &selector,
                make_preserve_replacement(
                    created.version(),
                    RefreshRetryTransition::SetNever {
                        evidence: RefreshRetryEvidence::new(
                            RefreshRetryPhase::BeforeDispatch,
                            RefreshRetryKind::TransientNetwork,
                            None,
                        ),
                    },
                ),
            )
            .await?;

        let raw_after = into_live(inner.get(&selector).await?);
        assert_eq!(raw_after.version(), committed.version());
        assert_eq!(raw_after.data(), raw_before.data());
        assert_eq!(raw_after.state_kind(), raw_before.state_kind());
        assert_eq!(raw_after.state_version(), raw_before.state_version());
        assert_eq!(raw_after.expires_at(), raw_before.expires_at());
        assert_eq!(raw_after.material_epoch(), raw_before.material_epoch());
        assert_eq!(
            into_live(store.get(&selector).await?).data().as_ref(),
            b"v1"
        );
        Ok(())
    }

    /// `Advance { Unchanged }` advances refresh authority over the stored
    /// ciphertext without re-sealing it — not even under a rotated key.
    #[tokio::test]
    async fn advance_unchanged_keeps_ciphertext_and_advances_the_material_epoch()
    -> Result<(), CredentialPersistenceError> {
        let inner = crate::credential::test_owner::sqlite_store().await?;
        let key1_bytes = [0x01; 32];
        let store_old = EncryptionLayer::new(
            inner.clone(),
            static_provider_with_version(key1_bytes, "key-1"),
        );
        let selector = selector(CredentialId::new());
        let created = store_old.create(&selector, make_credential(b"v1")).await?;
        let raw_before = into_live(inner.get(&selector).await?);

        let store_new = EncryptionLayer::with_legacy_keys(
            inner.clone(),
            static_provider_with_version([0x02; 32], "key-2"),
            vec![(
                "key-1".to_string(),
                Arc::new(EncryptionKey::from_bytes(key1_bytes)),
            )],
        );
        store_new
            .replace(
                &selector,
                CredentialReplacement::new(
                    created.version(),
                    None,
                    true,
                    Default::default(),
                    CredentialMaterialTransition::advance(MaterialUpdate::Unchanged),
                ),
            )
            .await?;

        let raw_after = into_live(inner.get(&selector).await?);
        assert_eq!(raw_after.data(), raw_before.data());
        let envelope: EncryptedData = serde_json::from_slice(raw_after.data()).unwrap();
        assert_eq!(envelope.key_id, "key-1");
        assert_eq!(
            raw_after.material_epoch(),
            raw_before.material_epoch().next()?
        );
        assert!(raw_after.reauth_required());
        assert_eq!(
            into_live(store_new.get(&selector).await?).data().as_ref(),
            b"v1"
        );
        Ok(())
    }

    #[tokio::test]
    async fn data_is_encrypted_at_rest() -> Result<(), CredentialPersistenceError> {
        let inner = crate::credential::test_owner::sqlite_store().await?;
        let store = EncryptionLayer::new(inner.clone(), default_provider());

        let selector = selector(CredentialId::new());
        store
            .create(&selector, make_credential(b"plaintext-secret"))
            .await?;

        // Read directly from inner store — data should NOT be plaintext
        let raw = into_live(inner.get(&selector).await?);
        assert_ne!(raw.data().as_ref(), b"plaintext-secret");
        Ok(())
    }

    #[tokio::test]
    async fn replacement_fence_survives_encryption_decorator()
    -> Result<(), CredentialPersistenceError> {
        let store = EncryptionLayer::new(
            crate::credential::test_owner::sqlite_store().await?,
            default_provider(),
        );
        let selector = selector(CredentialId::new());
        let created = store.create(&selector, make_credential(b"v1")).await?;
        let replacement = make_replacement(created.version(), b"must-not-apply").with_fence(
            CredentialReplacementFence::new(
                CredentialMaterialEpoch::MIN.next()?,
                "test".to_owned(),
            ),
        );

        assert_eq!(
            store
                .replace(&selector, replacement)
                .await
                .expect_err("decorator must forward the stale material fence"),
            CredentialPersistenceError::VersionConflict {
                expected: created.version(),
                actual: created.version(),
            }
        );
        assert_eq!(
            into_live(store.get(&selector).await?).data().as_ref(),
            b"v1"
        );
        Ok(())
    }

    #[tokio::test]
    async fn management_heads_do_not_read_or_decrypt_material()
    -> Result<(), CredentialPersistenceError> {
        let inner = crate::credential::test_owner::sqlite_store().await?;
        let credential_id = CredentialId::new();
        let selector = selector(credential_id);
        inner
            .create(&selector, make_credential(b"not-an-encryption-envelope"))
            .await?;
        let store = EncryptionLayer::new(inner, default_provider());

        let head = store.get_head(&selector).await?;
        assert_eq!(head.credential_id(), credential_id);
        let heads = store.list_heads(&owner(), None).await?;
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].credential_id(), credential_id);

        let error = store
            .get(&selector)
            .await
            .expect_err("full material read must still reject invalid ciphertext");
        assert_eq!(error, CredentialPersistenceError::CorruptRecord);
        Ok(())
    }

    /// Integration-style check: an OAuth2 credential blob must not be stored as raw JSON
    /// strings in the backend row (at-rest encryption regression).
    #[tokio::test]
    async fn oauth2_state_secrets_not_plaintext_in_inner_store()
    -> Result<(), CredentialPersistenceError> {
        const PLAINTEXT_ACCESS: &str = "nebula-integration-plaintext-access-token-zz";
        const PLAINTEXT_REFRESH: &str = "nebula-integration-plaintext-refresh-zz";

        let inner = crate::credential::test_owner::sqlite_store().await?;
        let store = EncryptionLayer::new(inner.clone(), default_provider());

        let state = OAuth2State {
            access_token: SecretString::new(PLAINTEXT_ACCESS),
            token_type: "Bearer".to_owned(),
            refresh_token: Some(SecretString::new(PLAINTEXT_REFRESH)),
            expires_at: None,
            scopes: vec!["s1".to_owned()],
            client_id: SecretString::new("c"),
            client_secret: SecretString::new("s"),
            token_url: "https://example.invalid/token".to_owned(),
            auth_style: AuthStyle::Header,
        };
        // Mirror the production seal path: `OAuth2State`'s secret fields emit
        // cleartext only inside the `expose_for_serialization` storage scope.
        // Serializing through it feeds REAL plaintext into the encryption layer,
        // so the "not plaintext in the inner row" assertion below stays
        // meaningful instead of trivially passing on a redacted blob.
        let data = nebula_credential::serde_secret::expose_for_serialization(|| {
            serde_json::to_vec(&state)
        })
        .expect("serialize OAuth2 state");
        let selector = selector(CredentialId::new());
        store.create(&selector, make_credential(&data)).await?;

        let raw = into_live(inner.get(&selector).await?);
        let lossy = String::from_utf8_lossy(raw.data());
        let stored_len = raw.data().len();
        assert!(
            !lossy.contains(PLAINTEXT_ACCESS) && !lossy.contains(PLAINTEXT_REFRESH),
            "inner row must not contain discoverable credential secrets (stored bytes: {stored_len})"
        );
        Ok(())
    }

    #[tokio::test]
    async fn passthrough_operations() -> Result<(), CredentialPersistenceError> {
        let store = EncryptionLayer::new(
            crate::credential::test_owner::sqlite_store().await?,
            default_provider(),
        );

        let credential_id = CredentialId::new();
        let primary_selector = selector(credential_id);
        let created = store
            .create(&primary_selector, make_credential(b"data"))
            .await?;

        assert!(store.exists(&primary_selector).await?);
        assert!(!store.exists(&selector(CredentialId::new())).await?);

        let ids = store.list(&owner(), None).await?;
        assert_eq!(ids, vec![credential_id]);

        store
            .tombstone(
                &primary_selector,
                CredentialTombstone::new(created.version()),
            )
            .await?;
        assert!(!store.exists(&primary_selector).await?);
        assert!(matches!(
            store.get(&primary_selector).await?,
            StoredCredential::Tombstoned(_)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn aad_prevents_record_swapping() -> Result<(), CredentialPersistenceError> {
        let inner = crate::credential::test_owner::sqlite_store().await?;
        let store = EncryptionLayer::new(inner.clone(), default_provider());

        let first = selector(CredentialId::new());
        store
            .create(&first, make_credential(b"secret-data"))
            .await?;

        // Read raw encrypted data from inner store and insert it under a different ID
        let raw = into_live(inner.get(&first).await?);
        let second = selector(CredentialId::new());
        inner
            .create(&second, make_credential(raw.data().as_ref()))
            .await?;

        // Reading cred-2 through the encryption layer should fail because
        // the AAD (credential ID) doesn't match
        let err = store.get(&second).await.unwrap_err();
        assert_eq!(err, CredentialPersistenceError::CorruptRecord);
        Ok(())
    }

    /// A row whose ciphertext lands under another owner, with the same
    /// credential ID, must not decrypt: the AAD binds the owner partition.
    #[tokio::test]
    async fn ciphertext_moved_to_another_owner_fails_to_decrypt()
    -> Result<(), CredentialPersistenceError> {
        let id = CredentialId::new();
        let victim = CredentialSelector::new(crate::credential::test_owner::owner("owner-a"), id);
        let source = crate::credential::test_owner::sqlite_store().await?;
        EncryptionLayer::new(source.clone(), default_provider())
            .create(&victim, make_credential(b"owner-a-secret"))
            .await?;
        let raw = into_live(source.get(&victim).await?);

        // Separate database: the primary key is the credential ID alone, so the
        // same ID can only sit under the other owner in a database of its own.
        let target = crate::credential::test_owner::sqlite_store().await?;
        let moved = CredentialSelector::new(crate::credential::test_owner::owner("owner-b"), id);
        target
            .create(&moved, make_credential(raw.data().as_ref()))
            .await?;

        let err = EncryptionLayer::new(target, default_provider())
            .get(&moved)
            .await
            .unwrap_err();
        assert_eq!(err, CredentialPersistenceError::CorruptRecord);
        Ok(())
    }

    /// Envelopes sealed before owner binding carry no `aad` field and bind
    /// the credential ID alone. They still decrypt, and the next material
    /// write re-seals them with owner-bound AAD.
    #[tokio::test]
    async fn id_only_envelope_decrypts_and_is_resealed_on_material_write()
    -> Result<(), CredentialPersistenceError> {
        let inner = crate::credential::test_owner::sqlite_store().await?;
        let key = EncryptionKey::from_bytes([0x42; 32]);
        let selector = selector(CredentialId::new());
        let legacy = encrypt_with_key_id(
            &key,
            "default",
            b"legacy-secret",
            selector.credential_id().to_string().as_bytes(),
        )
        .expect("seal legacy envelope");
        let created = inner
            .create(
                &selector,
                make_credential(&serde_json::to_vec(&legacy).unwrap()),
            )
            .await?;

        let store = EncryptionLayer::new(inner.clone(), default_provider());
        let fetched = into_live(store.get(&selector).await?);
        assert_eq!(fetched.data().as_ref(), b"legacy-secret");

        store
            .replace(&selector, make_replacement(created.version(), b"rotated"))
            .await?;
        let raw: serde_json::Value =
            serde_json::from_slice(into_live(inner.get(&selector).await?).data()).unwrap();
        assert_eq!(raw["aad"], AAD_OWNER_AND_ID);
        assert_eq!(
            into_live(store.get(&selector).await?).data().as_ref(),
            b"rotated"
        );
        Ok(())
    }

    /// The AEAD tag covers the AAD actually used, so relabelling an
    /// owner-bound envelope as id-only does not make it decrypt.
    #[tokio::test]
    async fn stripping_the_aad_version_does_not_downgrade() -> Result<(), CredentialPersistenceError>
    {
        let source = crate::credential::test_owner::sqlite_store().await?;
        let selector = selector(CredentialId::new());
        EncryptionLayer::new(source.clone(), default_provider())
            .create(&selector, make_credential(b"bound"))
            .await?;
        let mut raw: serde_json::Value =
            serde_json::from_slice(into_live(source.get(&selector).await?).data()).unwrap();
        raw.as_object_mut().unwrap().remove("aad");

        let target = crate::credential::test_owner::sqlite_store().await?;
        target
            .create(
                &selector,
                make_credential(&serde_json::to_vec(&raw).unwrap()),
            )
            .await?;
        let err = EncryptionLayer::new(target, default_provider())
            .get(&selector)
            .await
            .unwrap_err();
        assert_eq!(err, CredentialPersistenceError::CorruptRecord);
        Ok(())
    }

    #[tokio::test]
    async fn rejects_data_without_aad() -> Result<(), CredentialPersistenceError> {
        let inner = crate::credential::test_owner::sqlite_store().await?;
        let key = EncryptionKey::from_bytes([0x42; 32]);

        // Construct a legacy-shaped envelope: encrypted with the *current*
        // provider's key_id ("default" — found via `default_provider()`)
        // but with an EMPTY AAD. The encryption layer will:
        //   1. Look up the key under "default" — succeeds (matches provider).
        //   2. Decrypt with credential_id ("legacy-1") as AAD — fails because the envelope was
        //      sealed with empty AAD.
        // This is the AAD-mandatory rejection path; no legacy fallback.
        //
        // SEC-11 (security hardening 2026-04-27 Stage 1) removed the bare
        // `crypto::encrypt(key, plaintext)` helper from public surface.
        // `encrypt_with_key_id(key, "default", plaintext, b"")` is the
        // public AAD-aware alternative that produces the same legacy shape
        // (valid key_id + empty AAD) without exposing a no-AAD shortcut.
        let envelope = encrypt_with_key_id(&key, "default", b"legacy-secret", b"")
            .expect("encrypt with empty AAD should succeed at the crypto layer");
        let encrypted_bytes = serde_json::to_vec(&envelope).unwrap();

        let selector = selector(CredentialId::new());
        inner
            .create(&selector, make_credential(&encrypted_bytes))
            .await?;

        // Reading through the encryption layer must fail with an AAD
        // mismatch: the envelope was sealed with empty AAD but the layer
        // unconditionally binds `credential_id` as AAD on decrypt.
        let store = EncryptionLayer::new(inner, default_provider());
        let err = store.get(&selector).await.unwrap_err();
        assert_eq!(err, CredentialPersistenceError::CorruptRecord);
        Ok(())
    }

    #[tokio::test]
    async fn wrong_key_fails_decryption() -> Result<(), CredentialPersistenceError> {
        let inner = crate::credential::test_owner::sqlite_store().await?;
        let provider1 = static_provider_with_version([0x01; 32], "default");
        let provider2 = static_provider_with_version([0x02; 32], "default");

        let store1 = EncryptionLayer::new(inner.clone(), provider1);
        let selector = selector(CredentialId::new());
        store1.create(&selector, make_credential(b"secret")).await?;

        let store2 = EncryptionLayer::new(inner, provider2);
        let err = store2.get(&selector).await.unwrap_err();
        assert_eq!(err, CredentialPersistenceError::CorruptRecord);
        Ok(())
    }

    // =========================================================================
    // Multi-key / key rotation tests
    // =========================================================================

    #[tokio::test]
    async fn single_key_mode_stores_key_id() -> Result<(), CredentialPersistenceError> {
        let inner = crate::credential::test_owner::sqlite_store().await?;
        let store = EncryptionLayer::new(inner.clone(), default_provider());

        let selector = selector(CredentialId::new());
        store.create(&selector, make_credential(b"secret")).await?;

        // Inspect the raw bytes stored — should contain "default" as key_id
        let raw = into_live(inner.get(&selector).await?);
        let envelope: EncryptedData = serde_json::from_slice(raw.data()).unwrap();
        assert_eq!(envelope.key_id, "default");
        Ok(())
    }

    #[tokio::test]
    async fn multi_key_round_trip() -> Result<(), CredentialPersistenceError> {
        let key1 = Arc::new(EncryptionKey::from_bytes([0x01; 32]));
        let provider = Arc::new(StaticKeyProvider::with_version(
            Arc::new(EncryptionKey::from_bytes([0x02; 32])),
            "key-2",
        )) as Arc<dyn KeyProvider>;
        let store = EncryptionLayer::with_legacy_keys(
            crate::credential::test_owner::sqlite_store().await?,
            provider,
            vec![("key-1".to_string(), key1)],
        );

        let selector = selector(CredentialId::new());
        store
            .create(&selector, make_credential(b"multi-key-secret"))
            .await?;

        let fetched = into_live(store.get(&selector).await?);
        assert_eq!(fetched.data().as_ref(), b"multi-key-secret");
        Ok(())
    }

    #[tokio::test]
    async fn decrypt_with_old_key_succeeds() -> Result<(), CredentialPersistenceError> {
        let inner = crate::credential::test_owner::sqlite_store().await?;
        let key1_bytes = [0x01; 32];
        let key2_bytes = [0x02; 32];

        // Write with old key (key-1 is current)
        let store_old = EncryptionLayer::new(
            inner.clone(),
            static_provider_with_version(key1_bytes, "key-1"),
        );
        let selector = selector(CredentialId::new());
        store_old
            .create(&selector, make_credential(b"old-key-data"))
            .await?;

        // Now rotate: key-2 is current, key-1 available as a legacy decrypt-only key
        let store_new = EncryptionLayer::with_legacy_keys(
            inner.clone(),
            static_provider_with_version(key2_bytes, "key-2"),
            vec![(
                "key-1".to_string(),
                Arc::new(EncryptionKey::from_bytes(key1_bytes)),
            )],
        );

        let fetched = into_live(store_new.get(&selector).await?);
        assert_eq!(fetched.data().as_ref(), b"old-key-data");
        Ok(())
    }

    /// A legacy-key read is observational: it must not advance the durable
    /// version or mutate the encrypted envelope behind the caller's back.
    #[tokio::test]
    async fn legacy_key_read_preserves_version_and_envelope()
    -> Result<(), CredentialPersistenceError> {
        let inner = crate::credential::test_owner::sqlite_store().await?;
        let key1_bytes = [0x01; 32];
        let key2_bytes = [0x02; 32];

        let store_old = EncryptionLayer::new(
            inner.clone(),
            static_provider_with_version(key1_bytes, "key-1"),
        );
        let selector = selector(CredentialId::new());
        let pre_rotation = store_old
            .create(&selector, make_credential(b"needs-rotation"))
            .await?;
        let version_before_rotation = pre_rotation.version();

        let raw_before = into_live(inner.get(&selector).await?);

        // Read through the new layer using the explicitly configured legacy key.
        let store_new = EncryptionLayer::with_legacy_keys(
            inner.clone(),
            static_provider_with_version(key2_bytes, "key-2"),
            vec![(
                "key-1".to_string(),
                Arc::new(EncryptionKey::from_bytes(key1_bytes)),
            )],
        );
        let fetched = into_live(store_new.get(&selector).await?);

        let raw_after = into_live(inner.get(&selector).await?);
        assert_eq!(fetched.data().as_ref(), b"needs-rotation");
        assert_eq!(
            fetched.version(),
            version_before_rotation,
            "a read must return the existing durable version"
        );
        assert_eq!(
            raw_after.version(),
            raw_before.version(),
            "a read must not advance the durable version"
        );
        assert_eq!(raw_after.updated_at(), raw_before.updated_at());
        assert_eq!(raw_after.data(), raw_before.data());
        Ok(())
    }

    #[tokio::test]
    async fn real_update_after_legacy_read_rotates_exactly_once()
    -> Result<(), CredentialPersistenceError> {
        let inner = crate::credential::test_owner::sqlite_store().await?;
        let key1_bytes = [0x01; 32];
        let key2_bytes = [0x02; 32];

        // Write with key-1
        let store_old = EncryptionLayer::new(
            inner.clone(),
            static_provider_with_version(key1_bytes, "key-1"),
        );
        let selector = selector(CredentialId::new());
        let originally_stored = store_old
            .create(&selector, make_credential(b"will-be-rotated"))
            .await?;

        // A read decrypts through key-1 but remains side-effect free.
        let store_new = EncryptionLayer::with_legacy_keys(
            inner.clone(),
            static_provider_with_version(key2_bytes, "key-2"),
            vec![(
                "key-1".to_string(),
                Arc::new(EncryptionKey::from_bytes(key1_bytes)),
            )],
        );
        let fetched = into_live(store_new.get(&selector).await?);
        assert_eq!(fetched.data().as_ref(), b"will-be-rotated");
        assert_eq!(fetched.version(), originally_stored.version());

        // The next semantic write rotates to the current key and consumes one
        // version, instead of a hidden read consuming a separate version.
        let updated = store_new
            .replace(
                &selector,
                make_replacement(originally_stored.version(), b"rotated"),
            )
            .await?;
        assert_eq!(updated.version(), version(2));

        // The one real mutation encrypted with key-2 in the backing store.
        let raw = into_live(inner.get(&selector).await?);
        let envelope: EncryptedData = serde_json::from_slice(raw.data()).unwrap();
        assert_eq!(envelope.key_id, "key-2");
        assert_eq!(raw.version(), updated.version());
        Ok(())
    }

    /// Regression for GitHub issue #281: `new()` no longer aliases the key
    /// under `""`, so legacy envelopes with `key_id: ""` cannot silently
    /// decrypt with the current key. Operators who still hold such records
    /// must register the alias explicitly via `with_legacy_keys`.
    ///
    /// The current `encrypt_with_key_id` refuses to produce new envelopes
    /// with an empty `key_id`, so this test mutates a legitimately-encrypted
    /// envelope to simulate a pre-guard legacy record.
    #[tokio::test]
    async fn new_does_not_silently_decrypt_empty_key_id_envelopes()
    -> Result<(), CredentialPersistenceError> {
        let inner = crate::credential::test_owner::sqlite_store().await?;
        let key_bytes = [0x42; 32];
        let key = Arc::new(EncryptionKey::from_bytes(key_bytes));

        // Encrypt normally under "default", then mutate key_id to "" to
        // simulate a legacy pre-guard envelope persisted by an older build.
        let plaintext = b"legacy-record";
        let selector = selector(CredentialId::new());
        let aad = selector.credential_id().to_string();
        let mut legacy_envelope =
            encrypt_with_key_id(&key, "default", plaintext, aad.as_bytes()).unwrap();
        legacy_envelope.key_id = String::new();
        let envelope_bytes = serde_json::to_vec(&legacy_envelope).unwrap();

        inner
            .create(&selector, make_credential(&envelope_bytes))
            .await?;

        // `new(_, provider)` must refuse to decrypt the `""`-tagged record —
        // the empty alias no longer maps to the default key.
        let store = EncryptionLayer::new(
            inner.clone(),
            static_provider_with_version(key_bytes, "default"),
        );
        let err = store.get(&selector).await.unwrap_err();
        assert!(
            matches!(&err, CredentialPersistenceError::CorruptRecord),
            "expected a corruption error for unknown key_id, got {err:?}",
        );

        // Explicit opt-in via `with_legacy_keys` still works — the migration
        // path documented on `new()` succeeds.
        let store_with_legacy = EncryptionLayer::with_legacy_keys(
            inner,
            static_provider_with_version(key_bytes, "default"),
            vec![(String::new(), Arc::clone(&key))],
        );
        let fetched = into_live(store_with_legacy.get(&selector).await?);
        assert_eq!(fetched.data().as_ref(), plaintext);
        Ok(())
    }
}
