//! `within(..)`: a record says when the fields of a struct inside it apply. The
//! struct is declared without the record, so it cannot say that itself.

use nebula_schema::{
    AuthoredValue, HasSchema, Patch, Schema, SecretInput, ValidationReport, schema_of,
};
use pretty_assertions::assert_eq;
use rstest::rstest;
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::{Zeroize, ZeroizeOnDrop};

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct Token(String);

impl SecretInput for Token {}

/// Options that several requests share.
#[derive(Schema)]
#[serde(rename_all = "camelCase")]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Options {
    #[property(input(default = 1.0))]
    temperature: Option<f64>,
    reasoning_effort: Option<String>,
    cached: Option<bool>,
    #[property(
        display(visible_when(is_true(field(cached)))),
        input(required_when(is_true(field(cached))))
    )]
    cache_key: Option<String>,
    #[property(input(secret))]
    token: Option<Token>,
}

#[derive(Schema)]
#[schema(condition(thinks, eq(field(model), "deep")))]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Request {
    model: String,
    #[property(within(
        temperature(display(visible_when(not(condition(thinks))))),
        reasoning_effort(
            display(visible_when(condition(thinks))),
            input(required_when(condition(thinks)))
        ),
        cache_key(
            display(visible_when(condition(thinks))),
            input(required_when(condition(thinks)))
        ),
        token(input(required_when(ne(field(model), "local"))))
    ))]
    options: Option<Options>,
}

/// The same request one level deeper and in a list.
#[derive(Schema)]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Batch {
    model: String,
    first: Request,
    others: Vec<Request>,
}

/// Every message of the list reads the format of the whole.
#[derive(Schema)]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Campaign {
    format: String,
    #[property(within(subject(
        display(visible_when(eq(field(format), "email"))),
        input(required_when(eq(field(format), "email")))
    )))]
    messages: Vec<Message>,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Message {
    text: String,
    subject: Option<String>,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Update {
    format: String,
    #[property(within(subject(input(required_when(eq(field(format), "email"))))))]
    message: Patch<Message>,
}

#[derive(Schema)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
#[expect(dead_code, reason = "only the derived schema is inspected")]
enum Delivery {
    Now,
    Later {
        format: String,
        #[property(within(subject(input(required_when(eq(field(format), "email"))))))]
        message: Message,
    },
}

/// Path and code of every violation, sorted.
fn violations<T: HasSchema>(data: Value) -> Vec<String> {
    let values = AuthoredValue::from_data(data).unwrap();
    let mut found: Vec<_> = schema_of::<T>()
        .unwrap()
        .validate(values)
        .err()
        .iter()
        .flat_map(ValidationReport::errors)
        .map(|error| format!("{} {}", error.path(), error.code()))
        .collect();
    found.sort();
    found
}

/// The field at `path` in the form of `T`; the rows of a list are not named.
fn field<T: HasSchema>(path: &[&str]) -> Value {
    let form = schema_of::<T>().unwrap().form().unwrap();
    let mut place = serde_json::to_value(form).unwrap()["root"].clone();
    for key in path {
        let fields = place
            .pointer("/input/item/input/fields")
            .or_else(|| place.pointer("/input/fields"))
            .unwrap_or_else(|| &place["fields"]);
        place = fields
            .as_array()
            .unwrap()
            .iter()
            .find(|field| field["key"] == *key)
            .unwrap()
            .clone();
    }
    place
}

#[rstest]
#[case::does_not_apply(json!({"model": "local", "options": {}}), &[])]
#[case::applies(
    json!({"model": "deep", "options": {}}),
    &["/options/reasoningEffort required", "/options/token required"]
)]
#[case::only_the_outer_one_holds(
    json!({"model": "local", "options": {"cached": true}}),
    &[]
)]
#[case::only_the_inner_one_is_missing(
    json!({"model": "deep", "options": {"cached": false, "reasoningEffort": "high"}}),
    &["/options/token required"]
)]
#[case::both_hold(
    json!({"model": "deep", "options": {"cached": true, "reasoningEffort": "high"}}),
    &["/options/cacheKey required", "/options/token required"]
)]
#[case::the_whole_struct_is_left_out(json!({"model": "deep"}), &[])]
fn a_field_of_the_struct_follows_the_record(#[case] data: Value, #[case] expected: &[&str]) {
    assert_eq!(violations::<Request>(data), expected);
}

#[test]
fn a_moved_record_takes_the_conditions_along() {
    let options = json!({"model": "deep", "options": {}});
    assert_eq!(
        violations::<Batch>(json!({
            "model": "local",
            "first": options,
            "others": [{"model": "local", "options": {}}, options],
        })),
        [
            "/first/options/reasoningEffort required",
            "/first/options/token required",
            "/others/1/options/reasoningEffort required",
            "/others/1/options/token required",
        ]
    );
}

#[test]
fn every_row_reads_the_record_around_the_list() {
    let messages = json!([{"text": "a"}, {"text": "b", "subject": "B"}]);
    assert_eq!(
        violations::<Campaign>(json!({"format": "email", "messages": messages})),
        ["/messages/0/subject required"]
    );
    assert!(violations::<Campaign>(json!({"format": "sms", "messages": messages})).is_empty());
}

#[test]
fn a_change_and_a_variant_read_their_record() {
    let update = json!({"mode": "set", "value": {"text": "a"}});
    assert_eq!(
        violations::<Update>(json!({"format": "email", "message": update})),
        ["/message/value/subject required"]
    );
    assert!(violations::<Update>(json!({"format": "sms", "message": update})).is_empty());
    assert!(violations::<Update>(json!({"format": "email"})).is_empty());

    #[derive(Schema)]
    #[expect(dead_code, reason = "only the derived schema is inspected")]
    struct Order {
        delivery: Delivery,
    }
    let later = |format| {
        json!({"delivery": {
            "mode": "later",
            "value": {"format": format, "message": {"text": "a"}},
        }})
    };
    assert_eq!(
        violations::<Order>(later("email")),
        ["/delivery/value/message/subject required"]
    );
    assert!(violations::<Order>(later("sms")).is_empty());
}

#[test]
fn the_form_has_the_conditions_of_both() {
    let thinks = json!({"op": "eq", "path": "/model", "value": "deep"});
    let both = json!({"when": {
        "op": "all",
        "conditions": [{"op": "is_true", "path": "/options/cached"}, thinks],
    }});
    let cache_key = field::<Request>(&["options", "cacheKey"]);
    assert_eq!(cache_key["visible"], both);
    assert_eq!(cache_key["required"], both);

    let temperature = field::<Request>(&["options", "temperature"]);
    assert_eq!(
        temperature["visible"],
        json!({"when": {"op": "not", "condition": thinks}})
    );
    assert_eq!(temperature["required"], "never");
    assert_eq!(temperature["default"], 1.0);

    let token = field::<Request>(&["options", "token"]);
    assert_eq!(token["visible"], "always");
    assert_eq!(token["required"]["when"]["path"], "/model");

    let subject = field::<Campaign>(&["messages", "subject"]);
    assert_eq!(subject["visible"]["when"]["path"], "/format");
}

/// A struct is one type with one schema, whoever puts conditions on its fields.
#[test]
fn the_struct_itself_stays_as_it_is() {
    assert_eq!(field::<Message>(&["subject"])["visible"], "always");
    assert!(violations::<Message>(json!({"text": "a"})).is_empty());
}
