//! A place of a form that takes a saved component: a connection, a login, or
//! whatever offers an ability.
//!
//! The declaration is a [`UseField`](crate::UseField), whose [`UseTarget`] says
//! what fits. The choice is a [`ComponentRef`]. It stands in a value tree as
//! [`ValueTree::Use`](crate::ValueTree::Use), which no JSON data and no
//! expression can produce: a run may compute what it sends, and never whose
//! login it sends it with.

use std::{borrow::Cow, fmt};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, Visitor},
};

/// Stands between the two parts of [`ComponentRef::to_bytes`]. UTF-8 has no such
/// byte, so no id can move the border.
const SEPARATOR: u8 = 0xff;

/// What may stand at the place of a [`UseField`](crate::UseField).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum UseTarget {
    /// A saved component of one type.
    Component {
        /// Key of the type, such as `postgres.database`.
        key: Cow<'static, str>,
    },
    /// A saved component of any type that offers an ability.
    Ability {
        /// Key of the ability, such as `http.sign`.
        key: Cow<'static, str>,
        /// Version of the ability. Another version is another ability.
        version: u32,
    },
}

impl UseTarget {
    /// A saved component of the type `key`.
    #[must_use]
    pub const fn component(key: &'static str) -> Self {
        Self::Component {
            key: Cow::Borrowed(key),
        }
    }

    /// Any saved component that offers the ability `key` in this `version`.
    #[must_use]
    pub const fn ability(key: &'static str, version: u32) -> Self {
        Self::Ability {
            key: Cow::Borrowed(key),
            version,
        }
    }

    /// Key of the component type or of the ability.
    #[must_use]
    pub fn key(&self) -> &str {
        match self {
            Self::Component { key } | Self::Ability { key, .. } => key,
        }
    }

    /// Whether the schema alone can tell that `chosen` does not fit. Which types
    /// offer an ability is known only to the registry that holds them.
    pub(crate) fn refuses(&self, chosen: &ComponentRef) -> bool {
        matches!(self, Self::Component { key } if *key != chosen.of)
    }
}

impl fmt::Display for UseTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Component { key } => formatter.write_str(key),
            Self::Ability { key, version } => write!(formatter, "{key}@{version}"),
        }
    }
}

/// The saved component that was chosen for a place.
///
/// A field of this type is filled by [`ResolvedValues`](crate::ResolvedValues)
/// alone. It does not read from JSON, so a value that a run has received can
/// never name a component.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ComponentRef {
    id: String,
    of: String,
}

impl ComponentRef {
    /// The saved component `id`, which was of the type `of` when it was chosen.
    #[must_use]
    pub fn new(id: impl Into<String>, of: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            of: of.into(),
        }
    }

    /// Id of the saved component.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Key of its type at the time of the choice.
    #[must_use]
    pub fn of(&self) -> &str {
        &self.of
    }
}

impl ComponentRef {
    /// The form in which a typed value receives the choice.
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.id.len() + self.of.len() + 1);
        bytes.extend_from_slice(self.id.as_bytes());
        bytes.push(SEPARATOR);
        bytes.extend_from_slice(self.of.as_bytes());
        bytes
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let at = bytes.iter().position(|byte| *byte == SEPARATOR)?;
        let text = |bytes: &[u8]| str::from_utf8(bytes).map(str::to_owned).ok();
        Some(Self {
            id: text(&bytes[..at])?,
            of: text(&bytes[at + 1..])?,
        })
    }
}

/// Reads bytes and nothing else. JSON has no bytes, also when serde buffers it
/// for a flattened or a tagged type, so only a resolved value gets through.
impl<'de> Deserialize<'de> for ComponentRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ChosenVisitor;

        impl Visitor<'_> for ChosenVisitor {
            type Value = ComponentRef;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a component chosen in the form, not data")
            }

            fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<Self::Value, E> {
                ComponentRef::from_bytes(bytes)
                    .ok_or_else(|| E::invalid_value(de::Unexpected::Bytes(bytes), &self))
            }
        }

        deserializer.deserialize_any(ChosenVisitor)
    }
}

#[cfg(test)]
#[path = "component_use_tests.rs"]
mod tests;
