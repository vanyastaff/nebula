//! The open part of what a credential was made from, for the form that edits it.
//!
//! The state of a credential need not hold what was submitted: a login turns it
//! into tokens. So the submitted properties are kept beside the state in the
//! encrypted payload, see [`state_envelope`](crate::state_envelope), without
//! their secrets. Every write that brings no properties of its own copies those
//! of the row it replaces.

use nebula_schema::{SchemaKind, ValidSchema, ValuePath, WithheldData, WithheldReason};
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use serde_json::Value;

use super::error::CredentialServiceError;
use super::facade::CredentialService;
use crate::TenantScope;

/// The properties a credential was made from, as its edit form may show them.
#[derive(Clone, PartialEq, Eq)]
pub struct CredentialProperties {
    /// The type of the credential, whose form edits the properties.
    pub credential_key: String,
    /// The submitted properties without what is `withheld`, or `None` if they
    /// are not known: the credential was saved by a build that did not keep
    /// them, or its type describes no fields.
    pub data: Option<Value>,
    /// What `data` lacks. A secret has to be entered again.
    pub withheld: Vec<WithheldData>,
    /// The version of the credential.
    pub version: u64,
}

/// Prints no submitted value.
impl std::fmt::Debug for CredentialProperties {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CredentialProperties")
            .field("credential_key", &self.credential_key)
            .field("known", &self.data.is_some())
            .field("withheld", &self.withheld)
            .field("version", &self.version)
            .finish()
    }
}

/// Submitted properties without their secrets, as they are stored.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct OpenProperties {
    data: Value,
    /// Where a secret was submitted.
    #[serde(deserialize_with = "read_places")]
    secrets: Vec<ValuePath>,
}

fn read_places<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<ValuePath>, D::Error> {
    Vec::<String>::deserialize(deserializer)?
        .iter()
        .map(|place| {
            ValuePath::from_pointer(place).map_err(|_| D::Error::custom("not a JSON Pointer"))
        })
        .collect()
}

impl OpenProperties {
    /// The open part of `submitted`, as `schema` tells it from the secrets.
    ///
    /// A schema that describes no fields cannot tell a secret from the rest, so
    /// nothing is kept.
    pub(crate) fn of(schema: &ValidSchema, submitted: &Value) -> Option<Self> {
        if schema.kind() == SchemaKind::Any {
            return None;
        }
        let shown = schema.disclose(submitted.clone());
        Some(Self {
            data: shown.data,
            secrets: shown
                .withheld
                .into_iter()
                .filter(|withheld| withheld.reason == WithheldReason::Secret)
                .map(|withheld| withheld.path)
                .collect(),
        })
    }
}

impl CredentialService {
    /// What the edit form of a credential starts with.
    ///
    /// The type may have changed since the credential was saved. So the stored
    /// properties go through its schema of today, which leaves out what has
    /// become a secret. The state is not looked at: a credential whose state
    /// this build refuses is one that somebody wants to enter again.
    pub(crate) async fn properties(
        &self,
        scope: &TenantScope,
        id: &str,
    ) -> Result<CredentialProperties, CredentialServiceError> {
        let stored = self.load_owned(scope, id).await?;
        let schema = self
            .registered(stored.credential_key())?
            .definition
            .base()
            .schema();
        let (data, withheld) = match Self::stored_extras(&stored)?.properties {
            Some(OpenProperties { data, secrets }) => {
                let shown = schema.disclose(data);
                let secrets = secrets.into_iter().map(|path| WithheldData {
                    path,
                    reason: WithheldReason::Secret,
                });
                (Some(shown.data), secrets.chain(shown.withheld).collect())
            },
            None => (None, Vec::new()),
        };
        Ok(CredentialProperties {
            credential_key: stored.credential_key().to_owned(),
            data,
            withheld,
            version: stored.version().get() as u64,
        })
    }
}
