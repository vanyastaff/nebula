//! A change to one stored value: leave it, clear it or write a new one.
//!
//! An action that updates a record needs three answers for each value, and an
//! empty input can stand for only one of them. The person who fills in the form
//! picks the answer, so nothing is cleared by accident.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// What to do with a stored value.
///
/// In a record that derives [`Schema`](derive@crate::Schema) the field is an
/// optional choice, and every setting of `#[property(..)]` that describes a value
/// describes the new one:
///
/// ```
/// use nebula_schema::{Patch, Schema};
/// use serde::Deserialize;
///
/// #[derive(Schema, Deserialize)]
/// #[schema(at_least_one(title, assignee, message = "Change something"))]
/// struct UpdateIssue {
///     id: String,
///     #[property(validate(length(max = 80)))]
///     title: Patch<String>,
///     assignee: Patch<String>,
/// }
///
/// let update: UpdateIssue = serde_json::from_value(serde_json::json!({
///     "id": "NEB-1",
///     "assignee": {"mode": "clear"},
/// }))?;
/// assert_eq!(update.title, Patch::Keep);
/// assert_eq!(update.assignee, Patch::Clear);
/// # Ok::<(), serde_json::Error>(())
/// ```
///
/// | Answer | Submitted as |
/// |---|---|
/// | [`Keep`](Self::Keep) | no key |
/// | [`Clear`](Self::Clear) | `{"mode": "clear"}` |
/// | [`Set`](Self::Set) | `{"mode": "set", "value": ..}` |
///
/// The new value is required: `null`, an empty text and an empty list are refused,
/// and so an expression without a result cannot clear anything. Use `Option<T>` for
/// a value that can be replaced but not cleared.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Patch<T> {
    /// Leave the stored value as it is.
    #[default]
    Keep,
    /// Remove the stored value.
    Clear,
    /// Store this value.
    Set(T),
}

impl<T> Patch<T> {
    /// Whether the stored value stays as it is; for `skip_serializing_if`.
    #[must_use]
    pub const fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }

    /// The change with a reference to the new value.
    #[must_use]
    pub const fn as_ref(&self) -> Patch<&T> {
        match self {
            Self::Keep => Patch::Keep,
            Self::Clear => Patch::Clear,
            Self::Set(value) => Patch::Set(value),
        }
    }

    /// The member of a JSON body in which a missing key keeps the value and `null`
    /// clears it, as in a JSON merge patch.
    ///
    /// ```
    /// use nebula_schema::Patch;
    /// use serde::Serialize;
    ///
    /// #[derive(Serialize)]
    /// struct Body {
    ///     #[serde(skip_serializing_if = "Option::is_none")]
    ///     title: Option<Option<String>>,
    ///     #[serde(skip_serializing_if = "Option::is_none")]
    ///     assignee: Option<Option<String>>,
    /// }
    ///
    /// let body = Body {
    ///     title: Patch::Keep.into_change(),
    ///     assignee: Patch::Clear.into_change(),
    /// };
    /// assert_eq!(serde_json::to_string(&body)?, r#"{"assignee":null}"#);
    /// # Ok::<(), serde_json::Error>(())
    /// ```
    #[must_use]
    pub fn into_change(self) -> Option<Option<T>> {
        match self {
            Self::Keep => None,
            Self::Clear => Some(None),
            Self::Set(value) => Some(Some(value)),
        }
    }
}

/// The two answers that have a value on the wire, tagged as a mode is.
#[derive(Serialize, Deserialize)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
enum Change<T> {
    Set(T),
    Clear,
}

impl<T: Serialize> Serialize for Patch<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Keep => None,
            Self::Clear => Some(Change::Clear),
            Self::Set(value) => Some(Change::Set(value)),
        }
        .serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Patch<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // serde reads a missing key as an absent option, so a record needs no
        // `#[serde(default)]` for it.
        Ok(match Option::<Change<T>>::deserialize(deserializer)? {
            None => Self::Keep,
            Some(Change::Clear) => Self::Clear,
            Some(Change::Set(value)) => Self::Set(value),
        })
    }
}
