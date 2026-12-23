//! A record with conditions as the item of a list: every row reads itself.

use nebula_schema::{
    AuthoredValue, FieldPath, HasSchema, Predicate, Property, Rule, Schema, SchemaBuilder,
    ValidSchema, ValidationReport, ValuePath, field::ListField, field_key,
};
use rstest::rstest;
use serde_json::{Value, json};

#[derive(Schema)]
#[schema(condition(by_email, eq(field(kind), "email")))]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Recipient {
    kind: String,
    #[property(
        display(visible_when(condition(by_email))),
        input(required_when(condition(by_email)))
    )]
    address: Option<String>,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Send {
    to: Vec<Recipient>,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Batch {
    kind: Option<String>,
    sends: Vec<Send>,
}

#[derive(Schema)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
#[expect(dead_code, reason = "only the derived schema is inspected")]
enum Delivery {
    Skip,
    Notify(Recipient),
    Several { to: Vec<Recipient> },
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Digest {
    deliveries: Vec<Delivery>,
}

fn failures(schema: &ValidSchema, data: Value) -> Vec<(String, String)> {
    let values = AuthoredValue::from_data(data).unwrap();
    match schema.validate(values) {
        Ok(_) => Vec::new(),
        Err(report) => report
            .errors()
            .map(|error| (error.code().to_owned(), error.path().to_string()))
            .collect(),
    }
}

fn missing(paths: &[&str]) -> Vec<(String, String)> {
    paths
        .iter()
        .map(|path| ("required".to_owned(), (*path).to_owned()))
        .collect()
}

#[rstest]
#[case::one_row(
    json!([{"kind": "phone"}, {"kind": "email"}, {"kind": "email", "address": "a@b.c"}]),
    &["/to/1/address"]
)]
#[case::several_rows(
    json!([{"kind": "email"}, {"kind": "phone"}, {"kind": "email"}]),
    &["/to/0/address", "/to/2/address"]
)]
fn a_condition_reads_the_row_of_its_field(#[case] to: Value, #[case] expected: &[&str]) {
    let schema = Send::schema().unwrap();
    assert_eq!(failures(&schema, json!({ "to": to })), missing(expected));
}

#[test]
fn a_row_in_a_row_reads_the_inner_one() {
    let data = json!({
        "kind": "email",
        "sends": [
            {"to": [{"kind": "phone"}, {"kind": "email"}]},
            {"to": [{"kind": "email"}, {"kind": "phone"}]},
        ],
    });
    assert_eq!(
        failures(&Batch::schema().unwrap(), data),
        missing(&["/sends/0/to/1/address", "/sends/1/to/0/address"])
    );
}

#[test]
fn a_choice_in_a_row_reads_its_own_payload() {
    let data = json!({"deliveries": [
        {"mode": "skip"},
        {"mode": "notify", "value": {"kind": "phone"}},
        {"mode": "notify", "value": {"kind": "email"}},
        {"mode": "several", "value": {"to": [{"kind": "phone"}, {"kind": "email"}]}},
    ]});
    assert_eq!(
        failures(&Digest::schema().unwrap(), data),
        missing(&[
            "/deliveries/2/value/address",
            "/deliveries/3/value/to/1/address",
        ])
    );
}

#[test]
fn an_unknown_value_in_one_row_leaves_the_others_decided() {
    let schema = Send::schema().unwrap();
    let later = [ValuePath::from_pointer("/to/0/kind").unwrap()];
    let check = |second: &str| {
        let data = json!({"to": [{"kind": null}, {"kind": second}]});
        schema.validate_partial(AuthoredValue::from_data(data).unwrap(), &later)
    };
    let report = check("email").unwrap_err();
    let paths: Vec<_> = report
        .errors()
        .map(|error| error.path().to_string())
        .collect();
    assert_eq!(paths, ["/to/1/address"]);

    let mut waiting: Vec<_> = check("phone")
        .unwrap()
        .iter()
        .map(|check| check.path().to_string())
        .collect();
    waiting.sort_unstable();
    assert_eq!(waiting, ["/to/0/address", "/to/0/kind"]);
}

#[rstest]
#[case::list(
    Send::schema(),
    "/root/fields/0/input/item/input/fields/1",
    "/to/*/kind"
)]
#[case::list_in_a_list(
    Batch::schema(),
    "/root/fields/1/input/item/input/fields/0/input/item/input/fields/1",
    "/sends/*/to/*/kind"
)]
#[case::choice(
    Digest::schema(),
    "/root/fields/0/input/item/input/variants/1/payload/input/fields/1",
    "/deliveries/*/value/kind"
)]
fn the_form_marks_the_row_of_the_field(
    #[case] schema: Result<ValidSchema, ValidationReport>,
    #[case] field: &str,
    #[case] path: &str,
) {
    let schema = schema.unwrap();
    let form = serde_json::to_value(schema.form().unwrap()).unwrap();
    let condition = json!({"when": {"op": "eq", "path": path, "value": "email"}});
    let field = form.pointer(field).unwrap();
    assert_eq!(field["key"], "address");
    assert_eq!(field["visible"], condition);
    assert_eq!(field["required"], condition);

    let stored = serde_json::to_string(&schema).unwrap();
    assert_eq!(
        serde_json::from_str::<ValidSchema>(&stored).unwrap(),
        schema
    );
}

fn is_set(pointer: &str) -> Rule {
    Rule::predicate(Predicate::Set(ValuePath::from_pointer(pointer).unwrap())).unwrap()
}

fn rows() -> ListField {
    Property::list(field_key!("to")).item(
        Property::object(field_key!("recipient"))
            .property(Property::string(field_key!("kind")))
            .property(Property::string(field_key!("address"))),
    )
}

#[rstest]
#[case::a_field_beside_the_list(
    Schema::builder().property(rows()).property(
        Property::string(field_key!("note")).required_when(is_set("/to/*/kind"))
    ),
    "/note"
)]
#[case::the_list_itself(
    Schema::builder().property(rows().required_when(is_set("/to/*/kind"))),
    "/to"
)]
#[case::another_list(
    Schema::builder().property(rows()).property(
        Property::list(field_key!("cc")).item(
            Property::object(field_key!("copy")).property(
                Property::string(field_key!("address")).required_when(is_set("/to/*/kind")),
            ),
        )
    ),
    "/cc/*/address"
)]
#[case::a_rule_of_the_whole_form(
    Schema::builder().property(rows()).root_rule(is_set("/to/*/kind")),
    ""
)]
#[case::an_option_source(
    Schema::builder().property(rows()).property(
        Property::select(field_key!("template"))
            .loader("templates")
            .depends_on(FieldPath::parse("to.kind").unwrap()),
    ),
    "/template"
)]
fn a_reader_outside_the_list_has_no_row(#[case] schema: SchemaBuilder, #[case] place: &str) {
    let report = schema.build().unwrap_err();
    let found: Vec<_> = report
        .errors()
        .map(|error| (error.code(), error.path().to_string()))
        .collect();
    assert_eq!(found, [("rule.outside_row", place.to_owned())]);
}

#[test]
fn a_rule_of_the_item_reads_that_item() {
    let schema = Schema::builder()
        .property(
            Property::list(field_key!("to")).item(
                Property::object(field_key!("recipient"))
                    .property(Property::string(field_key!("kind")))
                    .with_rule(is_set("/to/*/kind")),
            ),
        )
        .build()
        .unwrap();
    let places: Vec<_> = failures(
        &schema,
        json!({"to": [{"kind": "email"}, {}, {"kind": "phone"}, {}]}),
    )
    .into_iter()
    .map(|(_, place)| place)
    .collect();
    assert_eq!(places, ["/to/1/kind", "/to/3/kind"]);
}

#[test]
fn a_condition_below_a_list_of_modes_is_checked() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("account")))
        .property(Property::list(field_key!("steps")).item(
            Property::mode(field_key!("step")).variant(
                "send",
                "Send",
                Property::object(field_key!("payload")).property(
                    Property::string(field_key!("sender")).required_when(is_set("/account")),
                ),
            ),
        ))
        .build()
        .unwrap();
    let steps = json!([{"mode": "send", "value": {}}]);
    assert_eq!(
        failures(&schema, json!({"account": "ops", "steps": steps})),
        missing(&["/steps/0/value/sender"])
    );
    assert!(failures(&schema, json!({ "steps": steps })).is_empty());
}
