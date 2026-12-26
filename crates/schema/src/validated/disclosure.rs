//! What of a stored document may be shown to somebody who edits it.
//!
//! A document was checked against the schema of the day it was stored. Its
//! schema may have changed since: a field became a secret, moved to a credential
//! or was dropped. So the document is walked by the schema of today, and only
//! what that schema describes and does not protect is shown.

use std::fmt;

use indexmap::IndexMap;
use serde_json::{Map, Value};

use super::{
    MODE_PAYLOAD_KEY, MODE_SELECTOR_KEY, SchemaKind, SerdeTagging, ValidSchema, preparation,
};
use crate::{
    context::field_subtree_has_secret,
    field::{ModeField, Property},
    value::ValuePath,
};

/// Stored data as its editor may see it.
///
/// `Debug` never prints the data.
#[derive(Clone, PartialEq, Eq)]
pub struct DisclosedData {
    /// The stored data in the layout the schema takes, without what was withheld.
    pub data: Value,
    /// What was left out, in the order of the stored data.
    pub withheld: Vec<WithheldData>,
}

impl fmt::Debug for DisclosedData {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DisclosedData")
            .field("withheld", &self.withheld)
            .finish_non_exhaustive()
    }
}

/// A value that was left out of [`DisclosedData`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithheldData {
    /// Where the value would be in the disclosed data.
    pub path: ValuePath,
    /// Why it was left out.
    pub reason: WithheldReason,
}

/// Why a stored value is not shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithheldReason {
    /// The schema declares the value, or something in it, a secret.
    Secret,
    /// The schema has no field that describes the value.
    Undeclared,
}

impl ValidSchema {
    /// The part of a stored document that may be shown to somebody who edits it.
    ///
    /// The document may be older than this schema and need not satisfy it: a
    /// wrong or missing value is no error, because it is what the editor came
    /// to repair. Left out, and listed, are
    ///
    /// - a value the schema declares a secret, and a value of another shape
    ///   where the schema expects a container with a secret in it;
    /// - data that no field describes, because a field that moved to a
    ///   credential leaves its secret behind exactly like this. Keys are
    ///   undeclared where [`first_undeclared_path`](Self::first_undeclared_path)
    ///   says so.
    ///
    /// Read aliases are folded into the canonical key. Nothing else changes: no
    /// default is filled in and no transformer runs. In a list, `null` stands
    /// for an item that was left out, so the others keep their places.
    ///
    /// The gradual-typing [`Any`](SchemaKind::Any) schema shows everything. It
    /// describes no field, so it cannot tell that a value is out of place.
    #[must_use]
    pub fn disclose(&self, data: Value) -> DisclosedData {
        let mut walk = Disclosure::default();
        let root = ValuePath::root();
        let data = match self.kind() {
            SchemaKind::Any => Some(data),
            SchemaKind::Scalar => walk.misfit(data, false, root),
            SchemaKind::Record => walk.record(self.properties(), data, root),
            SchemaKind::Union => walk.union(self, data, root),
        };
        DisclosedData {
            data: data.unwrap_or(Value::Null),
            withheld: walk.withheld,
        }
    }
}

#[derive(Default)]
struct Disclosure {
    withheld: Vec<WithheldData>,
}

/// The recursion follows the schema, whose depth its builder bounds.
impl Disclosure {
    fn withhold(&mut self, reason: WithheldReason, path: ValuePath) -> Option<Value> {
        self.withheld.push(WithheldData { path, reason });
        None
    }

    fn record(&mut self, fields: &[Property], value: Value, path: ValuePath) -> Option<Value> {
        let Value::Object(values) = value else {
            return self.misfit(value, fields.iter().any(field_subtree_has_secret), path);
        };
        let mut values: IndexMap<String, Value> = values.into_iter().collect();
        preparation::fold_aliases(fields, &mut values);
        let shown: Map<String, Value> = values
            .into_iter()
            .filter_map(|(key, value)| {
                let path = path.push(&key);
                let shown = match fields.iter().find(|field| field.key().as_str() == key) {
                    Some(field) => self.property(field, value, path),
                    None => self.withhold(WithheldReason::Undeclared, path),
                };
                shown.map(|value| (key, value))
            })
            .collect();
        Some(Value::Object(shown))
    }

    fn property(&mut self, field: &Property, value: Value, path: ValuePath) -> Option<Value> {
        match (field, value) {
            // Nothing was given, so there is nothing to protect.
            (_, Value::Null) => Some(Value::Null),
            // How to protect a kind of field this version does not know is
            // unknown too.
            (Property::Secret(_) | Property::Unknown(_), _) => {
                self.withhold(WithheldReason::Secret, path)
            },
            // Data from before the field took a component, such as the token that
            // now lies in a login.
            (Property::Use(_), _) => self.withhold(WithheldReason::Undeclared, path),
            (Property::Object(object), value) => self.record(&object.fields, value, path),
            (Property::List(list), Value::Array(items)) => {
                let Some(item) = list.item.as_deref() else {
                    return Some(Value::Array(items));
                };
                let shown = items
                    .into_iter()
                    .enumerate()
                    .map(|(index, value)| {
                        self.property(item, value, path.push(index.to_string()))
                            .unwrap_or(Value::Null)
                    })
                    .collect();
                Some(Value::Array(shown))
            },
            (Property::Mode(mode), Value::Object(envelope)) => {
                Some(self.envelope(mode, envelope, (MODE_SELECTOR_KEY, MODE_PAYLOAD_KEY), &path))
            },
            (
                Property::Select(_) | Property::File(_) | Property::Json(_) | Property::Dynamic(_),
                value,
            ) => Some(value),
            (field, value) => self.misfit(value, field_subtree_has_secret(field), path),
        }
    }

    /// A value where a scalar belongs, or that is not the container its field is.
    fn misfit(&mut self, value: Value, secret_bearing: bool, path: ValuePath) -> Option<Value> {
        if value.is_null() {
            Some(value)
        } else if secret_bearing {
            self.withhold(WithheldReason::Secret, path)
        } else if value.is_object() || value.is_array() {
            self.withhold(WithheldReason::Undeclared, path)
        } else {
            Some(value)
        }
    }

    fn envelope(
        &mut self,
        mode: &ModeField,
        envelope: Map<String, Value>,
        (selector, payload): (&str, &str),
        path: &ValuePath,
    ) -> Value {
        let selected = match envelope.get(selector) {
            Some(value) => value.as_str().map(str::to_owned),
            None => mode.default_variant.clone(),
        };
        let shown: Map<String, Value> = envelope
            .into_iter()
            .filter_map(|(key, value)| {
                let path = path.push(&key);
                let shown = if key == selector && (value.is_string() || value.is_null()) {
                    Some(value)
                } else if key == payload {
                    self.payload(mode, selected.as_deref(), value, path)
                } else {
                    self.withhold(WithheldReason::Undeclared, path)
                };
                shown.map(|value| (key, value))
            })
            .collect();
        Value::Object(shown)
    }

    fn payload(
        &mut self,
        mode: &ModeField,
        selected: Option<&str>,
        value: Value,
        path: ValuePath,
    ) -> Option<Value> {
        let field = mode
            .variants
            .iter()
            .find(|variant| Some(variant.key.as_str()) == selected)
            .map(|variant| &variant.field)
            .filter(|field| field.key().as_str() != ModeField::EMPTY_PLACEHOLDER_KEY);
        match field {
            Some(field) => self.property(field, value, path),
            None if value.is_null() => Some(value),
            None => self.withhold(WithheldReason::Undeclared, path),
        }
    }

    /// A union is stored as serde writes the enum, not as a mode envelope.
    fn union(&mut self, schema: &ValidSchema, value: Value, path: ValuePath) -> Option<Value> {
        let (Some(Property::Mode(mode)), Some(tagging)) =
            (schema.properties().first(), schema.serde_tagging())
        else {
            return self.withhold(WithheldReason::Undeclared, path);
        };
        match (tagging, value) {
            (SerdeTagging::Adjacent { tag, content }, Value::Object(envelope)) => {
                Some(self.envelope(mode, envelope, (tag, content), &path))
            },
            (SerdeTagging::External, Value::Object(variants)) => {
                let shown: Map<String, Value> = variants
                    .into_iter()
                    .filter_map(|(key, value)| {
                        let path = path.push(&key);
                        self.payload(mode, Some(&key), value, path)
                            .map(|value| (key, value))
                    })
                    .collect();
                Some(Value::Object(shown))
            },
            (SerdeTagging::External, Value::String(variant))
                if mode.variants.iter().any(|known| known.key == variant) =>
            {
                Some(Value::String(variant))
            },
            (_, Value::Null) => Some(Value::Null),
            _ => self.withhold(WithheldReason::Undeclared, path),
        }
    }
}
