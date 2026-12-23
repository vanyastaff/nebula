//! Rules of list items and byte limits, from the derive to the form.

use nebula_schema::{
    AuthoredValue, HasSchema, PropertyTypeContract, Schema, SchemaDirection, ValidSchema,
};
use serde_json::{Value, json};

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Issue {
    #[property(validate(items(max = 3), each(length(min = 1, max = 5), pattern = "^[a-zж]*$")))]
    labels: Vec<String>,
    #[property(validate(each(range(1..=9))))]
    scores: Option<Vec<u8>>,
    #[property(validate(max_bytes = 6))]
    title: Option<String>,
}

fn schema() -> ValidSchema {
    <Issue as HasSchema>::schema().expect("a valid schema")
}

/// Codes and paths of what the schema refuses in `data`.
fn refused(data: Value) -> Vec<String> {
    let values = AuthoredValue::from_data(data).expect("plain data");
    match schema().validate(values) {
        Ok(_) => Vec::new(),
        Err(report) => report
            .errors()
            .map(|error| format!("{} {}", error.code(), error.path()))
            .collect(),
    }
}

#[test]
fn each_item_follows_the_rules_and_the_error_names_it() {
    assert!(refused(json!({"labels": ["bug", "ux"], "scores": [1, 9]})).is_empty());
    assert_eq!(
        refused(json!({"labels": ["bug", "too long"]}))[0],
        "max_length /labels/1"
    );
    assert_eq!(refused(json!({"labels": [""]})), ["min_length /labels/0"]);
    assert_eq!(
        refused(json!({"labels": ["UX"]})),
        ["invalid_format /labels/0"]
    );
    assert_eq!(
        refused(json!({"labels": ["ux"], "scores": [3, 10]})),
        ["max /scores/1"]
    );
}

#[test]
fn max_bytes_counts_bytes_and_not_characters() {
    assert!(refused(json!({"labels": ["ux"], "title": "abcdef"})).is_empty());
    assert!(refused(json!({"labels": ["ux"], "title": "при"})).is_empty());
    assert_eq!(
        refused(json!({"labels": ["ux"], "title": "прив"})),
        ["max_bytes /title"]
    );
}

#[test]
fn the_form_states_the_rules() {
    let form = serde_json::to_value(schema().form().expect("a form")).expect("plain data");
    let fields = &form["root"]["fields"];
    let labels = &fields[0]["input"]["item"];
    assert_eq!(
        labels["constraints"],
        json!({"min_length": 1, "max_length": 5, "pattern": "^[a-zж]*$"}),
        "{form}"
    );
    assert_eq!(fields[2]["constraints"], json!({"max_bytes": 6}));
    assert_eq!(fields[2].get("server_rules"), None);
}

#[cfg(feature = "schemars")]
#[test]
fn json_schema_states_what_it_can() {
    let exported = schema().json_schema().expect("a document").to_value();
    let title = &exported["properties"]["title"];
    assert!(title.to_string().contains(r#""maxLength":6"#), "{title}");
    assert!(
        title.to_string().contains(r#""x-nebula-max-bytes":6"#),
        "{title}"
    );
}

#[test]
fn the_definition_graph_refuses_item_rules_instead_of_losing_them() {
    let report = <Issue as PropertyTypeContract>::definition(SchemaDirection::Input)
        .expect_err("the graph has no place for item rules");
    assert_eq!(
        report.errors().next().expect("an error").code(),
        "schema.type.item_rules"
    );
}
