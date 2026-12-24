//! Service-owned identity and fencing context for interactive continuations.
//!
//! Version 1 readers accept the legacy raw protocol payload as a Create
//! continuation, and a Create that has nothing to add still serializes as that
//! raw payload. ReauthorizeExisting, and a Create with the open part of the
//! submitted properties, emit the versioned service envelope and therefore
//! require version 1 readers. A reader from before the properties ignores them:
//! the credential then has none for its edit form.

use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroize;

use super::properties::OpenProperties;
use crate::PendingState;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum AcquisitionIntent {
    Create {
        credential_key: String,
    },
    ReauthorizeExisting {
        credential_id: String,
        observed_version: u64,
        observed_material_epoch: u64,
        credential_key: String,
    },
}

impl AcquisitionIntent {
    pub(crate) fn create_for_key(credential_key: &str) -> Self {
        Self::Create {
            credential_key: credential_key.to_owned(),
        }
    }

    pub(crate) fn expectation(&self) -> AcquisitionExpectation {
        match self {
            Self::Create { credential_key, .. } => AcquisitionExpectation::Create {
                credential_key: credential_key.clone(),
            },
            Self::ReauthorizeExisting {
                credential_id,
                observed_version,
                observed_material_epoch,
                credential_key,
                ..
            } => AcquisitionExpectation::ReauthorizeExisting {
                credential_id: credential_id.clone(),
                observed_version: *observed_version,
                observed_material_epoch: *observed_material_epoch,
                credential_key: credential_key.clone(),
            },
        }
    }
}

impl std::fmt::Debug for AcquisitionIntent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Create { .. } => "AcquisitionIntent::Create([redacted])",
            Self::ReauthorizeExisting { .. } => {
                "AcquisitionIntent::ReauthorizeExisting([redacted])"
            },
        })
    }
}

impl Zeroize for AcquisitionIntent {
    fn zeroize(&mut self) {
        match self {
            Self::Create { credential_key } => {
                credential_key.zeroize();
            },
            Self::ReauthorizeExisting {
                credential_id,
                observed_version,
                observed_material_epoch,
                credential_key,
            } => {
                credential_id.zeroize();
                *observed_version = 0;
                *observed_material_epoch = 0;
                credential_key.zeroize();
            },
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum AcquisitionExpectation {
    Create {
        credential_key: String,
    },
    ReauthorizeExisting {
        credential_id: String,
        observed_version: u64,
        observed_material_epoch: u64,
        credential_key: String,
    },
}

/// What an acquisition was started for, and from what.
pub(crate) struct StartedAcquisition {
    pub(crate) intent: AcquisitionIntent,
    /// The open part of the submitted properties. The credential gets them when
    /// the login ends.
    pub(crate) properties: Option<OpenProperties>,
}

impl From<AcquisitionIntent> for StartedAcquisition {
    fn from(intent: AcquisitionIntent) -> Self {
        Self {
            intent,
            properties: None,
        }
    }
}

pub(crate) struct AcquisitionPending<P: Zeroize> {
    intent: Option<AcquisitionIntent>,
    properties: Option<OpenProperties>,
    protocol: P,
}

impl<P: Zeroize> AcquisitionPending<P> {
    pub(crate) fn new(started: impl Into<StartedAcquisition>, protocol: P) -> Self {
        let StartedAcquisition { intent, properties } = started.into();
        Self {
            intent: Some(intent),
            properties,
            protocol,
        }
    }

    pub(crate) fn intent_matches(&self, expected: &AcquisitionExpectation) -> bool {
        match &self.intent {
            Some(intent) => &intent.expectation() == expected,
            None => matches!(expected, AcquisitionExpectation::Create { .. }),
        }
    }

    pub(crate) fn started(&self, credential_key: &str) -> StartedAcquisition {
        StartedAcquisition {
            intent: self
                .intent
                .clone()
                .unwrap_or_else(|| AcquisitionIntent::create_for_key(credential_key)),
            properties: self.properties.clone(),
        }
    }

    pub(crate) fn protocol(&self) -> &P {
        &self.protocol
    }

    /// The same for the next step of the login.
    pub(crate) fn started_for_next(
        &self,
        expected: &AcquisitionExpectation,
    ) -> Option<StartedAcquisition> {
        let intent = self.intent.clone().or_else(|| match expected {
            AcquisitionExpectation::Create { credential_key } => {
                Some(AcquisitionIntent::create_for_key(credential_key))
            },
            AcquisitionExpectation::ReauthorizeExisting { .. } => None,
        })?;
        Some(StartedAcquisition {
            intent,
            properties: self.properties.clone(),
        })
    }
}

impl<P: Zeroize> Zeroize for AcquisitionPending<P> {
    fn zeroize(&mut self) {
        self.intent.zeroize();
        self.properties = None;
        self.protocol.zeroize();
    }
}

impl<P: Zeroize> Drop for AcquisitionPending<P> {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl<P: Zeroize> zeroize::ZeroizeOnDrop for AcquisitionPending<P> {}

impl<P> PendingState for AcquisitionPending<P>
where
    P: PendingState,
{
    const KIND: &'static str = P::KIND;

    fn expires_in(&self) -> Duration {
        self.protocol.expires_in()
    }
}

impl<P: Zeroize> std::fmt::Debug for AcquisitionPending<P> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AcquisitionPending([redacted])")
    }
}

#[derive(Serialize, Deserialize)]
struct VersionedPending<P> {
    version: u8,
    intent: AcquisitionIntent,
    #[serde(default)]
    properties: Option<OpenProperties>,
    protocol: P,
}

#[derive(Serialize)]
struct VersionedPendingRef<'a, P> {
    version: u8,
    intent: &'a AcquisitionIntent,
    #[serde(skip_serializing_if = "Option::is_none")]
    properties: Option<&'a OpenProperties>,
    protocol: &'a P,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PendingWire<P> {
    Versioned(VersionedPending<P>),
    Legacy(P),
}

impl<P> Serialize for AcquisitionPending<P>
where
    P: Serialize + Zeroize,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let intent = match &self.intent {
            Some(AcquisitionIntent::Create { .. }) if self.properties.is_none() => None,
            intent => intent.as_ref(),
        };
        match intent {
            Some(intent) => VersionedPendingRef {
                version: 1,
                intent,
                properties: self.properties.as_ref(),
                protocol: &self.protocol,
            }
            .serialize(serializer),
            None => self.protocol.serialize(serializer),
        }
    }
}

impl<'de, P> Deserialize<'de> for AcquisitionPending<P>
where
    P: Deserialize<'de> + Zeroize,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match PendingWire::<P>::deserialize(deserializer)? {
            PendingWire::Versioned(versioned) if versioned.version == 1 => Ok(Self {
                intent: Some(versioned.intent),
                properties: versioned.properties,
                protocol: versioned.protocol,
            }),
            PendingWire::Versioned(_) => Err(serde::de::Error::custom(
                "unsupported credential acquisition pending version",
            )),
            PendingWire::Legacy(protocol) => Ok(Self {
                intent: None,
                properties: None,
                protocol,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use zeroize::Zeroize;

    use super::{
        AcquisitionExpectation, AcquisitionIntent, AcquisitionPending, OpenProperties,
        StartedAcquisition,
    };

    #[derive(serde::Serialize, serde::Deserialize)]
    struct ProtocolPending(String);

    impl Zeroize for ProtocolPending {
        fn zeroize(&mut self) {
            self.0.zeroize();
        }
    }

    impl Drop for ProtocolPending {
        fn drop(&mut self) {
            self.zeroize();
        }
    }

    impl zeroize::ZeroizeOnDrop for ProtocolPending {}

    impl crate::PendingState for ProtocolPending {
        const KIND: &'static str = "test";

        fn expires_in(&self) -> std::time::Duration {
            std::time::Duration::from_mins(1)
        }
    }

    #[test]
    fn inspection_preserves_durable_reauthorization_and_only_promotes_legacy_to_create() {
        let intent = AcquisitionIntent::ReauthorizeExisting {
            credential_id: "stored-id".to_owned(),
            observed_version: 7,
            observed_material_epoch: 3,
            credential_key: "stored-key".to_owned(),
        };
        let pending =
            AcquisitionPending::new(intent.clone(), ProtocolPending("protocol".to_owned()));
        assert_eq!(pending.started("untrusted-key").intent, intent);
        let legacy: AcquisitionPending<ProtocolPending> =
            serde_json::from_str(r#""legacy""#).expect("legacy");
        assert_eq!(
            legacy.started("routing-key").intent,
            AcquisitionIntent::create_for_key("routing-key")
        );
    }

    #[test]
    fn create_wire_stays_legacy_while_reauthorization_is_versioned() {
        let legacy: AcquisitionPending<ProtocolPending> =
            serde_json::from_str(r#""legacy-secret""#).expect("legacy payload decodes");
        let create = AcquisitionExpectation::Create {
            credential_key: "provider.test".to_owned(),
        };
        assert!(legacy.intent_matches(&create));
        assert!(
            !legacy.intent_matches(&AcquisitionExpectation::ReauthorizeExisting {
                credential_id: "credential".to_owned(),
                observed_version: 1,
                observed_material_epoch: 1,
                credential_key: "provider.test".to_owned(),
            })
        );
        let next_create = AcquisitionPending::new(
            legacy
                .started_for_next(&create)
                .expect("legacy create intent promotes for the next step"),
            ProtocolPending("next-protocol-secret".to_owned()),
        );
        let next_create_wire =
            crate::serde_secret::expose_for_serialization(|| serde_json::to_value(&next_create))
                .expect("next create payload serializes");
        assert_eq!(next_create_wire, "next-protocol-secret");

        let create_pending = AcquisitionPending::new(
            AcquisitionIntent::create_for_key("provider.test"),
            ProtocolPending("protocol-secret".to_owned()),
        );
        let create_wire =
            crate::serde_secret::expose_for_serialization(|| serde_json::to_value(&create_pending))
                .expect("create payload serializes");
        assert_eq!(create_wire, "protocol-secret");

        let reauthorization = AcquisitionPending::new(
            AcquisitionIntent::ReauthorizeExisting {
                credential_id: "credential".to_owned(),
                observed_version: 1,
                observed_material_epoch: 1,
                credential_key: "provider.test".to_owned(),
            },
            ProtocolPending("protocol-secret".to_owned()),
        );
        let reauthorization_wire = crate::serde_secret::expose_for_serialization(|| {
            serde_json::to_value(&reauthorization)
        })
        .expect("reauthorization payload serializes");
        assert_eq!(reauthorization_wire["version"], 1);
        assert_eq!(reauthorization_wire["protocol"], "protocol-secret");
    }

    /// The open properties wait with the login, through each of its steps. A
    /// reader from before them takes the same payload and ignores them.
    #[test]
    fn a_login_keeps_what_it_was_started_from() {
        let properties: OpenProperties = serde_json::from_value(serde_json::json!({
            "data": {"account": "ada"},
            "secrets": ["/password"],
        }))
        .expect("stored properties");
        let store = |pending: &AcquisitionPending<ProtocolPending>| {
            crate::serde_secret::expose_for_serialization(|| serde_json::to_value(pending))
                .expect("the payload serializes")
        };
        let read = |stored: serde_json::Value| {
            serde_json::from_value::<AcquisitionPending<ProtocolPending>>(stored)
                .expect("the payload is readable")
        };
        for intent in [
            AcquisitionIntent::create_for_key("provider.test"),
            AcquisitionIntent::ReauthorizeExisting {
                credential_id: "credential".to_owned(),
                observed_version: 1,
                observed_material_epoch: 1,
                credential_key: "provider.test".to_owned(),
            },
        ] {
            let started = StartedAcquisition {
                intent: intent.clone(),
                properties: Some(properties.clone()),
            };
            let first = read(store(&AcquisitionPending::new(
                started,
                ProtocolPending("first".to_owned()),
            )));
            let next = first
                .started_for_next(&intent.expectation())
                .expect("the same login goes on");
            let mut stored = store(&AcquisitionPending::new(
                next,
                ProtocolPending("second".to_owned()),
            ));
            let started = read(stored.clone()).started("untrusted-key");
            assert_eq!(started.intent, intent);
            assert!(started.properties.as_ref() == Some(&properties));

            stored
                .as_object_mut()
                .expect("versioned")
                .remove("properties");
            let older = read(stored);
            assert!(older.intent_matches(&intent.expectation()));
            assert_eq!(older.protocol().0, "second");
        }
    }

    #[test]
    fn reauthorization_intent_is_exact_and_debug_is_redacted() {
        let intent = AcquisitionIntent::ReauthorizeExisting {
            credential_id: "credential-canary".to_owned(),
            observed_version: 7,
            observed_material_epoch: 3,
            credential_key: "provider.secret-key".to_owned(),
        };
        let pending = AcquisitionPending::new(intent.clone(), ProtocolPending("secret".into()));

        assert!(pending.intent_matches(&intent.expectation()));
        assert!(
            !pending.intent_matches(&AcquisitionExpectation::ReauthorizeExisting {
                credential_id: "substituted".to_owned(),
                observed_version: 7,
                observed_material_epoch: 3,
                credential_key: "provider.secret-key".to_owned(),
            })
        );
        assert!(
            !pending.intent_matches(&AcquisitionExpectation::ReauthorizeExisting {
                credential_id: "credential-canary".to_owned(),
                observed_version: 7,
                observed_material_epoch: 3,
                credential_key: "provider.substituted".to_owned(),
            })
        );
        assert_eq!(
            format!("{intent:?}"),
            "AcquisitionIntent::ReauthorizeExisting([redacted])"
        );
        assert_eq!(format!("{pending:?}"), "AcquisitionPending([redacted])");
    }
}
