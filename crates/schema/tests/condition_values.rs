//! A condition may compare a field only with a value that the field can hold.

use nebula_schema::{ModeField, Property, Schema, ValidationReport, field_key};
use nebula_validator::{Predicate, Rule};
use serde_json::{Value, json};

fn when(predicate: Predicate) -> Rule {
    Rule::predicate(predicate).expect("a small condition")
}

fn eq(path: &str, value: Value) -> Rule {
    when(Predicate::eq(path, value).expect("a valid pointer"))
}

/// Build a schema in which `address` shows while `condition` holds.
fn shown_when(controls: impl IntoIterator<Item = Property>, condition: Rule) -> Vec<String> {
    let schema = controls
        .into_iter()
        .fold(Schema::builder(), nebula_schema::SchemaBuilder::property)
        .property(Property::string(field_key!("address")).visible_when(condition))
        .build();
    schema
        .err()
        .map(|report| codes(&report))
        .unwrap_or_default()
}

fn codes(report: &ValidationReport) -> Vec<String> {
    report
        .errors()
        .map(|error| format!("{} {}", error.code(), error.path()))
        .collect()
}

fn kind() -> nebula_schema::SelectField {
    Property::select(field_key!("kind"))
        .option("email", "Email")
        .option("phone", "Phone")
}

const REFUSED: [&str; 1] = ["rule.impossible_value /address"];

#[test]
fn an_option_that_does_not_exist_is_refused() {
    assert_eq!(
        shown_when([kind().into()], eq("/kind", json!("emial"))),
        REFUSED
    );
    let one_of = Predicate::In(
        nebula_validator::foundation::FieldPath::parse("/kind").expect("a valid pointer"),
        vec![json!("phone"), json!("sms")],
    );
    assert_eq!(shown_when([kind().into()], when(one_of)), REFUSED);

    assert!(shown_when([kind().into()], eq("/kind", json!("email"))).is_empty());
    assert!(shown_when([kind().into()], eq("/kind", Value::Null)).is_empty());
}

#[test]
fn a_field_that_takes_its_own_value_may_be_compared_with_any() {
    let open = kind().allow_custom();
    assert!(shown_when([open.into()], eq("/kind", json!("sms"))).is_empty());
    let loaded = Property::select(field_key!("kind")).loader("demo.kinds");
    assert!(shown_when([loaded.into()], eq("/kind", json!("sms"))).is_empty());
}

#[test]
fn a_value_of_another_type_is_refused() {
    let flag = || Property::boolean(field_key!("flag")).into();
    let count = || Property::integer(field_key!("count")).into();
    let name = || Property::string(field_key!("name")).into();
    assert_eq!(shown_when([flag()], eq("/flag", json!("true"))), REFUSED);
    assert_eq!(shown_when([count()], eq("/count", json!("3"))), REFUSED);
    assert_eq!(shown_when([name()], eq("/name", json!(3))), REFUSED);

    assert!(shown_when([flag()], eq("/flag", json!(true))).is_empty());
    assert!(shown_when([count()], eq("/count", json!(3))).is_empty());
    assert!(shown_when([name()], eq("/name", json!("3"))).is_empty());
}

#[test]
fn items_of_a_list_are_compared_one_by_one() {
    let contains = |value| {
        when(Predicate::Contains(
            nebula_validator::foundation::FieldPath::parse("/kind").expect("a valid pointer"),
            value,
        ))
    };
    let several = || kind().multiple().into();
    assert_eq!(shown_when([several()], contains(json!("sms"))), REFUSED);
    assert_eq!(
        shown_when([several()], eq("/kind", json!("email"))),
        REFUSED
    );

    assert!(shown_when([several()], contains(json!("email"))).is_empty());
    assert!(shown_when([several()], eq("/kind", json!(["email"]))).is_empty());

    let list = || Property::list(field_key!("kind")).item(kind()).into();
    assert_eq!(shown_when([list()], contains(json!("sms"))), REFUSED);
    assert!(shown_when([list()], contains(json!("phone"))).is_empty());
}

#[test]
fn a_condition_follows_objects_and_modes() {
    let object = || Property::object(field_key!("to")).property(kind()).into();
    assert_eq!(
        shown_when([object()], eq("/to/kind", json!("sms"))),
        REFUSED
    );
    assert!(shown_when([object()], eq("/to/kind", json!("phone"))).is_empty());

    let auth = || -> Property {
        let mode: ModeField = Property::mode(field_key!("auth"))
            .variant_empty("none", "None")
            .variant(
                "account",
                "Account",
                Property::object(field_key!("account")).property(kind()),
            );
        mode.into()
    };
    assert_eq!(
        shown_when([auth()], eq("/auth/mode", json!("token"))),
        REFUSED
    );
    assert_eq!(
        shown_when([auth()], eq("/auth/value/kind", json!("sms"))),
        REFUSED
    );
    assert!(shown_when([auth()], eq("/auth/mode", json!("account"))).is_empty());
    assert!(shown_when([auth()], eq("/auth/value/kind", json!("email"))).is_empty());
}

#[test]
fn requiredness_and_root_rules_are_checked_too() {
    let required = Schema::builder()
        .property(kind())
        .property(Property::string(field_key!("address")).required_when(eq("/kind", json!("sms"))))
        .build()
        .expect_err("`sms` is not an option");
    assert_eq!(codes(&required), REFUSED);

    let nested = Rule::any([
        eq("/kind", json!("email")),
        Rule::not(eq("/kind", json!("sms"))).expect("a small rule"),
    ])
    .expect("a small rule");
    let root = Schema::builder()
        .property(kind())
        .root_rule(nested)
        .build()
        .expect_err("`sms` is not an option");
    assert_eq!(codes(&root), ["rule.impossible_value "]);
}

#[test]
fn two_options_with_one_value_are_refused() {
    let report = Schema::builder()
        .property(kind().option("email", "Work email"))
        .build()
        .expect_err("two options are `email`");
    assert_eq!(codes(&report), ["option.duplicate /kind"]);
}
