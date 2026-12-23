//! Checking an input whose data is not all there yet.

use nebula_schema::{
    AuthoredValue, Declaration, ExpressionMode, Predicate, Property, Rule, Schema, ValidSchema,
    ValidationReport, ValuePath, field_key, schema_of,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Serialize, Deserialize, Schema)]
struct Order {
    title: String,
    urgent: bool,
    rows: Vec<Row>,
    note: Option<Value>,
}

#[derive(Serialize, Deserialize, Schema)]
struct Row {
    sku: String,
    count: u8,
}

fn place(pointer: &str) -> ValuePath {
    ValuePath::from_pointer(pointer).unwrap()
}

fn check(schema: &ValidSchema, data: Value, later: &[&str]) -> Result<Vec<String>, Vec<String>> {
    let later: Vec<_> = later.iter().copied().map(place).collect();
    let told = |report: ValidationReport| {
        report
            .errors()
            .map(|error| format!("{} {}", error.code(), error.path()))
            .collect()
    };
    schema
        .validate_partial(AuthoredValue::from_data(data).unwrap(), &later)
        .map(|pending| {
            pending
                .iter()
                .map(|check| check.path().to_string())
                .collect()
        })
        .map_err(told)
}

#[test]
fn data_that_comes_later_is_not_missing_at_any_depth() {
    let schema = schema_of::<Order>().unwrap();
    let data = json!({
        "title": null, "urgent": null, "rows": [{"sku": "A-1", "count": null}], "note": {"by": null}
    });
    assert_eq!(
        check(
            &schema,
            data.clone(),
            &["/title", "/urgent", "/rows/0/count", "/note/by"]
        )
        .map(|_| ()),
        Ok(()),
        "a boolean takes no expression, but data from another node is data"
    );
    assert_eq!(
        check(&schema, data.clone(), &["/title", "/urgent", "/note/by"]),
        Err(vec!["required /rows/0/count".to_owned()])
    );
    assert_eq!(
        check(&schema, data, &["/title", "/rows/0/count", "/note/by"]),
        Err(vec!["required /urgent".to_owned()])
    );
}

#[test]
fn what_is_there_is_checked_in_full() {
    let schema = schema_of::<Order>().unwrap();
    assert_eq!(
        check(
            &schema,
            json!({"title": 5, "rows": [{"sku": "A-1", "count": 300}], "urgent": null}),
            &["/urgent"]
        ),
        Err(vec![
            "type_mismatch /title".to_owned(),
            "max /rows/0/count".to_owned()
        ])
    );
}

#[test]
fn a_rule_that_needs_later_data_is_pending() {
    let schema =
        Schema::builder()
            .property(Property::boolean(field_key!("urgent")).required())
            .property(Property::string(field_key!("reason")).required_when(
                Rule::predicate(Predicate::eq("urgent", json!(true)).unwrap()).unwrap(),
            ))
            .build()
            .unwrap();
    assert!(check(&schema, json!({"urgent": true}), &[]).is_err());
    assert_eq!(check(&schema, json!({"urgent": false}), &[]), Ok(vec![]));
    let pending = check(&schema, json!({"urgent": null}), &["/urgent"]).unwrap();
    assert!(pending.contains(&"/reason".to_owned()), "{pending:?}");
}

#[test]
fn a_field_for_expressions_alone_does_not_take_later_data() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("filter")).expression_mode(ExpressionMode::Required))
        .build()
        .unwrap();
    assert_eq!(
        check(&schema, json!({"filter": null}), &["/filter"]),
        Err(vec!["expression.required /filter".to_owned()])
    );
}

#[test]
fn the_declaration_of_a_place_follows_the_chosen_variant() {
    let schema = Schema::builder()
        .property(
            Property::list(field_key!("rows")).item(
                Property::object(field_key!("row")).property(
                    Property::mode(field_key!("auth"))
                        .variant("token", "Token", Property::string(field_key!("token")))
                        .variant("count", "Count", Property::integer(field_key!("count"))),
                ),
            ),
        )
        .property(Property::json(field_key!("body")))
        .build()
        .unwrap();
    let values = AuthoredValue::from_data(json!({
        "rows": [{"auth": {"mode": "count", "value": null}}, {"auth": {"mode": "token"}}],
        "body": {"deep": [1]}
    }))
    .unwrap();
    let declared = |pointer| match schema.declaration_at(&values, &place(pointer)) {
        Some(Declaration::Field(field)) => field.key().as_str().to_owned(),
        Some(Declaration::Open) => "open".to_owned(),
        None => "none".to_owned(),
    };
    for (pointer, expected) in [
        ("", "none"),
        ("/rows", "rows"),
        ("/rows/0", "row"),
        ("/rows/0/auth/value", "count"),
        ("/rows/1/auth/value", "token"),
        ("/rows/0/auth/other", "none"),
        ("/rows/5/auth", "none"),
        ("/body", "body"),
        ("/body/deep/0", "open"),
        ("/unknown", "none"),
    ] {
        assert_eq!(declared(pointer), expected, "{pointer}");
    }
    let any = ValidSchema::any();
    assert_eq!(
        any.declaration_at(&values, &place("/rows/0")),
        Some(Declaration::Open)
    );
}

#[test]
fn every_bad_value_is_told_at_once() {
    let schema = schema_of::<Order>().unwrap();
    let values = AuthoredValue::from_template_json(json!({
        "title": "{{ 1 + }}", "urgent": "{{ true }}", "rows": [{"sku": "{{ 2 + }}", "count": 1}]
    }))
    .unwrap();
    let report = schema.validate(values).unwrap_err();
    let told: Vec<_> = report
        .errors()
        .map(|error| format!("{} {}", error.code(), error.path()))
        .collect();
    assert_eq!(
        told,
        [
            "expression.parse /rows/0/sku",
            "expression.parse /title",
            "expression.forbidden /urgent"
        ]
    );
}

#[test]
fn an_object_that_declares_no_fields_takes_an_expression_at_any_key() {
    let object = |mode| {
        let row = Property::object(field_key!("row")).expression_mode(mode);
        let schema = Schema::builder().property(Property::list(field_key!("rows")).item(row));
        let values =
            AuthoredValue::from_template_json(json!({"rows": [{"a": {"b": "{{ 1 }}"}, "c": 2}]}));
        let checked = schema.build().unwrap().validate(values.unwrap());
        checked.map(|_| ()).map_err(|report| {
            let error = report.errors().next().unwrap();
            format!("{} {}", error.code(), error.path())
        })
    };
    assert_eq!(object(ExpressionMode::Allowed), Ok(()));
    assert_eq!(
        object(ExpressionMode::Forbidden),
        Err("expression.forbidden /rows/0/a/b".to_owned())
    );
}
