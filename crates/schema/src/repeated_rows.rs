//! Repeated rows in the lists that the author of a workflow writes out.

use nebula_validator::{DeferredRule, DiagnosticDisclosure, ExecutionMode, RuleView};
use serde_json::{Map, Value};

use crate::{ExpressionMode, ListField, Property, ValidSchema, ValidationError, ValuePath};

impl ValidSchema {
    /// The rows of `data` that repeat a key that their list allows once.
    ///
    /// `unique_by` belongs to the checks of a run, because most lists can hold
    /// an expression. A list that takes none is final as it is written, so this
    /// says at once what every run would refuse. Lists that take expressions are
    /// left out.
    #[must_use]
    pub fn repeated_rows(&self, data: &Map<String, Value>) -> Vec<ValidationError> {
        let mut found = Vec::new();
        members(
            self.properties(),
            data,
            &ValuePath::root(),
            false,
            &mut found,
        );
        found
    }
}

fn members(
    properties: &[Property],
    data: &Map<String, Value>,
    path: &ValuePath,
    is_final: bool,
    found: &mut Vec<ValidationError>,
) {
    for property in properties {
        let key = property.key().as_str();
        if let Some(value) = data.get(key) {
            visit(property, value, &path.push(key), is_final, found);
        }
    }
}

fn visit(
    property: &Property,
    value: &Value,
    path: &ValuePath,
    is_final: bool,
    found: &mut Vec<ValidationError>,
) {
    let is_final = is_final || *property.expression() == ExpressionMode::Forbidden;
    match (property, value) {
        (Property::Object(object), Value::Object(data)) => {
            members(&object.fields, data, path, is_final, found);
        },
        (Property::List(list), Value::Array(rows)) => {
            if is_final {
                found.extend(repeated(list, value, path));
            }
            if let Some(item) = &list.item {
                for (index, row) in rows.iter().enumerate() {
                    visit(item, row, &path.push(index.to_string()), is_final, found);
                }
            }
        },
        _ => {},
    }
}

fn repeated(
    list: &ListField,
    rows: &Value,
    path: &ValuePath,
) -> impl Iterator<Item = ValidationError> {
    let broken = list
        .rules
        .iter()
        .filter(|rule| matches!(rule.view(), RuleView::Deferred(DeferredRule::UniqueBy(_))))
        .filter_map(|rule| {
            nebula_validator::validate_rules(
                rows,
                std::slice::from_ref(rule),
                ExecutionMode::Deferred,
                DiagnosticDisclosure::OmitValue,
            )
            .err()
        });
    broken.flatten().map(move |error| {
        let row = error
            .param("index")
            .zip(error.param("path"))
            .and_then(|(index, key)| ValuePath::from_pointer(&format!("{path}/{index}{key}")).ok());
        ValidationError::builder(error.code.to_string())
            .at(row.unwrap_or_else(|| path.clone()))
            .message(error.rendered_message().into_owned())
            .source(error)
            .build()
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{Rule, Schema, field_key};

    fn rows(key: crate::FieldKey) -> ListField {
        let tag = Property::object(field_key!("item"))
            .property(Property::string(field_key!("id")).required());
        let tags = Property::list(field_key!("tags"))
            .item(tag)
            .with_rule(Rule::unique_by("id").unwrap());
        let row = Property::object(field_key!("item"))
            .property(Property::string(field_key!("name")).required())
            .property(tags);
        Property::list(key)
            .item(row)
            .with_rule(Rule::unique_by("name").unwrap())
    }

    #[test]
    fn only_a_list_without_expressions_is_final() {
        let schema = Schema::builder()
            .property(rows(field_key!("fixed")).no_expression())
            .property(rows(field_key!("open")))
            .build()
            .unwrap();
        let twice = json!([{"name": "a"}, {"name": "b"}, {"name": "a"}]);
        let nested = json!([{"name": "a", "tags": [{"id": "x"}, {"id": "x"}]}]);
        let places = |data: Value| {
            let found = schema.repeated_rows(data.as_object().unwrap());
            found
                .iter()
                .map(|error| {
                    assert_eq!(error.code(), "unique_by");
                    error.path().to_string()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(places(json!({"fixed": twice})), ["/fixed/2/name"]);
        assert_eq!(places(json!({"fixed": nested})), ["/fixed/0/tags/1/id"]);
        assert!(places(json!({"open": twice})).is_empty());
        assert!(places(json!({"fixed": [{"name": "a"}, {"name": "b"}]})).is_empty());
        assert!(places(json!({"fixed": null})).is_empty());
    }
}
