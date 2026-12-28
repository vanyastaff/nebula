//! The vault that seals open effect requests for the operation ledger.
//!
//! [`KeyringRequestVault`] implements the port's [`RequestVault`] with the
//! platform key the credential store already uses, in a domain of its own.
//!
//! **One key per request.** Every request is encrypted under a subkey derived
//! (HKDF-SHA256) from the platform key and the request's whole address. The
//! ledger grows with traffic, and AES-GCM with random nonces bounds how many
//! messages one key may encrypt; a subkey per address keeps that volume away
//! from the key that also protects credentials.
//!
//! **Bound to its address.** The address is authenticated as well: tenant,
//! execution, node, occurrence, operation, version and place. An envelope
//! moved to any other row does not open.
//!
//! **Rotation.** A new request is always sealed under the current key; an
//! older one opens while its key stays in the decrypt-only keyring. A sealed
//! request lives only until its effect has an answer, so nothing is re-sealed.

use std::{collections::HashMap, fmt, sync::Arc};

use nebula_crypto::{EncryptedData, EncryptionKey, decrypt_with_aad, encrypt_with_key_id};
use nebula_storage_port::dto::{
    MAX_SEALED_REQUEST_BYTES, RequestAddress, SealedRequest, SecretBytes,
};
use nebula_storage_port::store::{RequestVault, RequestVaultError};

use crate::credential::{CredentialKeyring, KeyProvider, KeySnapshot, ProviderError};

/// Separates request keys and envelopes from every other use of the platform
/// key, and one layout of the address from the next.
const ADDRESS_DOMAIN: &[u8] = b"nebula:operation-ledger:open-request:v1\0";
/// First byte of an envelope: layout 1 is the key id behind its one-byte
/// length, the 12-byte nonce, the 16-byte tag, then the ciphertext.
const ENVELOPE_VERSION: u8 = 1;
const NONCE_BYTES: usize = 12;
const TAG_BYTES: usize = 16;

/// Seals open effect requests under subkeys of the platform keyring.
pub struct KeyringRequestVault {
    current: Arc<dyn KeyProvider>,
    legacy: HashMap<String, Arc<EncryptionKey>>,
}

impl KeyringRequestVault {
    /// Seal under `current`, and open also under the decrypt-only `legacy`
    /// keys, each named by its key id.
    #[must_use]
    pub fn new(
        current: Arc<dyn KeyProvider>,
        legacy: impl IntoIterator<Item = (String, Arc<EncryptionKey>)>,
    ) -> Self {
        Self {
            current,
            legacy: legacy.into_iter().collect(),
        }
    }

    /// Seal under a random key that this vault alone holds, for stores that
    /// do not outlive the process.
    #[must_use]
    pub fn ephemeral() -> Self {
        Self::new(
            Arc::new(EphemeralKey(Arc::new(EncryptionKey::random()))),
            [],
        )
    }

    /// The current key, read anew for each request so a rotating provider is
    /// honoured.
    fn snapshot(&self) -> Result<KeySnapshot, RequestVaultError> {
        self.current.current().map_err(|error| {
            tracing::warn!(%error, "effect request encryption key is unavailable");
            RequestVaultError::KeyUnavailable
        })
    }
}

/// The one key of an [ephemeral](KeyringRequestVault::ephemeral) vault.
struct EphemeralKey(Arc<EncryptionKey>);

impl KeyProvider for EphemeralKey {
    fn current(&self) -> Result<KeySnapshot, ProviderError> {
        KeySnapshot::new("ephemeral", Arc::clone(&self.0))
    }
}

impl From<&CredentialKeyring> for KeyringRequestVault {
    fn from(keyring: &CredentialKeyring) -> Self {
        Self::new(keyring.current(), keyring.legacy())
    }
}

impl fmt::Debug for KeyringRequestVault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("KeyringRequestVault")
            .field("legacy_key_count", &self.legacy.len())
            .finish_non_exhaustive()
    }
}

impl RequestVault for KeyringRequestVault {
    fn seal(
        &self,
        address: &RequestAddress<'_>,
        request: &[u8],
    ) -> Result<SealedRequest, RequestVaultError> {
        let snapshot = self.snapshot()?;
        let address = address_bytes(address);
        let subkey = snapshot
            .key()
            .derive_subkey(&address)
            .map_err(|_| RequestVaultError::SealFailed)?;
        let sealed = encrypt_with_key_id(&subkey, snapshot.key_id(), request, &address)
            .map_err(|_| RequestVaultError::SealFailed)?;
        encode(&sealed)
    }

    fn open(
        &self,
        address: &RequestAddress<'_>,
        sealed: &SealedRequest,
    ) -> Result<SecretBytes, RequestVaultError> {
        let sealed = decode(sealed.envelope()).ok_or(RequestVaultError::Rejected)?;
        let address = address_bytes(address);
        let subkey = if let Some(legacy) = self.legacy.get(&sealed.key_id) {
            legacy.derive_subkey(&address)
        } else {
            let snapshot = self.snapshot()?;
            if snapshot.key_id() != sealed.key_id {
                return Err(RequestVaultError::KeyUnavailable);
            }
            snapshot.key().derive_subkey(&address)
        }
        .map_err(|_| RequestVaultError::Rejected)?;
        decrypt_with_aad(&subkey, &sealed, &address)
            .map(SecretBytes::from)
            .map_err(|_| RequestVaultError::Rejected)
    }
}

/// The domain, then every part of the address: text behind a big-endian `u32`
/// length, numbers in a fixed width, the credentials behind their count. No
/// two addresses share their bytes.
fn address_bytes(address: &RequestAddress<'_>) -> Vec<u8> {
    let occurrence = address.occurrence();
    let description = address.description();
    let place = description.place();
    let mut bytes = ADDRESS_DOMAIN.to_vec();
    for part in [
        &occurrence.scope().org_id,
        &occurrence.scope().workspace_id,
        occurrence.execution_id(),
        occurrence.node_key(),
        occurrence.occurrence(),
        description.operation(),
    ] {
        push_text(&mut bytes, part);
    }
    bytes.extend_from_slice(&description.version().to_be_bytes());
    push_text(&mut bytes, place.resource());
    bytes.extend_from_slice(&place.config_fingerprint().to_be_bytes());
    push_length(&mut bytes, place.credentials().len());
    for (slot, credential) in place.credentials() {
        push_text(&mut bytes, slot);
        push_text(&mut bytes, credential);
    }
    bytes
}

fn push_text(bytes: &mut Vec<u8>, text: &str) {
    push_length(bytes, text.len());
    bytes.extend_from_slice(text.as_bytes());
}

fn push_length(bytes: &mut Vec<u8>, length: usize) {
    bytes.extend_from_slice(&u32::try_from(length).unwrap_or(u32::MAX).to_be_bytes());
}

fn encode(sealed: &EncryptedData) -> Result<SealedRequest, RequestVaultError> {
    let key_id_length =
        u8::try_from(sealed.key_id.len()).map_err(|_| RequestVaultError::SealFailed)?;
    let length = 2 + sealed.key_id.len() + NONCE_BYTES + TAG_BYTES + sealed.ciphertext.len();
    if length > MAX_SEALED_REQUEST_BYTES {
        return Err(RequestVaultError::TooLong);
    }
    let mut envelope = Vec::with_capacity(length);
    envelope.extend_from_slice(&[ENVELOPE_VERSION, key_id_length]);
    envelope.extend_from_slice(sealed.key_id.as_bytes());
    envelope.extend_from_slice(&sealed.nonce);
    envelope.extend_from_slice(&sealed.tag);
    envelope.extend_from_slice(&sealed.ciphertext);
    SealedRequest::from_envelope(envelope).map_err(|_| RequestVaultError::SealFailed)
}

fn decode(envelope: &[u8]) -> Option<EncryptedData> {
    let (&[version, key_id_length], rest) = envelope.split_first_chunk()?;
    if version != ENVELOPE_VERSION || key_id_length == 0 {
        return None;
    }
    let (key_id, rest) = rest.split_at_checked(usize::from(key_id_length))?;
    let (nonce, rest) = rest.split_first_chunk::<NONCE_BYTES>()?;
    let (tag, ciphertext) = rest.split_first_chunk::<TAG_BYTES>()?;
    let key_id = std::str::from_utf8(key_id).ok()?;
    Some(EncryptedData::new(
        key_id,
        *nonce,
        ciphertext.to_vec(),
        *tag,
    ))
}

#[cfg(test)]
mod tests {
    use nebula_storage_port::Scope;
    use nebula_storage_port::dto::{EffectDescription, EffectOccurrenceKey, EffectPlace};

    use super::*;

    struct FixedKey(&'static str, u8);

    impl KeyProvider for FixedKey {
        fn current(&self) -> Result<KeySnapshot, ProviderError> {
            KeySnapshot::new(self.0, key(self.1))
        }
    }

    struct NoKey;

    impl KeyProvider for NoKey {
        fn current(&self) -> Result<KeySnapshot, ProviderError> {
            Err(ProviderError::NotConfigured {
                name: "test".to_owned(),
            })
        }
    }

    fn key(byte: u8) -> Arc<EncryptionKey> {
        Arc::new(EncryptionKey::from_bytes([byte; 32]))
    }

    fn vault(key_id: &'static str, byte: u8) -> KeyringRequestVault {
        KeyringRequestVault::new(Arc::new(FixedKey(key_id, byte)), [])
    }

    /// The parts of one address, each changeable on its own.
    #[derive(Clone)]
    struct Parts {
        scope: Scope,
        execution: &'static str,
        node: &'static str,
        occurrence: &'static str,
        operation: &'static str,
        version: u32,
        resource: &'static str,
        credentials: Vec<(&'static str, &'static str)>,
        fingerprint: u64,
    }

    impl Parts {
        fn new() -> Self {
            Self {
                scope: Scope::new("workspace", "org"),
                execution: "execution",
                node: "node",
                occurrence: "unit/v1/#000000",
                operation: "charge.create",
                version: 1,
                resource: "stripe",
                credentials: vec![("key", "cred_1")],
                fingerprint: 7,
            }
        }

        fn with<T>(&self, use_address: impl FnOnce(&RequestAddress<'_>) -> T) -> T {
            let credentials = self
                .credentials
                .iter()
                .map(|(slot, id)| ((*slot).to_owned(), (*id).to_owned()));
            let place = EffectPlace::new(self.resource, credentials, self.fingerprint).unwrap();
            let description = EffectDescription::new(self.operation, self.version, place).unwrap();
            use_address(&RequestAddress::new(
                EffectOccurrenceKey::new(&self.scope, self.execution, self.node, self.occurrence),
                &description,
            ))
        }
    }

    const REQUEST: &[u8] = br#"{"amount":500,"customer":"cus_visible"}"#;

    #[test]
    fn a_request_opens_at_its_own_address_and_is_unreadable_at_rest() {
        let vault = vault("k1", 1);
        Parts::new().with(|address| {
            let sealed = vault.seal(address, REQUEST).unwrap();
            assert!(
                !sealed
                    .envelope()
                    .windows(b"cus_visible".len())
                    .any(|window| window == b"cus_visible")
            );
            assert_eq!(vault.open(address, &sealed).unwrap().as_ref(), REQUEST);
            let again = vault.seal(address, REQUEST).unwrap();
            assert_ne!(sealed, again, "every seal takes a fresh nonce");
        });
    }

    #[test]
    fn a_request_does_not_open_anywhere_else() {
        type Move = fn(&mut Parts);
        let moves: [(&str, Move); 11] = [
            ("org", |parts| {
                parts.scope = Scope::new("workspace", "other");
            }),
            ("workspace", |parts| {
                parts.scope = Scope::new("other", "org");
            }),
            ("execution", |parts| parts.execution = "other"),
            ("node", |parts| parts.node = "other"),
            ("occurrence", |parts| parts.occurrence = "unit/v1/#000001"),
            ("operation", |parts| parts.operation = "refund.create"),
            ("version", |parts| parts.version = 2),
            ("resource", |parts| parts.resource = "stripe.test"),
            ("credential", |parts| {
                parts.credentials = vec![("key", "cred_2")];
            }),
            ("no credential", |parts| parts.credentials = Vec::new()),
            ("configuration", |parts| parts.fingerprint = 8),
        ];
        let vault = vault("k1", 1);
        let sealed = Parts::new().with(|address| vault.seal(address, REQUEST).unwrap());
        for (moved, change) in moves {
            let mut parts = Parts::new();
            change(&mut parts);
            assert_eq!(
                parts.with(|address| vault.open(address, &sealed)),
                Err(RequestVaultError::Rejected),
                "{moved}"
            );
        }
    }

    #[test]
    fn neighbouring_parts_do_not_run_into_each_other() {
        let mut shifted = Parts::new();
        shifted.execution = "executionn";
        shifted.node = "ode";
        assert_ne!(
            Parts::new().with(address_bytes),
            shifted.with(address_bytes)
        );
    }

    #[test]
    fn the_address_layout_is_fixed_by_its_version() {
        let mut expected = b"nebula:operation-ledger:open-request:v1\0".to_vec();
        expected.extend_from_slice(b"\0\0\0\x03org\0\0\0\x09workspace\0\0\0\x09execution");
        expected.extend_from_slice(b"\0\0\0\x04node\0\0\0\x0funit/v1/#000000");
        expected.extend_from_slice(b"\0\0\0\x0dcharge.create\0\0\0\x01");
        expected.extend_from_slice(b"\0\0\0\x06stripe\0\0\0\0\0\0\0\x07");
        expected.extend_from_slice(b"\0\0\0\x01\0\0\0\x03key\0\0\0\x06cred_1");
        assert_eq!(Parts::new().with(address_bytes), expected);
    }

    #[test]
    fn any_changed_or_missing_byte_is_rejected() {
        let vault = vault("k1", 1);
        Parts::new().with(|address| {
            let sealed = vault.seal(address, REQUEST).unwrap();
            for index in 0..sealed.envelope().len() {
                let mut changed = sealed.envelope().to_vec();
                changed[index] ^= 1;
                let changed = SealedRequest::from_envelope(changed).unwrap();
                assert!(vault.open(address, &changed).is_err(), "byte {index}");
            }
            for length in 1..sealed.envelope().len() {
                let cut = SealedRequest::from_envelope(sealed.envelope()[..length].to_vec());
                assert!(vault.open(address, &cut.unwrap()).is_err(), "cut {length}");
            }
        });
    }

    #[test]
    fn a_request_outlives_a_rotation_while_its_key_is_kept() {
        Parts::new().with(|address| {
            let sealed = vault("old", 1).seal(address, REQUEST).unwrap();
            let rotated = KeyringRequestVault::new(
                Arc::new(FixedKey("new", 2)),
                [("old".to_owned(), key(1))],
            );
            assert_eq!(rotated.open(address, &sealed).unwrap().as_ref(), REQUEST);
            assert_eq!(
                vault("new", 2).open(address, &sealed),
                Err(RequestVaultError::KeyUnavailable)
            );
            assert_eq!(
                vault("old", 2).open(address, &sealed),
                Err(RequestVaultError::Rejected),
                "a key id that names other bytes authenticates nothing"
            );
        });
    }

    #[test]
    fn an_ephemeral_vault_opens_only_its_own_requests() {
        let vault = KeyringRequestVault::ephemeral();
        Parts::new().with(|address| {
            let sealed = vault.seal(address, REQUEST).unwrap();
            assert_eq!(vault.open(address, &sealed).unwrap().as_ref(), REQUEST);
            assert_eq!(
                KeyringRequestVault::ephemeral().open(address, &sealed),
                Err(RequestVaultError::Rejected)
            );
        });
    }

    #[test]
    fn without_a_key_nothing_is_sealed_or_opened() {
        let keyless = KeyringRequestVault::new(Arc::new(NoKey), []);
        Parts::new().with(|address| {
            assert_eq!(
                keyless.seal(address, REQUEST),
                Err(RequestVaultError::KeyUnavailable)
            );
            let sealed = vault("k1", 1).seal(address, REQUEST).unwrap();
            assert_eq!(
                keyless.open(address, &sealed),
                Err(RequestVaultError::KeyUnavailable)
            );
        });
    }

    #[test]
    fn a_request_over_the_envelope_bound_is_refused() {
        let vault = vault("k1", 1);
        let overhead = 2 + "k1".len() + NONCE_BYTES + TAG_BYTES;
        Parts::new().with(|address| {
            let largest = vec![0; MAX_SEALED_REQUEST_BYTES - overhead];
            assert!(vault.seal(address, &largest).is_ok());
            let over = vec![0; MAX_SEALED_REQUEST_BYTES - overhead + 1];
            assert_eq!(vault.seal(address, &over), Err(RequestVaultError::TooLong));
        });
    }
}
