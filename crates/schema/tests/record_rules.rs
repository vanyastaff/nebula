//! Rules between the fields of a record: what the derive accepts, what the
//! server checks and what the form says about it.

use nebula_schema::{
    AuthoredValue, FieldKey, HasSchema, Property, Rule, Schema, SecretInput, ValidSchema,
    ValidationError, ValuePath, field_key,
};
use nebula_validator::{Relation, RelationKind, TextFormat, foundation::FieldPath as DataPath};
use rstest::rstest;
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::{Zeroize, ZeroizeOnDrop};

#[derive(Schema)]
#[schema(
    at_least_one(subject, body),
    exactly_one(file, url, message = "Give a file or a link"),
    condition(internal, eq(field(kind), "internal")),
    rule(
        any(not(condition(internal)), empty(field(url))),
        message = "An internal message has no link"
    )
)]
#[expect(dead_code, reason = "only the schema is read")]
struct Message {
    kind: String,
    subject: Option<String>,
    #[serde(rename = "text")]
    body: Option<String>,
    file: Option<String>,
    url: Option<String>,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Nested {
    mail: Option<Message>,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Rows {
    mails: Vec<Message>,
}

#[derive(Schema)]
#[serde(rename_all = "snake_case")]
#[expect(dead_code, reason = "only the schema is read")]
enum External {
    Newtype(Message),
    #[schema(at_most_one(user, group, message = "One receiver"))]
    Fields {
        user: Option<String>,
        group: Option<String>,
    },
}

#[derive(Schema)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
#[expect(dead_code, reason = "only the schema is read")]
enum Adjacent {
    Newtype(Message),
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct RowsOfModes {
    parts: Vec<Adjacent>,
}

#[derive(Schema)]
#[schema(
    at_least_one(user, token),
    rule(any(empty(field(user)), set(field(token))), message = "Add a token")
)]
#[expect(dead_code, reason = "only the schema is read")]
struct Login {
    user: Option<String>,
    #[property(input(secret))]
    token: Option<Token>,
    #[property(input(secret))]
    other: Option<Token>,
}

fn schema_of<T: HasSchema>() -> ValidSchema {
    T::schema().unwrap()
}

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct Token(String);

impl SecretInput for Token {}

/// Path, code and message of every violation, sorted.
fn violations<T: HasSchema>(value: Value) -> Vec<[String; 3]> {
    let schema = schema_of::<T>();
    let values = schema.values_from_wire(value).unwrap();
    let Err(report) = schema.validate(values) else {
        return Vec::new();
    };
    let mut found: Vec<_> = report
        .errors()
        .map(|error| {
            [
                error.path().to_string(),
                error.code().to_owned(),
                error.message().to_owned(),
            ]
        })
        .collect();
    found.sort();
    found
}

fn form_of<T: HasSchema>() -> Value {
    serde_json::to_value(schema_of::<T>().form().unwrap()).unwrap()
}

const NO_CONTENT: [&str; 2] = [
    "at_least_one",
    "at least one of the fields must have a value",
];
const ONE_SOURCE: [&str; 2] = ["exactly_one", "Give a file or a link"];

fn at(path: &str, [code, message]: [&str; 2]) -> [String; 3] {
    [path, code, message].map(str::to_owned)
}

#[rstest]
#[case::holds(json!({"kind": "a", "subject": "x", "file": "f"}), &[])]
#[case::nothing_given(json!({"kind": "a", "text": ""}), &[NO_CONTENT, ONE_SOURCE])]
#[case::two_sources(json!({"kind": "a", "text": "x", "file": "f", "url": "u"}), &[ONE_SOURCE])]
#[case::internal_link(
    json!({"kind": "internal", "text": "x", "url": "u"}),
    &[["any_failed", "An internal message has no link"]]
)]
fn a_record_checks_its_own_rules(#[case] value: Value, #[case] expected: &[[&str; 2]]) {
    let expected_at = |place: &str| -> Vec<_> {
        expected
            .iter()
            .map(|violation| at(place, *violation))
            .collect()
    };
    let good = json!({"kind": "a", "subject": "x", "file": "f"});

    assert_eq!(violations::<Message>(value.clone()), expected_at(""));
    assert_eq!(
        violations::<Nested>(json!({ "mail": value })),
        expected_at("/mail")
    );
    assert_eq!(
        violations::<Rows>(json!({"mails": [good, value]})),
        expected_at("/mails/1")
    );
    assert_eq!(
        violations::<RowsOfModes>(json!({"parts": [
            {"mode": "newtype", "value": good},
            {"mode": "newtype", "value": value},
        ]})),
        expected_at("/parts/1/value")
    );
}

#[test]
fn an_absent_record_breaks_no_rule() {
    assert_eq!(violations::<Nested>(json!({})), [[""; 3]; 0]);
}

#[test]
fn a_variant_keeps_the_rules_of_its_payload() {
    let payload = "/_nebula_union/value";
    assert_eq!(
        violations::<External>(json!({"newtype": {"kind": "a", "subject": "x"}})),
        [at(payload, ONE_SOURCE)]
    );
    assert_eq!(
        violations::<External>(json!({"fields": {"user": "a", "group": "b"}})),
        [at(payload, ["at_most_one", "One receiver"])]
    );
    assert_eq!(
        violations::<External>(json!({"fields": {"group": "b"}})),
        [[""; 3]; 0]
    );
}

#[test]
fn a_rule_about_a_secret_says_what_is_wrong() {
    const MISSING: [&str; 2] = ["any_failed", "Add a token"];
    let check = |value: Value| violations::<Login>(value);
    assert_eq!(check(json!({"token": "s3cret"})), [[""; 3]; 0]);
    assert_eq!(check(json!({"user": "a", "token": "s3cret"})), [[""; 3]; 0]);
    assert_eq!(check(json!({"user": "a", "other": "x"})), [at("", MISSING)]);
    assert_eq!(check(json!({"other": "x"})), [at("", NO_CONTENT)]);
}

#[test]
fn a_computed_field_leaves_open_only_what_it_can_change() {
    let schema = schema_of::<Message>();
    let url = [ValuePath::from_pointer("/url").unwrap()];
    let check =
        |value: Value| schema.validate_partial(AuthoredValue::from_data(value).unwrap(), &url);
    let waiting = check(json!({"kind": "a", "subject": "x", "url": null})).unwrap();
    assert!(!waiting.is_empty());
    let report = check(json!({"kind": "a", "url": null})).unwrap_err();
    let codes: Vec<_> = report.errors().map(ValidationError::code).collect();
    assert_eq!(codes, ["at_least_one"]);
}

/// The rules a form carries, for fields under `prefix`.
fn rules_at(prefix: &str) -> Value {
    let path = |key: &str| format!("{prefix}/{key}");
    json!([
        {"condition": {"op": "at_least_one", "paths": [path("subject"), path("text")]}},
        {
            "condition": {"op": "exactly_one", "paths": [path("file"), path("url")]},
            "message": "Give a file or a link"
        },
        {
            "condition": {"op": "any", "conditions": [
                {"op": "not", "condition": {"op": "eq", "path": path("kind"), "value": "internal"}},
                {"op": "empty", "path": path("url")}
            ]},
            "message": "An internal message has no link"
        }
    ])
}

#[test]
fn the_form_says_what_must_hold() {
    let form = form_of::<Message>();
    assert_eq!(form["rules"], rules_at(""));
    assert_eq!(form.get("server_rules"), None);

    let nested = &form_of::<Nested>()["root"]["fields"][0];
    assert_eq!(nested["rules"], rules_at("/mail"));
    assert_eq!(nested.get("server_rules"), None);

    let row = &form_of::<Rows>()["root"]["fields"][0]["input"]["item"];
    assert_eq!(row["rules"], rules_at("/mails/*"));

    let form = form_of::<RowsOfModes>();
    let part = &form["root"]["fields"][0]["input"]["item"]["input"]["variants"][0]["payload"];
    assert_eq!(part["rules"], rules_at("/parts/*/value"));

    let form = form_of::<External>();
    let variants = &form["root"]["variants"];
    assert_eq!(variants[0]["payload"]["rules"], rules_at("/newtype"));
    assert_eq!(
        variants[1]["payload"]["rules"],
        json!([{
            "condition": {"op": "at_most_one", "paths": ["/fields/user", "/fields/group"]},
            "message": "One receiver"
        }])
    );
    assert_eq!(
        form_of::<Adjacent>()["root"]["variants"][0]["payload"]["rules"],
        rules_at("/value")
    );
}

#[test]
fn the_stored_schema_keeps_the_rules() {
    for schema in [
        schema_of::<Message>(),
        schema_of::<Nested>(),
        schema_of::<Rows>(),
        schema_of::<External>(),
        schema_of::<RowsOfModes>(),
    ] {
        let stored = serde_json::to_value(&schema).unwrap();
        let read: ValidSchema = serde_json::from_value(stored).unwrap();
        assert_eq!(read, schema);
        assert_eq!(read.form().unwrap(), schema.form().unwrap());
    }
}

#[test]
fn a_group_with_a_field_that_is_always_there_is_a_mistake() {
    #[derive(Schema)]
    #[schema(at_least_one(name, nick))]
    #[expect(dead_code, reason = "only the schema is read")]
    struct Person {
        name: String,
        nick: Option<String>,
    }
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the schema is read")]
    struct Team {
        people: Vec<Person>,
    }
    for report in [Person::schema().unwrap_err(), Team::schema().unwrap_err()] {
        let error = report.errors().next().unwrap();
        assert_eq!(error.code(), "rule.always_filled");
        assert_eq!(
            error.message(),
            "`/name` always has a value, so `at_least_one` has nothing to decide; make the field \
             optional or leave it out"
        );
    }
}

#[derive(Schema)]
#[schema(
    before(start, end, message = "The end comes after the start"),
    ordered(least, most),
    before(from_price, to_price)
)]
#[expect(dead_code, reason = "only the schema is read")]
struct Offer {
    #[property(validate(format = date_time))]
    start: Option<String>,
    #[property(validate(format = date_time))]
    end: Option<String>,
    least: Option<i64>,
    most: Option<f64>,
    #[property(validate(format = int64))]
    from_price: Option<String>,
    #[property(validate(format = decimal))]
    to_price: Option<String>,
    #[property(input(secret))]
    token: Option<Token>,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Offers {
    offers: Vec<Offer>,
}

#[rstest]
#[case::nothing(json!({}), &[])]
#[case::an_open_end(json!({"start": "2026-12-24T10:00:00Z"}), &[])]
#[case::in_order(
    json!({
        "start": "2026-12-24T10:00:00+03:00", "end": "2026-12-24T09:00:00Z",
        "least": 2, "most": 2.0, "from_price": "9", "to_price": "10.5"
    }),
    &[]
)]
#[case::backwards(
    json!({"start": "2026-12-24T10:00:00Z", "end": "2026-12-24T11:00:00+03:00"}),
    &[["before", "The end comes after the start"]]
)]
#[case::equal(
    json!({"least": 3, "most": 2.5, "from_price": "10", "to_price": "10.0"}),
    &[
        ["before", "each value must come before the next one"],
        ["ordered", "no value can come after the next one"]
    ]
)]
fn two_values_go_in_order(#[case] value: Value, #[case] expected: &[[&str; 2]]) {
    let expected: Vec<_> = expected
        .iter()
        .map(|violation| at("/offers/0", *violation))
        .collect();
    let mut with_secret = value.clone();
    with_secret["token"] = json!("s3cret");
    for offer in [value, with_secret] {
        assert_eq!(violations::<Offers>(json!({"offers": [offer]})), expected);
    }
}

#[test]
fn the_form_names_the_order() {
    let form = form_of::<Offers>();
    let rules = &form["root"]["fields"][0]["input"]["item"]["rules"];
    assert_eq!(
        rules[0],
        json!({
            "condition": {"op": "before", "paths": ["/offers/*/start", "/offers/*/end"]},
            "message": "The end comes after the start"
        })
    );
    assert_eq!(
        rules[1],
        json!({"condition": {"op": "ordered", "paths": ["/offers/*/least", "/offers/*/most"]}})
    );
}

#[test]
fn an_order_needs_two_values_that_have_one() {
    let text = |key: &str, format: Option<TextFormat>| -> Property {
        let field = Property::string(FieldKey::new(key).unwrap());
        match format {
            Some(format) => field.with_rule(Rule::format(format)).into(),
            None => field.into(),
        }
    };
    let codes = |start: Property, end: Property| -> Vec<String> {
        let fields = ["start", "end"].map(DataPath::single);
        let before = Relation::new(RelationKind::Before, fields).unwrap();
        let schema = Schema::builder()
            .property(start)
            .property(end)
            .root_rule(Rule::relation(before).unwrap())
            .build();
        match schema {
            Ok(_) => Vec::new(),
            Err(report) => report
                .errors()
                .map(|error| error.code().to_owned())
                .collect(),
        }
    };
    for (start, end, comparable) in [
        (None, None, false),
        (Some(TextFormat::Date), None, false),
        (Some(TextFormat::Date), Some(TextFormat::Time), false),
        (Some(TextFormat::Uuid), Some(TextFormat::Uuid), false),
        (Some(TextFormat::Date), Some(TextFormat::Date), true),
        (Some(TextFormat::Int64), Some(TextFormat::Decimal), true),
    ] {
        let found = codes(text("start", start), text("end", end));
        let expected: &[&str] = if comparable { &[] } else { &["rule.no_order"] };
        assert_eq!(found, expected, "{start:?} and {end:?}");
    }
    assert_eq!(
        codes(
            Property::number(field_key!("start")).into(),
            text("end", Some(TextFormat::Decimal)),
        ),
        ["rule.no_order"]
    );
    assert_eq!(
        codes(
            Property::boolean(field_key!("start")).into(),
            Property::boolean(field_key!("end")).into(),
        ),
        ["rule.no_order"]
    );
}

#[test]
fn a_rule_between_fields_never_compares_a_secret() {
    #[derive(Schema)]
    #[schema(rule(ne(field(token), "x"), message = "Not x"))]
    #[expect(dead_code, reason = "only the schema is read")]
    struct Guess {
        #[property(input(secret))]
        token: Option<Token>,
    }
    #[derive(Schema)]
    #[schema(ordered(old, new))]
    #[expect(dead_code, reason = "only the schema is read")]
    struct Rotation {
        #[property(input(secret))]
        old: Option<Token>,
        #[property(input(secret))]
        new: Option<Token>,
    }
    for report in [
        Guess::schema().unwrap_err(),
        Rotation::schema().unwrap_err(),
    ] {
        for error in report.errors() {
            assert_eq!(error.code(), "secret.predicate_on_value");
        }
    }
}
