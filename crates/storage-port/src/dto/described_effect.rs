//! What an effect slot says about its effect, beyond the digest it is bound
//! by: the operation, the place it goes to, and — while the effect has no
//! answer — the request itself, sealed.
//!
//! The digest ([`RequestFingerprint`](super::RequestFingerprint)) decides
//! whether two requests are the same; it cannot say what was asked. A slot
//! left without an answer is exactly the one somebody has to look at or send
//! again, so it carries this description. Once the answer is known the
//! request has no further use and the ledger erases it in the same write.
//!
//! **The ledger never holds a plaintext request.** [`DescribedEffect`] takes
//! only a [`SealedRequest`], which a
//! [`RequestVault`](crate::store::RequestVault) produces; an adapter can
//! neither store nor read the bytes inside. Which requests may be kept at all
//! is decided before sealing, by the owner of the effect.

use core::fmt;

use super::EffectOccurrenceKey;

/// Longest operation key a description admits, in bytes.
pub const MAX_EFFECT_OPERATION_BYTES: usize = 64;

/// Longest single name inside an [`EffectPlace`], in bytes.
pub const MAX_EFFECT_PLACE_PART_BYTES: usize = 256;

/// Most credential slots an [`EffectPlace`] names.
pub const MAX_EFFECT_PLACE_CREDENTIALS: usize = 64;

/// Largest sealed request the ledger stores, in bytes.
pub const MAX_SEALED_REQUEST_BYTES: usize = 128 * 1024;

/// Bounded reason a described effect was rejected before persistence.
///
/// Carries no caller text: a description sits beside a request, and neither
/// belongs in an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
#[non_exhaustive]
pub enum DescribedEffectViolation {
    /// The operation key is empty, over [`MAX_EFFECT_OPERATION_BYTES`], or
    /// has a byte outside visible ASCII.
    #[error("effect operation key must be 1..=64 bytes of visible ASCII")]
    Operation,
    /// The operation version is zero.
    #[error("effect operation version must be at least 1")]
    Version,
    /// A name inside the place is empty, over
    /// [`MAX_EFFECT_PLACE_PART_BYTES`], or has a byte outside visible ASCII.
    #[error("effect place names must be 1..=256 bytes of visible ASCII")]
    PlacePart,
    /// The place names more than [`MAX_EFFECT_PLACE_CREDENTIALS`]
    /// credentials, or one credential slot twice.
    #[error("effect place must name at most 64 distinct credential slots")]
    PlaceCredentials,
    /// The sealed request is empty or over [`MAX_SEALED_REQUEST_BYTES`].
    #[error("sealed effect request must be 1..=131072 bytes")]
    SealedRequest,
}

/// Where one effect goes: the resource, the credentials behind it and the
/// configuration it had when the effect was prepared.
///
/// Holds names and identifiers only, never credential material. Whoever sends
/// the recorded request again compares this with what the resource resolves to
/// then: a resource that points elsewhere, or that uses another credential, is
/// another place.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "EffectPlaceWire", into = "EffectPlaceWire")]
pub struct EffectPlace {
    resource: String,
    credentials: Vec<(String, String)>,
    config_fingerprint: u64,
}

/// The durable shape of a place, read back through [`EffectPlace::new`].
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EffectPlaceWire {
    resource: String,
    credentials: std::collections::BTreeMap<String, String>,
    /// Hexadecimal: a JSON number loses digits above 2^53 in common readers.
    config_fingerprint: String,
}

impl From<EffectPlace> for EffectPlaceWire {
    fn from(place: EffectPlace) -> Self {
        Self {
            resource: place.resource,
            credentials: place.credentials.into_iter().collect(),
            config_fingerprint: format!("{:016x}", place.config_fingerprint),
        }
    }
}

impl TryFrom<EffectPlaceWire> for EffectPlace {
    type Error = DescribedEffectViolation;

    fn try_from(wire: EffectPlaceWire) -> Result<Self, Self::Error> {
        let config_fingerprint = (wire.config_fingerprint.len() == 16)
            .then(|| u64::from_str_radix(&wire.config_fingerprint, 16).ok())
            .flatten()
            .ok_or(DescribedEffectViolation::PlacePart)?;
        Self::new(wire.resource, wire.credentials, config_fingerprint)
    }
}

impl EffectPlace {
    /// Describe a place: the resource key, its `(slot, credential id)` pairs
    /// in any order, and the fingerprint of its configuration.
    ///
    /// # Errors
    ///
    /// Returns [`DescribedEffectViolation::PlacePart`] for an inadmissible
    /// name and [`DescribedEffectViolation::PlaceCredentials`] for too many
    /// credentials or a slot named twice.
    pub fn new(
        resource: impl Into<String>,
        credentials: impl IntoIterator<Item = (String, String)>,
        config_fingerprint: u64,
    ) -> Result<Self, DescribedEffectViolation> {
        let resource = resource.into();
        let mut credentials: Vec<_> = credentials
            .into_iter()
            .take(MAX_EFFECT_PLACE_CREDENTIALS + 1)
            .collect();
        credentials.sort_unstable();
        if credentials.len() > MAX_EFFECT_PLACE_CREDENTIALS
            || credentials.windows(2).any(|pair| pair[0].0 == pair[1].0)
        {
            return Err(DescribedEffectViolation::PlaceCredentials);
        }
        let admitted = visible_name(&resource, MAX_EFFECT_PLACE_PART_BYTES)
            && credentials.iter().all(|(slot, credential)| {
                visible_name(slot, MAX_EFFECT_PLACE_PART_BYTES)
                    && visible_name(credential, MAX_EFFECT_PLACE_PART_BYTES)
            });
        if !admitted {
            return Err(DescribedEffectViolation::PlacePart);
        }
        Ok(Self {
            resource,
            credentials,
            config_fingerprint,
        })
    }

    /// Key of the resource the effect runs against.
    #[must_use]
    pub fn resource(&self) -> &str {
        &self.resource
    }

    /// The resource's `(slot, credential id)` pairs, sorted by slot.
    #[must_use]
    pub fn credentials(&self) -> &[(String, String)] {
        &self.credentials
    }

    /// Fingerprint of the resource's configuration when the effect was
    /// prepared.
    #[must_use]
    pub const fn config_fingerprint(&self) -> u64 {
        self.config_fingerprint
    }
}

/// What one effect does and where: the operation, its interface version and
/// the place it goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectDescription {
    operation: String,
    version: u32,
    place: EffectPlace,
}

impl EffectDescription {
    /// Describe an effect.
    ///
    /// # Errors
    ///
    /// Returns [`DescribedEffectViolation::Operation`] for an inadmissible
    /// key and [`DescribedEffectViolation::Version`] for a zero version.
    pub fn new(
        operation: impl Into<String>,
        version: u32,
        place: EffectPlace,
    ) -> Result<Self, DescribedEffectViolation> {
        let operation = operation.into();
        if !visible_name(&operation, MAX_EFFECT_OPERATION_BYTES) {
            return Err(DescribedEffectViolation::Operation);
        }
        if version == 0 {
            return Err(DescribedEffectViolation::Version);
        }
        Ok(Self {
            operation,
            version,
            place,
        })
    }

    /// Key of the operation, unique within its resource.
    #[must_use]
    pub fn operation(&self) -> &str {
        &self.operation
    }

    /// Interface version the request was written for.
    #[must_use]
    pub const fn version(&self) -> u32 {
        self.version
    }

    /// Where the effect goes.
    #[must_use]
    pub const fn place(&self) -> &EffectPlace {
        &self.place
    }
}

/// An encrypted request, exactly as the ledger stores it.
///
/// Opaque: only the [`RequestVault`](crate::store::RequestVault) that sealed
/// it can open it, and only at the [`RequestAddress`] it was sealed for.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedRequest(Vec<u8>);

impl SealedRequest {
    /// Take the envelope a vault produced, or read one back from a row.
    ///
    /// # Errors
    ///
    /// Returns [`DescribedEffectViolation::SealedRequest`] when the envelope
    /// is empty or over [`MAX_SEALED_REQUEST_BYTES`].
    pub fn from_envelope(envelope: Vec<u8>) -> Result<Self, DescribedEffectViolation> {
        if envelope.is_empty() || envelope.len() > MAX_SEALED_REQUEST_BYTES {
            return Err(DescribedEffectViolation::SealedRequest);
        }
        Ok(Self(envelope))
    }

    /// The envelope bytes.
    #[must_use]
    pub fn envelope(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for SealedRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SealedRequest")
            .field("envelope_bytes", &self.0.len())
            .finish()
    }
}

/// The effect of one slot as the ledger records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescribedEffect {
    description: EffectDescription,
    open_request: Option<SealedRequest>,
}

impl DescribedEffect {
    /// Record `description`, with the request when it may be kept.
    #[must_use]
    pub const fn new(description: EffectDescription, open_request: Option<SealedRequest>) -> Self {
        Self {
            description,
            open_request,
        }
    }

    /// What the effect does and where.
    #[must_use]
    pub const fn description(&self) -> &EffectDescription {
        &self.description
    }

    /// The same effect once its answer is known: the description stays, the
    /// request is dropped.
    #[must_use]
    pub fn closed(self) -> Self {
        Self {
            open_request: None,
            ..self
        }
    }

    /// The sealed request, present only while the effect has no known answer
    /// and only when its owner was allowed to keep it.
    #[must_use]
    pub const fn open_request(&self) -> Option<&SealedRequest> {
        self.open_request.as_ref()
    }
}

/// The one place a sealed request opens at: its occurrence and description.
///
/// A vault authenticates every part of it, so an envelope copied to another
/// tenant, execution, node, occurrence, operation or place does not open.
#[derive(Debug, Clone, Copy)]
pub struct RequestAddress<'a> {
    occurrence: EffectOccurrenceKey<'a>,
    description: &'a EffectDescription,
}

impl<'a> RequestAddress<'a> {
    /// Address the request of `occurrence` described by `description`.
    #[must_use]
    pub const fn new(
        occurrence: EffectOccurrenceKey<'a>,
        description: &'a EffectDescription,
    ) -> Self {
        Self {
            occurrence,
            description,
        }
    }

    /// Natural address of the slot.
    #[must_use]
    pub const fn occurrence(&self) -> EffectOccurrenceKey<'a> {
        self.occurrence
    }

    /// What the effect does and where.
    #[must_use]
    pub const fn description(&self) -> &'a EffectDescription {
        self.description
    }
}

fn visible_name(name: &str, limit: usize) -> bool {
    !name.is_empty() && name.len() <= limit && name.bytes().all(|byte| byte.is_ascii_graphic())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(slot: &str, credential: &str) -> (String, String) {
        (slot.to_owned(), credential.to_owned())
    }

    fn place() -> EffectPlace {
        EffectPlace::new(
            "http.client",
            [pair("token", "cred_2"), pair("cert", "cred_1")],
            u64::MAX,
        )
        .unwrap()
    }

    #[test]
    fn a_place_reads_back_as_written_whatever_the_credential_order() {
        let place = place();
        let json = serde_json::to_value(&place).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "resource": "http.client",
                "credentials": {"cert": "cred_1", "token": "cred_2"},
                "config_fingerprint": "ffffffffffffffff",
            })
        );
        assert_eq!(serde_json::from_value::<EffectPlace>(json).unwrap(), place);
        let reordered = EffectPlace::new(
            "http.client",
            [pair("cert", "cred_1"), pair("token", "cred_2")],
            u64::MAX,
        );
        assert_eq!(reordered, Ok(place));
    }

    #[test]
    fn a_stored_place_that_breaks_the_rules_does_not_read_back() {
        for broken in [
            serde_json::json!({"resource": "", "credentials": {}, "config_fingerprint": "0000000000000000"}),
            serde_json::json!({"resource": "a b", "credentials": {}, "config_fingerprint": "0000000000000000"}),
            serde_json::json!({"resource": "http", "credentials": {}, "config_fingerprint": "7"}),
            serde_json::json!({"resource": "http", "credentials": {}, "config_fingerprint": "000000000000000g"}),
            serde_json::json!({"resource": "http", "credentials": {}}),
            serde_json::json!({"resource": "http", "credentials": {}, "config_fingerprint": "0000000000000000", "url": "x"}),
        ] {
            assert!(serde_json::from_value::<EffectPlace>(broken).is_err());
        }
    }

    #[test]
    fn a_place_names_each_credential_slot_once_and_at_most_64_of_them() {
        assert_eq!(
            EffectPlace::new("http", [pair("token", "a"), pair("token", "b")], 0),
            Err(DescribedEffectViolation::PlaceCredentials)
        );
        let slots = |count: usize| (0..count).map(|index| pair(&format!("s{index}"), "c"));
        assert!(EffectPlace::new("http", slots(64), 0).is_ok());
        assert_eq!(
            EffectPlace::new("http", slots(65), 0),
            Err(DescribedEffectViolation::PlaceCredentials)
        );
        assert_eq!(
            EffectPlace::new("http", [pair("token", "")], 0),
            Err(DescribedEffectViolation::PlacePart)
        );
    }

    #[test]
    fn a_description_needs_a_key_and_a_version() {
        assert!(EffectDescription::new("charge.create", 1, place()).is_ok());
        assert_eq!(
            EffectDescription::new("", 1, place()),
            Err(DescribedEffectViolation::Operation)
        );
        assert_eq!(
            EffectDescription::new("x".repeat(65), 1, place()),
            Err(DescribedEffectViolation::Operation)
        );
        assert_eq!(
            EffectDescription::new("charge.create", 0, place()),
            Err(DescribedEffectViolation::Version)
        );
    }

    #[test]
    fn an_envelope_is_bounded_and_never_printed() {
        assert_eq!(
            SealedRequest::from_envelope(Vec::new()),
            Err(DescribedEffectViolation::SealedRequest)
        );
        assert_eq!(
            SealedRequest::from_envelope(vec![0; MAX_SEALED_REQUEST_BYTES + 1]),
            Err(DescribedEffectViolation::SealedRequest)
        );
        let sealed = SealedRequest::from_envelope(vec![7; MAX_SEALED_REQUEST_BYTES]).unwrap();
        assert_eq!(
            format!("{sealed:?}"),
            "SealedRequest { envelope_bytes: 131072 }"
        );
    }
}
