use pretty_assertions::assert_eq;
use proptest::prelude::*;
use rstest::rstest;
use serde_json::{Value, json};

use super::{SerdeTagging, ValidSchema, WithheldReason};
use crate::{AuthoredValue, Property, Schema, ValuePath, field_key};

fn withheld(schema: &ValidSchema, data: Value) -> (Value, Vec<(String, WithheldReason)>) {
    let disclosed = schema.disclose(data);
    let withheld = disclosed
        .withheld
        .into_iter()
        .map(|withheld| (withheld.path.to_string(), withheld.reason))
        .collect();
    (disclosed.data, withheld)
}

fn secret(path: &str) -> (String, WithheldReason) {
    (path.to_owned(), WithheldReason::Secret)
}

fn undeclared(path: &str) -> (String, WithheldReason) {
    (path.to_owned(), WithheldReason::Undeclared)
}

/// Every kind of container, with a secret in each.
fn connection() -> ValidSchema {
    Schema::builder()
        .property(
            Property::string(field_key!("host"))
                .read_alias("address")
                .expect("a valid alias"),
        )
        .property(Property::number(field_key!("port")).default(json!(5432)))
        .property(Property::json(field_key!("extra")))
        .property(Property::object(field_key!("labels")))
        .property(Property::secret(field_key!("password")))
        .property(
            Property::object(field_key!("proxy"))
                .property(Property::string(field_key!("url")))
                .property(Property::secret(field_key!("token"))),
        )
        .property(
            Property::list(field_key!("headers")).item(
                Property::object(field_key!("header"))
                    .property(Property::string(field_key!("name")))
                    .property(Property::secret(field_key!("value"))),
            ),
        )
        .property(
            Property::mode(field_key!("auth"))
                .variant(
                    "basic",
                    "Basic",
                    Property::object(field_key!("basic"))
                        .property(Property::string(field_key!("user")))
                        .property(Property::secret(field_key!("password"))),
                )
                .variant_empty("none", "None")
                .default_variant("basic"),
        )
        .build()
        .expect("a valid schema")
}

#[test]
fn a_document_the_schema_describes_is_shown_whole_and_without_defaults() {
    let stored = json!({
        "proxy": { "url": "http://proxy" },
        "host": "{{ not an expression }}",
        "headers": [{ "name": "a" }, { "name": "b" }],
        "extra": { "any": ["thing", { "password": "is data here" }] },
        "auth": { "mode": "none" },
    });

    assert_eq!(withheld(&connection(), stored.clone()), (stored, vec![]));
}

#[test]
fn a_secret_is_left_out_at_every_depth() {
    let stored = json!({
        "host": "db",
        "password": "s3cret",
        "proxy": { "url": "http://proxy", "token": "s3cret" },
        "headers": [{ "name": "a", "value": "s3cret" }, { "name": "b" }],
        "auth": { "mode": "basic", "value": { "user": "me", "password": "s3cret" } },
    });

    let (shown, left_out) = withheld(&connection(), stored);

    assert_eq!(
        shown,
        json!({
            "host": "db",
            "proxy": { "url": "http://proxy" },
            "headers": [{ "name": "a" }, { "name": "b" }],
            "auth": { "mode": "basic", "value": { "user": "me" } },
        })
    );
    let mut left_out = left_out;
    left_out.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        left_out,
        [
            secret("/auth/value/password"),
            secret("/headers/0/value"),
            secret("/password"),
            secret("/proxy/token"),
        ]
    );
}

/// The value may be the secret itself, from the time the field was plain text.
#[rstest]
#[case::text_where_an_object_belongs("proxy", json!("s3cret"))]
#[case::a_list_where_an_object_belongs("proxy", json!(["s3cret"]))]
#[case::text_where_a_list_belongs("headers", json!("s3cret"))]
#[case::text_where_a_mode_belongs("auth", json!("s3cret"))]
fn a_misshapen_container_with_a_secret_is_left_out(#[case] key: &str, #[case] value: Value) {
    let (shown, left_out) = withheld(&connection(), json!({ "host": "db", key: value }));

    assert_eq!(shown, json!({ "host": "db" }));
    assert_eq!(left_out, [secret(&format!("/{key}"))]);
}

#[rstest]
#[case::at_the_top(json!({ "api_key": "s3cret" }), json!({}), "/api_key")]
#[case::in_an_object(json!({ "proxy": { "user": "s3cret" } }), json!({ "proxy": {} }), "/proxy/user")]
#[case::in_a_list_item(json!({ "headers": [{ "old": "s3cret" }] }), json!({ "headers": [{}] }), "/headers/0/old")]
#[case::in_an_object_that_declares_nothing(
    json!({ "labels": { "old": "s3cret" } }),
    json!({ "labels": {} }),
    "/labels/old"
)]
#[case::beside_a_payload(
    json!({ "auth": { "mode": "none", "old": "s3cret" } }),
    json!({ "auth": { "mode": "none" } }),
    "/auth/old"
)]
#[case::of_a_variant_that_is_gone(
    json!({ "auth": { "mode": "digest", "value": "s3cret" } }),
    json!({ "auth": { "mode": "digest" } }),
    "/auth/value"
)]
#[case::of_a_variant_that_takes_nothing(
    json!({ "auth": { "mode": "none", "value": "s3cret" } }),
    json!({ "auth": { "mode": "none" } }),
    "/auth/value"
)]
#[case::a_selector_that_is_no_text(
    json!({ "auth": { "mode": ["s3cret"] } }),
    json!({ "auth": {} }),
    "/auth/mode"
)]
#[case::an_object_where_text_belongs(json!({ "host": { "token": "s3cret" } }), json!({}), "/host")]
fn data_no_field_describes_is_left_out(
    #[case] stored: Value,
    #[case] expected: Value,
    #[case] path: &str,
) {
    assert_eq!(
        withheld(&connection(), stored),
        (expected, vec![undeclared(path)])
    );
}

#[test]
fn a_document_that_no_longer_fits_is_shown_as_it_is() {
    let stored =
        json!({ "host": 7, "port": "5432", "password": null, "auth": { "mode": "digest" } });

    assert_eq!(withheld(&connection(), stored.clone()), (stored, vec![]));
}

#[test]
fn a_payload_without_a_selector_belongs_to_the_default_variant() {
    let stored = json!({ "auth": { "value": { "user": "me", "password": "s3cret" } } });

    assert_eq!(
        withheld(&connection(), stored),
        (
            json!({ "auth": { "value": { "user": "me" } } }),
            vec![secret("/auth/value/password")]
        )
    );
}

#[test]
fn an_alias_is_shown_under_the_key_of_today() {
    let schema = connection();

    assert_eq!(
        withheld(&schema, json!({ "address": "old" })),
        (json!({ "host": "old" }), vec![])
    );
    assert_eq!(
        withheld(&schema, json!({ "address": "old", "host": "new" })),
        (json!({ "host": "new" }), vec![])
    );
}

#[test]
fn an_item_left_out_keeps_the_places_of_the_others() {
    let schema = Schema::builder()
        .property(Property::list(field_key!("rows")).item(
            Property::object(field_key!("row")).property(Property::string(field_key!("name"))),
        ))
        .build()
        .expect("a valid schema");

    assert_eq!(
        withheld(
            &schema,
            json!({ "rows": [{ "name": "a" }, ["old"], { "name": "c" }] })
        ),
        (
            json!({ "rows": [{ "name": "a" }, null, { "name": "c" }] }),
            vec![undeclared("/rows/1")]
        )
    );
}

fn delivery(tagging: SerdeTagging) -> ValidSchema {
    ValidSchema::union(
        Property::mode(field_key!("delivery"))
            .variant(
                "http",
                "HTTP",
                Property::object(field_key!("http"))
                    .property(Property::string(field_key!("url")))
                    .property(Property::secret(field_key!("token"))),
            )
            .variant_empty("off", "Off"),
        tagging,
    )
    .expect("a valid union")
}

#[test]
fn a_union_is_shown_in_the_layout_it_was_stored_in() {
    let external = delivery(SerdeTagging::External);
    let adjacent = delivery(SerdeTagging::Adjacent {
        tag: "kind".to_owned(),
        content: "with".to_owned(),
    });
    let payload = json!({ "url": "http://a", "token": "s3cret" });

    assert_eq!(
        withheld(&external, json!({ "http": payload })),
        (
            json!({ "http": { "url": "http://a" } }),
            vec![secret("/http/token")]
        )
    );
    assert_eq!(
        withheld(&adjacent, json!({ "kind": "http", "with": payload })),
        (
            json!({ "kind": "http", "with": { "url": "http://a" } }),
            vec![secret("/with/token")]
        )
    );
    assert_eq!(withheld(&external, json!("off")), (json!("off"), vec![]));
    assert_eq!(
        withheld(&adjacent, json!({ "kind": "off" })),
        (json!({ "kind": "off" }), vec![])
    );
}

#[test]
fn a_union_leaves_out_what_no_variant_describes() {
    let external = delivery(SerdeTagging::External);
    let adjacent = delivery(SerdeTagging::Adjacent {
        tag: "kind".to_owned(),
        content: "with".to_owned(),
    });

    assert_eq!(
        withheld(&external, json!({ "mail": { "password": "s3cret" } })),
        (json!({}), vec![undeclared("/mail")])
    );
    assert_eq!(
        withheld(&external, json!("s3cret")),
        (Value::Null, vec![undeclared("")])
    );
    assert_eq!(
        withheld(&adjacent, json!({ "with": "s3cret" })),
        (json!({}), vec![undeclared("/with")])
    );
    assert_eq!(
        withheld(&adjacent, json!(["s3cret"])),
        (Value::Null, vec![undeclared("")])
    );
}

#[test]
fn a_root_of_another_shape_is_left_out_when_it_may_hold_a_secret() {
    assert_eq!(
        withheld(&connection(), json!("s3cret")),
        (Value::Null, vec![secret("")])
    );
    assert_eq!(
        withheld(&ValidSchema::empty(), json!(["s3cret"])),
        (Value::Null, vec![undeclared("")])
    );
}

/// `first_undeclared_path` calls every key of such a schema undeclared, but a
/// writer skips that check for it: a kind that takes any JSON describes nothing,
/// and so nothing in its config is known to be out of place. Leaving all of it
/// out would make the resource impossible to edit.
#[test]
fn a_schema_that_takes_anything_shows_everything() {
    for anything in [
        json!({ "token": ["not described", { "so": "not protected" }] }),
        json!("text"),
        Value::Null,
    ] {
        assert_eq!(
            withheld(&ValidSchema::any(), anything.clone()),
            (anything, vec![])
        );
    }
}

#[test]
fn debug_prints_no_data() {
    let disclosed = connection().disclose(json!({ "host": "db.internal", "password": "s3cret" }));

    let printed = format!("{disclosed:?}");

    assert!(printed.contains("/password"), "{printed}");
    assert!(!printed.contains("db.internal"), "{printed}");
    assert!(!printed.contains("s3cret"), "{printed}");
}

/// Documents over the keys of [`connection`], in any arrangement. No null: a
/// projection drops one where a secret belongs, and it protects nothing.
fn documents() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        any::<bool>().prop_map(Value::from),
        any::<i32>().prop_map(Value::from),
        prop_oneof![Just("basic"), Just("none"), Just("gone"), Just("text")].prop_map(Value::from),
    ];
    let key = prop::sample::select(vec![
        "host", "address", "port", "extra", "password", "proxy", "url", "token", "headers", "name",
        "value", "auth", "mode", "user", "old", "labels",
    ]);
    let key = key.prop_map(str::to_owned).boxed();
    let entries = key.clone();
    let value = leaf.prop_recursive(3, 32, 6, move |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..3).prop_map(Value::from),
            prop::collection::btree_map(entries.clone(), inner, 0..6)
                .prop_map(|entries| Value::Object(entries.into_iter().collect())),
        ]
    });
    prop::collection::btree_map(key, value, 0..8)
        .prop_map(|entries| Value::Object(entries.into_iter().collect()))
}

fn without_nulls(value: Value) -> Value {
    match value {
        Value::Array(items) => items
            .into_iter()
            .filter(|item| !item.is_null())
            .map(without_nulls)
            .collect(),
        Value::Object(entries) => Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| (key, without_nulls(value)))
                .collect(),
        ),
        value => value,
    }
}

/// Documents that [`connection`] accepts, some with secrets.
fn accepted() -> impl Strategy<Value = Value> {
    let text = || "[a-z]{0,6}".prop_map(Value::from);
    let optional = |value: BoxedStrategy<Value>| prop::option::of(value);
    let object = |entries: Vec<(&'static str, Option<Value>)>| -> Value {
        entries
            .into_iter()
            .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value)))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    let pair = move |left: &'static str, right: &'static str| {
        (optional(text().boxed()), optional(text().boxed()))
            .prop_map(move |(first, second)| object(vec![(left, first), (right, second)]))
            .boxed()
    };
    let auth = prop_oneof![
        Just(json!({ "mode": "none" })),
        pair("user", "password").prop_map(|basic| json!({ "mode": "basic", "value": basic })),
    ];
    (
        optional(text().boxed()),
        optional((1..=65_535).prop_map(Value::from).boxed()),
        optional(documents().boxed()),
        optional(text().boxed()),
        optional(pair("url", "token")),
        optional(
            prop::collection::vec(pair("name", "value"), 0..3)
                .prop_map(Value::from)
                .boxed(),
        ),
        optional(auth.boxed()),
    )
        .prop_map(move |(host, port, extra, password, proxy, headers, auth)| {
            object(vec![
                ("host", host),
                ("port", port),
                ("extra", extra),
                ("password", password),
                ("proxy", proxy),
                ("headers", headers),
                ("auth", auth),
            ])
        })
}

/// Take out the value at each path.
fn without(mut data: Value, paths: &[ValuePath]) -> Value {
    for path in paths {
        let (parent, key) = path.as_str().rsplit_once('/').expect("no path is the root");
        data.pointer_mut(parent)
            .and_then(Value::as_object_mut)
            .and_then(|entries| entries.remove(key))
            .expect("the path leads to a value");
    }
    data
}

proptest! {
    /// Whoever stored a config gets it back, but for its secrets.
    #[test]
    fn what_a_writer_accepts_is_shown_whole_but_for_its_secrets(stored in accepted()) {
        let schema = connection();
        let values = AuthoredValue::from_data(stored.clone()).expect("a small document");
        prop_assert_eq!(schema.first_undeclared_path(&values), None);
        prop_assert!(schema.validate(values).is_ok(), "{stored}");

        let shown = schema.disclose(stored.clone());

        prop_assert!(
            shown.withheld.iter().all(|withheld| withheld.reason == WithheldReason::Secret),
            "{:?}", shown.withheld
        );
        let paths: Vec<_> = shown.withheld.into_iter().map(|withheld| withheld.path).collect();
        prop_assert_eq!(shown.data, without(stored, &paths));
    }

    /// A writer refuses a config for its first undeclared key, so an editor must
    /// not be shown that key as if it could be sent back.
    #[test]
    fn a_key_the_writer_refuses_is_not_shown(stored in documents()) {
        let schema = connection();
        let values = AuthoredValue::from_data(stored.clone()).expect("a small document");
        let Some(refused) = schema.first_undeclared_path(&values) else {
            return Ok(());
        };

        let withheld = schema.disclose(stored).withheld;

        prop_assert!(
            withheld.iter().any(|withheld| refused.starts_with(&withheld.path)),
            "{refused} is shown, only {withheld:?} is not"
        );
    }

    /// The other two walks over a document agree that nothing is left to hide.
    #[test]
    fn what_is_shown_holds_no_secret_and_no_undeclared_key(stored in documents()) {
        let schema = connection();
        let shown = schema.disclose(stored);
        let again = schema.disclose(shown.data.clone());

        prop_assert_eq!(&again.data, &shown.data);
        prop_assert!(again.withheld.is_empty(), "{:?}", again.withheld);

        let shown = without_nulls(shown.data);
        let values = AuthoredValue::from_data(shown.clone()).expect("a small document");
        prop_assert_eq!(schema.first_undeclared_path(&values), None);
        prop_assert_eq!(schema.project(&values).expect("an object"), shown);
    }
}
