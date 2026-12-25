use serde_json::{Value, json};

use super::{Declared, SerdeTagging, ValidSchema};
use crate::{AuthoredValue, Expression, Property, ResolvedValue, Schema, ValueTree, field_key};

fn assert_data_only(value: &AuthoredValue) {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            ValueTree::Literal(_) => {},
            ValueTree::Object(properties) => pending.extend(properties.values()),
            ValueTree::List(items) => pending.extend(items),
            ValueTree::Expression(_) | ValueTree::Secret(_) | ValueTree::Use(_) => {
                panic!("wire data must not acquire expression, secret or component syntax")
            },
        }
    }
}

fn union(tagging: SerdeTagging) -> ValidSchema {
    ValidSchema::union(
        Property::mode(field_key!("auth"))
            .variant("data", "Data", Property::object(field_key!("payload")))
            .variant_empty("none", "None"),
        tagging,
    )
    .unwrap()
}

#[test]
fn wire_ingress_preserves_arbitrary_data_without_authored_interpretation() {
    let data = json!({
        "": "{{ $data.source }}",
        "a/b~": {"$expr": "$data.source"},
        "\u{e9}": [{"kind": "expression", "value": "$data.source"}],
    });
    for schema in [ValidSchema::empty(), ValidSchema::any()] {
        let values = schema.values_from_wire(data.clone()).unwrap();
        assert_data_only(&values);
        assert_eq!(values.to_json(), data);
        assert_eq!(schema.raw_values_to_wire(values.to_json()), data);
    }
    for data in [
        Value::Null,
        json!(7),
        json!("{{ $data.x }}"),
        json!([1, {"": 2}]),
    ] {
        let values = ValidSchema::any().values_from_wire(data.clone()).unwrap();
        assert_data_only(&values);
        assert_eq!(values.to_json(), data);
    }
}

#[test]
fn union_data_and_unit_wire_roundtrip_for_both_taggings() {
    let payload = json!({"": "{{ $data.x }}", "$expr": "$data.y", "a/b~": [1, 2]});
    for (schema, data_wire, unit_wire) in [
        (
            union(SerdeTagging::External),
            json!({"data": payload}),
            json!("none"),
        ),
        (
            union(SerdeTagging::Adjacent {
                tag: "type".into(),
                content: "body".into(),
            }),
            json!({"type": "data", "body": payload}),
            json!({"type": "none"}),
        ),
    ] {
        for wire in [data_wire, unit_wire] {
            let values = schema.values_from_wire(wire.clone()).unwrap();
            assert_data_only(&values);
            assert_eq!(schema.raw_values_to_wire(values.to_json()), wire);
        }
    }
}

#[test]
fn malformed_union_reverse_mapping_does_not_discard_data() {
    let schema = union(SerdeTagging::External);
    for data in [
        json!({"auth": {"mode": "missing", "value": {"": 1}}}),
        json!({"auth": {"mode": "none", "value": null}}),
        json!({"auth": {"mode": "data"}}),
        json!({"auth": {"mode": "data", "value": {}, "extra": true}}),
        json!({"auth": {"mode": {"unexpected": 1}}}),
    ] {
        assert_eq!(schema.raw_values_to_wire(data.clone()), data);
    }
}

#[test]
fn undeclared_paths_preserve_empty_and_escaped_keys_across_stages() {
    let schema = Schema::builder()
        .property(Property::object(field_key!("nested")))
        .build()
        .unwrap();
    for key in ["", "/", "~", "a/b~", "\u{e9}"] {
        let data = json!({"nested": {key: 1}});
        let expected = crate::ValuePath::root().push("nested").push(key);
        let authored = AuthoredValue::from_data(data.clone()).unwrap();
        let resolved = ResolvedValue::from_data(data).unwrap();
        assert_eq!(
            schema.first_undeclared_path(&authored),
            Some(expected.clone())
        );
        assert_eq!(schema.first_undeclared_path(&resolved), Some(expected));
    }
    let empty_key = AuthoredValue::from_data(json!({"": null})).unwrap();
    assert_eq!(
        ValidSchema::empty()
            .first_undeclared_path(&empty_key)
            .unwrap()
            .as_str(),
        "/"
    );
}

#[test]
fn an_open_object_takes_any_key_and_a_declared_one_does_not() {
    let row = || Property::object(field_key!("row"));
    let schema = Schema::builder()
        .property(Property::list(field_key!("rows")).item(row()))
        .property(
            Property::list(field_key!("keys"))
                .item(row().property(Property::string(field_key!("field")))),
        )
        .build()
        .unwrap();
    let first = |data| {
        let values = AuthoredValue::from_data(data).unwrap();
        schema
            .first_undeclared_path_outside_open_objects(&values)
            .map(|path| path.as_str().to_owned())
    };
    assert_eq!(
        first(json!({"rows": [{"a": {"b": 1}}], "keys": [{"field": "a"}]})),
        None
    );
    assert_eq!(
        first(json!({"rows": [{"a": 1}], "keys": [{"other": "a"}]})).as_deref(),
        Some("/keys/0/other")
    );
    assert_eq!(first(json!({"row": []})).as_deref(), Some("/row"));

    let any_key = AuthoredValue::from_data(json!({"a": 1})).unwrap();
    assert_eq!(
        ValidSchema::empty()
            .first_undeclared_path_outside_open_objects(&any_key)
            .unwrap()
            .as_str(),
        "/a"
    );
}

#[test]
fn undeclared_paths_walk_list_payloads_and_reject_extra_mode_keys() {
    let schema = Schema::builder()
        .property(Property::list(field_key!("rows")).item(Property::object(field_key!("row"))))
        .build()
        .unwrap();
    let values = AuthoredValue::from_data(json!({"rows": [{"a/b~": true}]})).unwrap();
    assert_eq!(
        schema.first_undeclared_path(&values).unwrap().as_str(),
        "/rows/0/a~1b~0"
    );

    let schema = union(SerdeTagging::External);
    let values = schema
        .values_from_wire(json!({"data": {"": true}}))
        .unwrap();
    assert_eq!(
        schema.first_undeclared_path(&values).unwrap().as_str(),
        "/auth/value/"
    );
    let values = AuthoredValue::from_data(json!({"auth": {"mode": "none", "extra": 1}})).unwrap();
    assert_eq!(
        schema.first_undeclared_path(&values).unwrap().as_str(),
        "/auth/extra"
    );
}

#[test]
fn projection_folds_aliases_and_omits_secrets_without_mutating_input() {
    let schema = Schema::builder()
        .property(
            Property::object(field_key!("settings"))
                .read_alias("legacy_settings")
                .unwrap()
                .property(
                    Property::string(field_key!("id"))
                        .read_alias("legacy_id")
                        .unwrap()
                        .emit_as("public_id")
                        .unwrap(),
                )
                .property(
                    Property::secret(field_key!("token"))
                        .read_alias("legacy_token")
                        .unwrap(),
                ),
        )
        .build()
        .unwrap();
    let values = AuthoredValue::from_data(json!({"legacy_settings": {
        "id": "canonical", "legacy_id": "losing",
        "token": "protected", "legacy_token": "also protected",
        "public_id": "spoofed", "": true, "a/b~": 3
    }}))
    .unwrap();
    let before = values.clone();
    assert_eq!(
        schema.project(&values).unwrap(),
        json!({"settings": {
            "public_id": "canonical", "": true, "a/b~": 3
        }})
    );
    assert_eq!(values, before);
}

#[test]
fn projection_reserves_absent_outputs_and_preserves_expression_envelopes() {
    let schema = Schema::builder()
        .property(
            Property::string(field_key!("id"))
                .emit_as("public_id")
                .unwrap(),
        )
        .build()
        .unwrap();
    let values = AuthoredValue::from_data(json!({"public_id": "spoofed", "a/b~": 1})).unwrap();
    assert_eq!(schema.project(&values).unwrap(), json!({"a/b~": 1}));

    let mut values = AuthoredValue::object();
    values
        .insert("id", AuthoredValue::Expression(Expression::new("$data.id")))
        .unwrap();
    assert_eq!(
        schema.project(&values).unwrap(),
        json!({"public_id": {"$expr": "$data.id"}})
    );
}

#[test]
fn malformed_mode_selectors_do_not_leak_payload_or_select_defaults() {
    let schema = Schema::builder()
        .property(
            Property::mode(field_key!("auth"))
                .variant(
                    "known",
                    "Known",
                    Property::object(field_key!("payload"))
                        .property(Property::string(field_key!("id")))
                        .property(Property::secret(field_key!("token"))),
                )
                .default_variant("known"),
        )
        .build()
        .unwrap();
    let values = AuthoredValue::from_data(json!({"auth": {
        "mode": {"token": "must not escape"}, "value": {"id": "not selected", "token": "protected"}
    }}))
    .unwrap();
    assert_eq!(schema.project(&values).unwrap(), json!({"auth": {}}));
    let values = AuthoredValue::from_data(
        json!({"auth": {"value": {"id": "selected", "token": "protected"}}}),
    )
    .unwrap();
    assert_eq!(
        schema.project(&values).unwrap(),
        json!({"auth": {"value": {"id": "selected"}}})
    );
}

#[test]
fn public_projection_checks_raw_depth_before_the_recursive_walk() {
    let schema = ValidSchema::any();
    let mut data = Value::Null;
    for _ in 0..crate::value::MAX_VALUE_DEPTH {
        data = json!([data]);
    }
    let values = AuthoredValue::from_data(data.clone()).unwrap();
    assert_eq!(schema.project(&values).unwrap(), data);
    let over_depth = AuthoredValue::List(vec![values]);
    assert_eq!(
        schema.project(&over_depth).unwrap_err().code(),
        "recursion_limit"
    );
    let scalar = AuthoredValue::from_data(json!(1)).unwrap();
    assert_eq!(
        ValidSchema::empty().project(&scalar).unwrap_err().code(),
        "type_mismatch"
    );
}

#[test]
fn a_place_is_cut_where_the_schema_does_not_declare_it() {
    let row = Property::object(field_key!("row"))
        .property(Property::string(field_key!("kind")))
        .property(Property::json(field_key!("body")));
    let schema = Schema::builder()
        .property(Property::list(field_key!("rows")).item(row))
        .property(
            Property::string(field_key!("name"))
                .read_alias(field_key!("title"))
                .unwrap(),
        )
        .property(
            Property::mode(field_key!("auth"))
                .variant(
                    "basic",
                    "Basic",
                    Property::object(field_key!("basic"))
                        .property(Property::string(field_key!("user"))),
                )
                .variant_empty("none", "None"),
        )
        .build()
        .unwrap();
    for (place, declared) in [
        ("", ""),
        ("/rows/12/kind", "/rows/12/kind"),
        ("/rows/12/canary", "/rows/12"),
        ("/rows/canary/kind", "/rows"),
        ("/rows/0/body/canary", "/rows/0/body"),
        ("/title", "/title"),
        ("/name/canary", "/name"),
        ("/auth/mode", "/auth/mode"),
        ("/auth/value/user", "/auth/value/user"),
        ("/auth/canary", "/auth"),
        ("/canary/kind", ""),
    ] {
        let place = crate::ValuePath::from_pointer(place).unwrap();
        assert_eq!(schema.declared_part(&place).as_str(), declared, "{place}");
    }
}

#[test]
fn a_pattern_names_the_places_of_every_row_and_variant() {
    let row = Property::object(field_key!("row"))
        .property(Property::string(field_key!("kind")))
        .property(Property::secret(field_key!("token")))
        .property(Property::json(field_key!("body")));
    let schema = Schema::builder()
        .property(Property::list(field_key!("rows")).item(row))
        .property(
            Property::string(field_key!("name"))
                .read_alias(field_key!("title"))
                .unwrap(),
        )
        .property(Property::notice(field_key!("hint")))
        .property(
            Property::mode(field_key!("auth"))
                .variant(
                    "basic",
                    "Basic",
                    Property::object(field_key!("basic"))
                        .property(Property::string(field_key!("user")))
                        .property(Property::string(field_key!("key"))),
                )
                .variant(
                    "bearer",
                    "Bearer",
                    Property::object(field_key!("bearer"))
                        .property(Property::secret(field_key!("key"))),
                )
                .variant_empty("none", "None"),
        )
        .property(Property::select(field_key!("channels")).multiple())
        .property(Property::select(field_key!("format")))
        .property(Property::file(field_key!("attachments")).multiple())
        .build()
        .unwrap();
    for (pattern, declared) in [
        ("", Declared::No),
        ("/rows", Declared::Data),
        ("/rows/*", Declared::Data),
        ("/rows/*/kind", Declared::Data),
        ("/rows/*/token", Declared::Secret),
        ("/rows/*/token/part", Declared::No),
        ("/rows/*/body/any/thing", Declared::Data),
        ("/rows/*/other", Declared::No),
        ("/rows/0/kind", Declared::No),
        ("/rows/kind", Declared::No),
        ("/name", Declared::Data),
        ("/name/*", Declared::No),
        ("/title", Declared::No),
        ("/hint", Declared::No),
        ("/auth/mode", Declared::Data),
        ("/auth/mode/basic", Declared::No),
        ("/auth/value", Declared::Data),
        ("/auth/value/user", Declared::Data),
        ("/auth/value/key", Declared::Secret),
        ("/auth/user", Declared::No),
        ("/channels", Declared::Data),
        ("/channels/*", Declared::Data),
        ("/channels/*/x", Declared::No),
        ("/channels/x", Declared::No),
        ("/format/*", Declared::No),
        ("/attachments/*", Declared::Data),
        ("/attachments/*/name", Declared::No),
    ] {
        let place = crate::ValuePath::from_pointer(pattern).unwrap();
        assert_eq!(schema.declares(&place), declared, "{pattern}");
    }

    let any = ValidSchema::any();
    let place = crate::ValuePath::from_pointer("/a/*/b").unwrap();
    assert_eq!(any.declares(&place), Declared::Data);
}

/// A record with a mode, a list and a field that has another name.
fn mail() -> ValidSchema {
    Schema::builder()
        .property(
            Property::object(field_key!("message"))
                .read_alias("msg")
                .unwrap()
                .property(
                    Property::string(field_key!("title"))
                        .read_alias("subject")
                        .unwrap(),
                ),
        )
        .property(
            Property::list(field_key!("to")).item(
                Property::mode(field_key!("recipient"))
                    .variant(
                        "person",
                        "Person",
                        Property::object(field_key!("person"))
                            .property(Property::string(field_key!("name")))
                            .property(Property::string(field_key!("key"))),
                    )
                    .variant(
                        "service",
                        "Service",
                        Property::object(field_key!("service"))
                            .property(Property::secret(field_key!("key"))),
                    )
                    .variant_empty("nobody", "Nobody")
                    .default_variant("person"),
            ),
        )
        .property(Property::select(field_key!("tags")).multiple())
        .property(Property::json(field_key!("extra")))
        .build()
        .unwrap()
}

#[test]
fn a_written_value_is_read_with_the_variant_that_it_chooses() {
    let schema = mail();
    let place = |pointer: &str| crate::ValuePath::from_pointer(pointer).unwrap();
    for (pattern, value, expected) in [
        (
            "/to",
            json!([{"mode": "person", "value": {"name": "A", "key": "k"}}]),
            None,
        ),
        ("/to", json!([{"value": {"key": "k"}}]), None),
        (
            "/to",
            json!([{"mode": "service", "value": {"key": "k"}}]),
            Some(("/to/*/value/key", Declared::Secret)),
        ),
        (
            "/to/*",
            json!({"mode": "service", "value": {"name": "A"}}),
            Some(("/to/*/value/name", Declared::No)),
        ),
        (
            "/to/*",
            json!({"mode": "nobody", "value": {}}),
            Some(("/to/*/value", Declared::No)),
        ),
        (
            "/to/*",
            json!({"kind": "person"}),
            Some(("/to/*/kind", Declared::No)),
        ),
        // The value does not say which variant it is for.
        ("/to/*/value", json!({"name": "A"}), None),
        (
            "/to/*/value/key",
            json!("k"),
            Some(("/to/*/value/key", Declared::Secret)),
        ),
        ("/to/*/mode", json!("person"), None),
        ("/tags", json!([{"id": 1}]), None),
        ("/extra/any", json!({"a b": [1]}), None),
        (
            "/message",
            json!({"subject": "Hi"}),
            Some(("/message/subject", Declared::No)),
        ),
        ("/other", json!(1), Some(("/other", Declared::No))),
    ] {
        let written = AuthoredValue::from_data(value.clone()).unwrap();
        let expected = expected.map(|(pointer, declared)| (place(pointer), declared));
        assert_eq!(
            schema.undeclared_in(&place(pattern), &written),
            expected,
            "{pattern} {value}"
        );
    }
}

#[test]
fn a_value_is_declared_by_the_variant_and_under_every_name() {
    let schema = mail();
    let values = AuthoredValue::from_data(json!({
        "msg": {"title": "Hi", "subject": "Older"},
        "to": [{"value": {"name": "A"}}, {"mode": "service", "value": {"name": "A"}}, {"mode": "nobody", "value": 1}],
        "extra": {"a": 1}
    }))
    .unwrap();
    let place = |pointer: &str| crate::ValuePath::from_pointer(pointer).unwrap();
    for (pointer, declared) in [
        ("/msg", false),
        ("/msg/title", true),
        ("/msg/subject", true),
        ("/to/0", true),
        ("/to/0/mode", true),
        ("/to/0/other", false),
        ("/to/0/value/name", true),
        ("/to/1/mode", true),
        ("/to/1/value", false),
        ("/to/2/value", false),
        ("/extra/a", true),
        ("/other", false),
    ] {
        assert_eq!(
            schema.declares_value_at(&values, &place(pointer)),
            declared,
            "{pointer}"
        );
    }
    for (pointer, beside) in [
        ("/message", Some("/msg")),
        ("/msg", None),
        ("/msg/title", Some("/msg/subject")),
        ("/msg/subject", None),
        ("/message/title", None),
        ("/to", None),
        ("", None),
    ] {
        let beside = beside.map(place);
        assert_eq!(
            schema.alias_beside(&values, &place(pointer)),
            beside,
            "{pointer}"
        );
    }
}
