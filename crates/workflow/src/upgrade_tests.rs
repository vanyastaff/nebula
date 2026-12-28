use nebula_schema::{Property, Schema, field_key};
use pretty_assertions::assert_eq;
use rstest::rstest;
use serde_json::json;

use super::*;

fn path(pointer: &str) -> ValuePath {
    ValuePath::from_pointer(pointer).unwrap()
}

fn step(wire: Value) -> ParameterStep {
    let step: ParameterStep = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(&step).unwrap(), wire);
    assert_eq!(step.check(), Ok(()), "{wire}");
    step
}

fn moved(from: &str, to: &str) -> Value {
    json!({"op": "move", "from": from, "to": to})
}

fn kept(path: &str, reason: &str) -> Value {
    json!({"op": "keep", "path": path, "reason": reason})
}

/// Apply the steps for a form that takes any data.
fn upgrade(before: Value, steps: Value) -> (Value, Value) {
    upgrade_for(&ValidSchema::any(), before, steps)
}

/// Apply the steps to parameters written with `{"=": "text"}` where an
/// expression stands, and answer in the same way.
///
/// What holds after every upgrade is checked here: the record is one that can be
/// stored and read again, no source is lost, changed or invented, and every
/// place that is told has a value.
fn upgrade_for(form: &ValidSchema, before: Value, steps: Value) -> (Value, Value) {
    fn sources(value: &mut Value, here: &ValuePath, found: &mut Vec<ValueSource>) {
        match value {
            Value::Object(fields) => {
                if let Some(text) = fields.get("=").and_then(Value::as_str) {
                    found.push(ValueSource::Expression {
                        path: here.clone(),
                        text: text.to_owned(),
                    });
                    *value = Value::Null;
                    return;
                }
                for (key, value) in fields {
                    sources(value, &here.push(key), found);
                }
            },
            Value::Array(rows) => {
                for (row, value) in rows.iter_mut().enumerate() {
                    sources(value, &here.push(row.to_string()), found);
                }
            },
            _ => {},
        }
    }
    fn texts(parameters: &NodeParameters) -> Vec<String> {
        let mut texts: Vec<_> = parameters
            .sources()
            .iter()
            .map(|source| source.program().unwrap().source().to_owned())
            .collect();
        texts.sort();
        texts
    }

    let mut data = before;
    let mut found = Vec::new();
    sources(&mut data, &ValuePath::root(), &mut found);
    let before = NodeParameters::new(data.as_object().unwrap().clone(), found).unwrap();
    let steps: Vec<_> = steps
        .as_array()
        .unwrap()
        .iter()
        .cloned()
        .map(step)
        .collect();
    let removes = steps
        .iter()
        .any(|step| matches!(step, ParameterStep::Remove { .. }));

    let UpgradedParameters {
        parameters,
        mut changes,
    } = before.clone().upgrade(&steps, form).unwrap();

    let (data, sources) = parameters.clone().into_parts();
    assert_eq!(NodeParameters::new(data, sources).as_ref(), Ok(&parameters));
    let text = serde_json::to_string(&parameters).unwrap();
    assert_eq!(
        serde_json::from_str::<NodeParameters>(&text).unwrap(),
        parameters
    );
    if !removes {
        assert_eq!(texts(&parameters), texts(&before));
    }
    let after = Value::Object(parameters.data().clone());
    for place in changes.iter_mut().filter_map(place_now) {
        assert!(after.pointer(place.as_str()).is_some(), "{place} is empty");
    }

    let mut data = Value::Object(parameters.data().clone());
    for source in parameters.sources() {
        let text = source.program().unwrap().source().to_owned();
        *data.pointer_mut(source.path().as_str()).unwrap() = json!({"=": text});
    }
    (data, serde_json::to_value(changes).unwrap())
}

#[test]
fn the_fields_of_an_older_version_go_where_the_newer_one_reads_them() {
    let (data, changes) = upgrade(
        json!({
            "subject": {"=": "'Order ' + $input.id"},
            "format": "markdown",
            "preview": true,
            "recipients": [{"email": {"=": "$input.email"}, "name": "Anna"}, {"email": "ops@example.com"}]
        }),
        json!([
            {"op": "move", "from": "/subject", "to": "/message/title"},
            {"op": "replace_value", "path": "/format", "values": [{"from": "markdown", "to": "md"}]},
            {"op": "move", "from": "/recipients/*/email", "to": "/recipients/*/address"},
            {"op": "set_missing", "path": "/priority", "value": "normal"},
            {"op": "remove", "path": "/preview"}
        ]),
    );
    assert_eq!(
        data,
        json!({
            "message": {"title": {"=": "'Order ' + $input.id"}},
            "format": "md",
            "priority": "normal",
            "recipients": [{"address": {"=": "$input.email"}, "name": "Anna"}, {"address": "ops@example.com"}]
        })
    );
    assert_eq!(
        changes,
        json!([
            {"op": "move", "from": "/subject", "to": "/message/title"},
            {"op": "replace_value", "path": "/format"},
            {"op": "move", "from": "/recipients/0/email", "to": "/recipients/0/address"},
            {"op": "move", "from": "/recipients/1/email", "to": "/recipients/1/address"},
            {"op": "set_missing", "path": "/priority"},
            {"op": "remove", "path": "/preview"}
        ])
    );
}

#[rstest]
#[case::a_source_below_moves_along(
    json!({"a": {"x": {"=": "1"}, "y": [{"=": "2"}]}}), ("/a", "/b"),
    json!({"b": {"x": {"=": "1"}, "y": [{"=": "2"}]}}), json!([moved("/a", "/b")])
)]
#[case::a_null_is_a_value(json!({"a": null}), ("/a", "/b"), json!({"b": null}), json!([moved("/a", "/b")]))]
#[case::a_missing_field(json!({"c": 1}), ("/a", "/b"), json!({"c": 1}), json!([]))]
#[case::another_field_with_the_same_beginning(
    json!({"user": 1, "username": 2}), ("/user", "/account"),
    json!({"account": 1, "username": 2}), json!([moved("/user", "/account")])
)]
#[case::the_group_stays(json!({"a": {"x": 1}}), ("/a/x", "/x"), json!({"a": {}, "x": 1}), json!([moved("/a/x", "/x")]))]
#[case::into_a_group_that_is_there(
    json!({"a": 1, "g": {"y": 2}}), ("/a", "/g/x"),
    json!({"g": {"x": 1, "y": 2}}), json!([moved("/a", "/g/x")])
)]
#[case::into_groups_that_are_not(
    json!({"a": 1}), ("/a", "/g/h/x"), json!({"g": {"h": {"x": 1}}}), json!([moved("/a", "/g/h/x")])
)]
#[case::rows_in_rows(
    json!({"a": [{"b": [{"c": 1}, {}]}, {"b": []}, {}, 7]}), ("/a/*/b/*/c", "/a/*/b/*/d"),
    json!({"a": [{"b": [{"d": 1}, {}]}, {"b": []}, {}, 7]}), json!([moved("/a/0/b/0/c", "/a/0/b/0/d")])
)]
#[case::out_of_a_group_of_the_row(
    json!({"a": [{"g": {"x": 1}}, {"g": {"x": {"=": "2"}}}]}), ("/a/*/g/x", "/a/*/x"),
    json!({"a": [{"g": {}, "x": 1}, {"g": {}, "x": {"=": "2"}}]}),
    json!([moved("/a/0/g/x", "/a/0/x"), moved("/a/1/g/x", "/a/1/x")])
)]
#[case::texts_become_records(
    json!({"to": ["a", {"=": "b"}]}), ("/to/*", "/to/*/address"),
    json!({"to": [{"address": "a"}, {"address": {"=": "b"}}]}),
    json!([moved("/to/0", "/to/0/address"), moved("/to/1", "/to/1/address")])
)]
#[case::records_become_texts(
    json!({"to": [{"address": "a"}, {"address": {"=": "b"}}, {"address": "c", "name": "C"}, "d"]}),
    ("/to/*/address", "/to/*"),
    json!({"to": ["a", {"=": "b"}, {"address": "c", "name": "C"}, "d"]}),
    json!([moved("/to/0/address", "/to/0"), moved("/to/1/address", "/to/1"), kept("/to/2/address", "taken")])
)]
#[case::a_group_with_one_field_opens(
    json!({"m": {"n": {"x": 1}}}), ("/m/n/x", "/m"), json!({"m": 1}), json!([moved("/m/n/x", "/m")])
)]
#[case::a_group_inside_with_more_does_not(
    json!({"m": {"n": {"x": 1, "y": 2}}}), ("/m/n/x", "/m"),
    json!({"m": {"n": {"x": 1, "y": 2}}}), json!([kept("/m/n/x", "taken")])
)]
#[case::the_place_has_a_value(json!({"a": 1, "b": 2}), ("/a", "/b"), json!({"a": 1, "b": 2}), json!([kept("/a", "taken")]))]
#[case::the_place_has_null(json!({"a": 1, "b": null}), ("/a", "/b"), json!({"a": 1, "b": null}), json!([kept("/a", "taken")]))]
#[case::the_place_has_a_source(
    json!({"a": 1, "b": {"=": "2"}}), ("/a", "/b"), json!({"a": 1, "b": {"=": "2"}}), json!([kept("/a", "taken")])
)]
#[case::text_where_a_group_should_be(
    json!({"a": 1, "g": "text"}), ("/a", "/g/x"), json!({"a": 1, "g": "text"}), json!([kept("/a", "not_a_group")])
)]
#[case::a_list_where_a_group_should_be(
    json!({"a": 1, "g": []}), ("/a", "/g/x"), json!({"a": 1, "g": []}), json!([kept("/a", "not_a_group")])
)]
#[case::a_computed_group_on_the_way(
    json!({"a": 1, "g": {"=": "2"}}), ("/a", "/g/x"), json!({"a": 1, "g": {"=": "2"}}), json!([kept("/a", "computed")])
)]
#[case::a_computed_value_above(
    json!({"g": {"=": "1"}}), ("/g/x", "/x"), json!({"g": {"=": "1"}}), json!([kept("/g", "computed")])
)]
#[case::a_computed_row(
    json!({"to": [{"email": "a"}, {"=": "1"}]}), ("/to/*/email", "/to/*/address"),
    json!({"to": [{"address": "a"}, {"=": "1"}]}),
    json!([kept("/to/1", "computed"), moved("/to/0/email", "/to/0/address")])
)]
fn a_move(
    #[case] before: Value,
    #[case] (from, to): (&str, &str),
    #[case] after: Value,
    #[case] changes: Value,
) {
    assert_eq!(upgrade(before, json!([moved(from, to)])), (after, changes));
}

#[test]
fn several_moves_change_two_fields_over_and_put_a_list_into_records() {
    let (data, changes) = upgrade(
        json!({"a": 1, "b": 2, "emails": ["x", "y"]}),
        json!([
            moved("/a", "/swap"),
            moved("/b", "/a"),
            moved("/swap", "/b"),
            moved("/emails", "/recipients"),
            moved("/recipients/*", "/recipients/*/address")
        ]),
    );
    assert_eq!(
        data,
        json!({"a": 2, "b": 1, "recipients": [{"address": "x"}, {"address": "y"}]})
    );
    // `/swap` was never there for the person.
    assert_eq!(
        changes,
        json!([
            moved("/a", "/b"),
            moved("/b", "/a"),
            moved("/emails", "/recipients"),
            moved("/emails/0", "/recipients/0/address"),
            moved("/emails/1", "/recipients/1/address")
        ])
    );
}

/// The person knows only the places that the node had.
#[rstest]
#[case::out_of_a_moved_group(
    json!([moved("/mail", "/swap"), moved("/swap/subject", "/title"), {"op": "remove", "path": "/swap"}]),
    json!({"title": "Hi", "to": "a"}),
    json!([{"op": "remove", "path": "/mail"}, moved("/mail/subject", "/title")])
)]
#[case::out_of_a_group_in_a_moved_group(
    json!([
        moved("/to", "/mail/to"),
        moved("/mail", "/message"),
        moved("/message/to", "/recipient"),
        {"op": "remove", "path": "/message/x"}
    ]),
    json!({"message": {"subject": "Hi"}, "recipient": "a"}),
    json!([moved("/to", "/recipient"), moved("/mail", "/message"), {"op": "remove", "path": "/mail/x"}])
)]
fn a_change_is_told_from_where_the_value_was(
    #[case] steps: Value,
    #[case] after: Value,
    #[case] changes: Value,
) {
    let before = json!({"mail": {"subject": "Hi", "x": 1}, "to": "a"});
    assert_eq!(upgrade(before, steps), (after, changes));
}

/// What was told of a value goes with it.
#[test]
fn every_told_place_is_the_one_after_all_steps() {
    let (data, changes) = upgrade(
        json!({"format": {"=": "1"}, "kind": "a", "old": {"x": 1}, "y": 2}),
        json!([
            {"op": "replace_value", "path": "/format", "values": [{"from": "markdown", "to": "md"}]},
            {"op": "replace_value", "path": "/kind", "values": [{"from": "a", "to": "b"}]},
            {"op": "set_missing", "path": "/old/z", "value": 3},
            moved("/y", "/old/y"),
            moved("/old", "/output"),
            moved("/format", "/output/format"),
            moved("/kind", "/output/kind")
        ]),
    );
    assert_eq!(
        data,
        json!({"output": {"x": 1, "z": 3, "y": 2, "format": {"=": "1"}, "kind": "b"}})
    );
    assert_eq!(
        changes,
        json!([
            kept("/output/format", "computed"),
            {"op": "replace_value", "path": "/output/kind"},
            {"op": "set_missing", "path": "/output/z"},
            moved("/y", "/output/y"),
            moved("/old", "/output"),
            moved("/format", "/output/format"),
            moved("/kind", "/output/kind")
        ])
    );
}

#[rstest]
#[case::a_text(json!({"f": "markdown"}), json!({"f": "md"}), json!([{"op": "replace_value", "path": "/f"}]))]
#[case::a_boolean(json!({"f": true}), json!({"f": "yes"}), json!([{"op": "replace_value", "path": "/f"}]))]
#[case::a_number(json!({"f": 1}), json!({"f": {"level": 1}}), json!([{"op": "replace_value", "path": "/f"}]))]
#[case::the_new_spelling_of_another_value(
    json!({"f": "md"}), json!({"f": "text"}), json!([{"op": "replace_value", "path": "/f"}])
)]
#[case::another_value(json!({"f": "html"}), json!({"f": "html"}), json!([]))]
#[case::another_number(json!({"f": 1.0}), json!({"f": 1.0}), json!([]))]
#[case::no_value(json!({"g": 1}), json!({"g": 1}), json!([]))]
#[case::a_group(json!({"f": {"x": "md"}}), json!({"f": {"x": "md"}}), json!([]))]
#[case::a_computed_value(json!({"f": {"=": "1"}}), json!({"f": {"=": "1"}}), json!([kept("/f", "computed")]))]
fn a_value_gets_its_new_spelling_once(
    #[case] before: Value,
    #[case] after: Value,
    #[case] changes: Value,
) {
    let step = json!({"op": "replace_value", "path": "/f", "values": [
        {"from": "markdown", "to": "md"},
        {"from": "md", "to": "text"},
        {"from": true, "to": "yes"},
        {"from": 1, "to": {"level": 1}}
    ]});
    assert_eq!(upgrade(before, json!([step])), (after, changes));
}

#[test]
fn every_choice_of_a_list_gets_its_new_spelling() {
    let (data, changes) = upgrade(
        json!({"tags": ["a", "b", {"=": "1"}, "a"]}),
        json!([{"op": "replace_value", "path": "/tags/*", "values": [{"from": "a", "to": "A"}]}]),
    );
    assert_eq!(data, json!({"tags": ["A", "b", {"=": "1"}, "A"]}));
    assert_eq!(
        changes,
        json!([
            {"op": "replace_value", "path": "/tags/0"},
            kept("/tags/2", "computed"),
            {"op": "replace_value", "path": "/tags/3"}
        ])
    );
}

#[rstest]
#[case::missing(json!({"g": {}}), json!({"g": {"x": [1]}}), json!([{"op": "set_missing", "path": "/g/x"}]))]
#[case::null(json!({"g": {"x": null}}), json!({"g": {"x": null}}), json!([]))]
#[case::a_value(json!({"g": {"x": 2}}), json!({"g": {"x": 2}}), json!([]))]
#[case::a_source(json!({"g": {"x": {"=": "2"}}}), json!({"g": {"x": {"=": "2"}}}), json!([]))]
#[case::no_group(json!({"h": 1}), json!({"h": 1}), json!([]))]
#[case::a_computed_group(json!({"g": {"=": "1"}}), json!({"g": {"=": "1"}}), json!([kept("/g", "computed")]))]
fn a_missing_value_is_written_into_a_group_that_is_there(
    #[case] before: Value,
    #[case] after: Value,
    #[case] changes: Value,
) {
    let step = json!({"op": "set_missing", "path": "/g/x", "value": [1]});
    assert_eq!(upgrade(before, json!([step])), (after, changes));
}

#[test]
fn a_missing_group_is_created_by_a_step_of_its_own_and_every_row_gets_a_value() {
    let (data, changes) = upgrade(
        json!({"rows": [{}, {"x": 1}]}),
        json!([
            {"op": "set_missing", "path": "/g", "value": {}},
            {"op": "set_missing", "path": "/g/x", "value": true},
            {"op": "set_missing", "path": "/rows/*/x", "value": 0}
        ]),
    );
    assert_eq!(
        data,
        json!({"g": {"x": true}, "rows": [{"x": 0}, {"x": 1}]})
    );
    assert_eq!(
        changes,
        json!([
            {"op": "set_missing", "path": "/g"},
            {"op": "set_missing", "path": "/g/x"},
            {"op": "set_missing", "path": "/rows/0/x"}
        ])
    );
}

#[rstest]
#[case::with_its_sources(
    json!({"a": {"x": {"=": "1"}}, "b": 1}), "/a", json!({"b": 1}), json!([{"op": "remove", "path": "/a"}])
)]
#[case::missing(json!({"b": 1}), "/a", json!({"b": 1}), json!([]))]
#[case::in_each_row(
    json!({"a": [{"x": 1, "y": 2}, {"y": 3}]}), "/a/*/x",
    json!({"a": [{"y": 2}, {"y": 3}]}), json!([{"op": "remove", "path": "/a/0/x"}])
)]
#[case::below_a_computed_value(
    json!({"a": {"=": "1"}}), "/a/x", json!({"a": {"=": "1"}}), json!([kept("/a", "computed")])
)]
#[case::the_last_one(json!({"a": 1}), "/a", json!({}), json!([{"op": "remove", "path": "/a"}]))]
fn a_removed_field(
    #[case] before: Value,
    #[case] path: &str,
    #[case] after: Value,
    #[case] changes: Value,
) {
    let step = json!({"op": "remove", "path": path});
    assert_eq!(upgrade(before, json!([step])), (after, changes));
}

/// The author moves one field out of a group and removes the group. Where the
/// move was not possible, the value would go with it.
#[rstest]
#[case::a_computed_group(
    json!({"mail": {"=": "1"}, "x": 1}), json!({"mail": {"=": "1"}, "x": 1}), json!([kept("/mail", "computed")])
)]
#[case::the_new_place_is_taken(
    json!({"mail": {"subject": "Hi"}, "message": {"title": "Ho"}}),
    json!({"mail": {"subject": "Hi"}, "message": {"title": "Ho"}}), json!([kept("/mail/subject", "taken")])
)]
#[case::nothing_in_the_way(
    json!({"mail": {"subject": "Hi", "x": {"=": "1"}}}), json!({"message": {"title": "Hi"}}),
    json!([moved("/mail/subject", "/message/title"), {"op": "remove", "path": "/mail"}])
)]
fn a_value_that_could_not_move_is_not_removed(
    #[case] before: Value,
    #[case] after: Value,
    #[case] changes: Value,
) {
    let steps =
        json!([moved("/mail/subject", "/message/title"), {"op": "remove", "path": "/mail"}]);
    assert_eq!(upgrade(before, steps), (after, changes));
}

#[test]
fn only_the_rows_without_an_obstacle_lose_a_removed_group() {
    let (data, changes) = upgrade(
        json!({"to": [{"person": {"name": "A"}}, {"person": {"=": "1"}}]}),
        json!([
            moved("/to/*/person/name", "/to/*/name"),
            {"op": "remove", "path": "/to/*/person"}
        ]),
    );
    assert_eq!(data, json!({"to": [{"name": "A"}, {"person": {"=": "1"}}]}));
    assert_eq!(
        changes,
        json!([
            kept("/to/1/person", "computed"),
            moved("/to/0/person/name", "/to/0/name"),
            {"op": "remove", "path": "/to/0/person"}
        ])
    );
}

/// A place that only the steps used is not told.
#[test]
fn what_was_done_in_a_removed_value_is_gone_with_it() {
    let (data, changes) = upgrade(
        json!({"a": 1, "b": 2, "old": {"x": "p"}, "z": 0}),
        json!([
            {"op": "replace_value", "path": "/old/x", "values": [{"from": "p", "to": "q"}]},
            moved("/a", "/old/a"),
            {"op": "remove", "path": "/old"},
            moved("/b", "/swap"),
            {"op": "remove", "path": "/swap"},
            {"op": "set_missing", "path": "/new", "value": 1},
            {"op": "remove", "path": "/new"}
        ]),
    );
    assert_eq!(data, json!({"z": 0}));
    assert_eq!(
        changes,
        json!([
            {"op": "remove", "path": "/a"},
            {"op": "remove", "path": "/old"},
            {"op": "remove", "path": "/b"}
        ])
    );
}

fn message_form() -> ValidSchema {
    let prio = field_key!("prio");
    Schema::builder()
        .property(
            Property::object(field_key!("message"))
                .read_alias(field_key!("msg"))
                .unwrap()
                .property(Property::string(field_key!("title")))
                .property(
                    Property::string(field_key!("priority"))
                        .read_alias(prio)
                        .unwrap(),
                ),
        )
        .property(
            Property::mode(field_key!("auth"))
                .variant(
                    "basic",
                    "Basic",
                    Property::object(field_key!("basic"))
                        .property(Property::string(field_key!("user")))
                        .property(Property::string(field_key!("realm"))),
                )
                .variant(
                    "bearer",
                    "Bearer",
                    Property::object(field_key!("bearer"))
                        .property(Property::string(field_key!("prefix"))),
                )
                .variant_empty("none", "None")
                .default_variant("bearer"),
        )
        .property(Property::json(field_key!("extra")))
        .build()
        .unwrap()
}

/// The form reads the key before the other names, so a value written there would
/// hide what the person filled in.
#[rstest]
#[case::a_default(
    json!({"message": {"prio": "high"}}),
    json!([{"op": "set_missing", "path": "/message/priority", "value": "normal"}]),
    json!({"message": {"prio": "high"}}), json!([])
)]
#[case::a_default_where_nothing_is(
    json!({"message": {"title": "Hi"}}),
    json!([{"op": "set_missing", "path": "/message/priority", "value": "normal"}]),
    json!({"message": {"title": "Hi", "priority": "normal"}}),
    json!([{"op": "set_missing", "path": "/message/priority"}])
)]
#[case::a_move(
    json!({"message": {"prio": "high"}, "urgency": "low"}),
    json!([moved("/urgency", "/message/priority")]),
    json!({"message": {"prio": "high"}, "urgency": "low"}), json!([kept("/urgency", "taken")])
)]
#[case::the_other_name_itself(
    json!({"message": {"prio": "high"}}),
    json!([moved("/message/prio", "/message/priority")]),
    json!({"message": {"priority": "high"}}), json!([moved("/message/prio", "/message/priority")])
)]
#[case::the_other_name_itself_after_a_default(
    json!({"message": {"prio": "high"}}),
    json!([
        {"op": "set_missing", "path": "/message/priority", "value": "normal"},
        moved("/message/prio", "/message/priority")
    ]),
    json!({"message": {"priority": "high"}}), json!([moved("/message/prio", "/message/priority")])
)]
#[case::a_default_before_its_group_moves(
    json!({"old": {"prio": "high"}}),
    json!([
        {"op": "set_missing", "path": "/old/priority", "value": "normal"},
        moved("/old", "/message")
    ]),
    json!({"message": {"prio": "high"}}), json!([moved("/old", "/message")])
)]
#[case::a_move_before_its_group_moves(
    json!({"old": {"prio": "high"}, "urgency": "low"}),
    json!([moved("/urgency", "/old/priority"), moved("/old", "/message")]),
    json!({"message": {"prio": "high", "priority": "low"}}),
    json!([
        moved("/urgency", "/message/priority"),
        moved("/old", "/message"),
        kept("/message/prio", "taken")
    ])
)]
#[case::a_new_spelling(
    json!({"message": {"prio": "p1"}}),
    json!([{
        "op": "replace_value", "path": "/message/priority", "values": [{"from": "p1", "to": "high"}]
    }]),
    json!({"message": {"prio": "high"}}),
    json!([{"op": "replace_value", "path": "/message/prio"}])
)]
#[case::a_default_in_a_group_under_another_name(
    json!({"msg": {"title": "Hi"}}),
    json!([{"op": "set_missing", "path": "/message/priority", "value": "normal"}]),
    json!({"msg": {"title": "Hi", "priority": "normal"}}),
    json!([{"op": "set_missing", "path": "/msg/priority"}])
)]
fn a_value_under_another_name_is_a_value(
    #[case] before: Value,
    #[case] steps: Value,
    #[case] after: Value,
    #[case] changes: Value,
) {
    assert_eq!(
        upgrade_for(&message_form(), before, steps),
        (after, changes)
    );
}

#[rstest]
#[case::has_the_field(
    json!({"auth": {"mode": "basic", "value": {"user": "a"}}}),
    json!({"auth": {"mode": "basic", "value": {"user": "a", "realm": "main"}}}),
    json!([{"op": "set_missing", "path": "/auth/value/realm"}])
)]
#[case::does_not(
    json!({"auth": {"mode": "bearer", "value": {"prefix": "Bot"}}}),
    json!({"auth": {"mode": "bearer", "value": {"prefix": "Bot"}}}), json!([])
)]
#[case::is_not_known_yet(
    json!({"auth": {"mode": {"=": "1"}, "value": {"user": "a"}}}),
    json!({"auth": {"mode": {"=": "1"}, "value": {"user": "a"}}}), json!([])
)]
fn a_default_goes_to_the_variants_that_have_the_field(
    #[case] before: Value,
    #[case] after: Value,
    #[case] changes: Value,
) {
    let steps = json!([{"op": "set_missing", "path": "/auth/value/realm", "value": "main"}]);
    assert_eq!(
        upgrade_for(&message_form(), before, steps),
        (after, changes)
    );
}

#[rstest]
#[case::the_variant_itself(
    json!({"auth": {"value": {"user": "a"}}}),
    json!([
        {"op": "set_missing", "path": "/auth/mode", "value": "basic"},
        {"op": "set_missing", "path": "/auth/value/realm", "value": "main"}
    ]),
    json!({"auth": {"value": {"user": "a", "realm": "main"}, "mode": "basic"}}),
    json!([
        {"op": "set_missing", "path": "/auth/mode"},
        {"op": "set_missing", "path": "/auth/value/realm"}
    ])
)]
#[case::a_variant_without_a_payload(
    json!({"auth": {"mode": "none"}}),
    json!([
        {"op": "set_missing", "path": "/auth/value", "value": {}},
        {"op": "set_missing", "path": "/auth/value/realm", "value": "main"}
    ]),
    json!({"auth": {"mode": "none"}}), json!([])
)]
#[case::a_payload_of_another_variant(
    json!({"auth": {"mode": "bearer"}}),
    json!([{"op": "set_missing", "path": "/auth/value", "value": {"realm": "main"}}]),
    json!({"auth": {"mode": "bearer"}}), json!([])
)]
#[case::a_field_for_each_variant(
    json!({"auth": {}}),
    json!([
        {"op": "set_missing", "path": "/auth/value", "value": {}},
        {"op": "set_missing", "path": "/auth/value/prefix", "value": "Bot"},
        {"op": "set_missing", "path": "/auth/value/realm", "value": "main"}
    ]),
    json!({"auth": {"value": {"prefix": "Bot"}}}),
    json!([
        {"op": "set_missing", "path": "/auth/value"},
        {"op": "set_missing", "path": "/auth/value/prefix"}
    ])
)]
fn a_default_is_written_for_the_variant_that_counts_in_the_end(
    #[case] before: Value,
    #[case] steps: Value,
    #[case] after: Value,
    #[case] changes: Value,
) {
    assert_eq!(
        upgrade_for(&message_form(), before, steps),
        (after, changes)
    );
}

/// What the person filled in stays, also where the chosen variant has no field
/// for it. The form tells it then.
#[test]
fn a_moved_value_stays_in_a_variant_without_its_field() {
    let (data, changes) = upgrade_for(
        &message_form(),
        json!({"auth": {"mode": "bearer"}, "realm": "x", "extra": {}}),
        json!([
            {"op": "set_missing", "path": "/auth/value", "value": {}},
            moved("/realm", "/auth/value/realm"),
            {"op": "set_missing", "path": "/extra/a", "value": 1}
        ]),
    );
    assert_eq!(
        data,
        json!({"auth": {"mode": "bearer", "value": {"realm": "x"}}, "extra": {"a": 1}})
    );
    assert_eq!(
        changes,
        json!([
            {"op": "set_missing", "path": "/auth/value"},
            moved("/realm", "/auth/value/realm"),
            {"op": "set_missing", "path": "/extra/a"}
        ])
    );
}

#[test]
fn an_obstacle_is_told_once() {
    let (_, changes) = upgrade(
        json!({"to": {"=": "$input"}}),
        json!([
            moved("/to/*/email", "/to/*/address"),
            {"op": "set_missing", "path": "/to/*/kind", "value": "to"},
            {"op": "remove", "path": "/to/*/name"}
        ]),
    );
    assert_eq!(changes, json!([kept("/to", "computed")]));
}

/// A node without parameters passes on what it gets. A value written into it
/// would end that.
#[test]
fn a_node_without_parameters_stays_without() {
    let steps = json!([{"op": "set_missing", "path": "/x", "value": 1}]);
    assert_eq!(upgrade(json!({}), steps), (json!({}), json!([])));
}

#[test]
fn an_empty_list_of_steps_changes_nothing() {
    let before = json!({"a": {"=": "1"}, "b": [1]});
    assert_eq!(upgrade(before.clone(), json!([])), (before, json!([])));
}

#[test]
fn every_kind_of_source_moves_as_it_is() {
    let wire = |place: &str| {
        json!({
            "data": {place: {"a": null, "b": null, "c": null, "d": null}},
            "sources": [
                {"kind": "template", "path": format!("/{place}/a"), "text": "{{ 1 }}"},
                {"kind": "reference", "path": format!("/{place}/b"), "node": "load", "output": "/body/id"},
                {"kind": "expression", "path": format!("/{place}/c"), "text": "$input"},
                {"kind": "use", "path": format!("/{place}/d"), "id": "main", "of": "postgres.database"}
            ]
        })
    };
    let before: NodeParameters = serde_json::from_value(wire("old")).unwrap();
    let steps = [step(moved("/old", "/new"))];
    let after = before.upgrade(&steps, &ValidSchema::any()).unwrap();
    assert_eq!(serde_json::to_value(after.parameters).unwrap(), wire("new"));
}

/// A step moves what a person chose. It never writes over it and never reads it
/// as the text it could replace.
#[test]
fn a_chosen_component_stays_the_choice_of_the_person() {
    let wire = |field: &str| {
        let row = |table: &str| json!({field: null, "table": table});
        json!({
            "data": {"targets": [row("a"), row("b")]},
            "sources": [
                {"kind": "use", "path": format!("/targets/0/{field}"), "id": "main", "of": "postgres.database"},
                {"kind": "use", "path": format!("/targets/1/{field}"), "id": "copy", "of": "postgres.database"}
            ]
        })
    };
    let before: NodeParameters = serde_json::from_value(wire("db")).unwrap();
    let steps = [
        step(moved("/targets/*/db", "/targets/*/connection")),
        step(json!({"op": "set_missing", "path": "/targets/*/connection", "value": "none"})),
        step(json!({
            "op": "replace_value", "path": "/targets/*/connection",
            "values": [{"from": "main", "to": "copy"}]
        })),
    ];
    let after = before.upgrade(&steps, &ValidSchema::any()).unwrap();
    assert_eq!(
        serde_json::to_value(after.parameters).unwrap(),
        wire("connection")
    );
}

/// The keys of open data may hold any text.
#[test]
fn a_moved_value_keeps_keys_that_a_pointer_escapes() {
    let (data, _) = upgrade(
        json!({"headers": {"a/b": {"=": "1"}, "c~d": 2}}),
        json!([moved("/headers", "/options/headers")]),
    );
    assert_eq!(
        data,
        json!({"options": {"headers": {"a/b": {"=": "1"}, "c~d": 2}}})
    );
}

#[test]
fn data_over_the_limits_is_refused_without_its_text() {
    let deep = (0..100).fold(json!("private text"), |inside, _| json!([inside]));
    let data = json!({"a": deep}).as_object().unwrap().clone();
    let parameters = NodeParameters::new(data, Vec::new()).unwrap();
    let steps = [step(moved("/a", "/b"))];
    let error = parameters.upgrade(&steps, &ValidSchema::any()).unwrap_err();
    assert!(!format!("{error} {error:?}").contains("private"));
}

#[rstest]
#[case::the_input_itself(moved("", "/a"), StepFault::Path(path("")))]
#[case::a_row_of_nothing(moved("/*/a", "/*/b"), StepFault::Path(path("/*/a")))]
#[case::a_row_number(moved("/a/0", "/a/1"), StepFault::Path(path("/a/0")))]
#[case::no_field_key(json!({"op": "remove", "path": "/a~1b"}), StepFault::Path(path("/a~1b")))]
#[case::the_same_place(moved("/a", "/a"), StepFault::Rows { from: path("/a"), to: path("/a") })]
#[case::rows_into_one_place(moved("/a/*/x", "/x"), StepFault::Rows { from: path("/a/*/x"), to: path("/x") })]
#[case::one_place_into_rows(moved("/x", "/a/*/x"), StepFault::Rows { from: path("/x"), to: path("/a/*/x") })]
#[case::a_field_into_rows(moved("/a/x", "/a/*/y"), StepFault::Rows { from: path("/a/x"), to: path("/a/*/y") })]
#[case::a_field_to_a_row(moved("/a/x", "/a/*"), StepFault::Rows { from: path("/a/x"), to: path("/a/*") })]
#[case::rows_into_a_field(moved("/a/*/y", "/a/x/z"), StepFault::Rows { from: path("/a/*/y"), to: path("/a/x/z") })]
#[case::a_list_into_its_rows(moved("/a", "/a/*"), StepFault::Rows { from: path("/a"), to: path("/a/*") })]
#[case::rows_of_another_list(
    moved("/a/*/x", "/b/*/x"), StepFault::Rows { from: path("/a/*/x"), to: path("/b/*/x") }
)]
#[case::a_removed_row(json!({"op": "remove", "path": "/a/*"}), StepFault::Row(path("/a/*")))]
#[case::a_new_row(json!({"op": "set_missing", "path": "/a/*", "value": 1}), StepFault::Row(path("/a/*")))]
#[case::nothing_to_write(json!({"op": "set_missing", "path": "/a", "value": null}), StepFault::Values(path("/a")))]
#[case::nothing_to_replace(json!({"op": "replace_value", "path": "/a", "values": []}), StepFault::Values(path("/a")))]
#[case::a_list_to_replace(
    json!({"op": "replace_value", "path": "/a", "values": [{"from": [], "to": 1}]}), StepFault::Values(path("/a"))
)]
#[case::null_instead_of_a_value(
    json!({"op": "replace_value", "path": "/a", "values": [{"from": 1, "to": null}]}), StepFault::Values(path("/a"))
)]
#[case::two_values_for_one(
    json!({"op": "replace_value", "path": "/a", "values": [{"from": 1, "to": 2}, {"from": 1, "to": 3}]}),
    StepFault::Values(path("/a"))
)]
fn a_step_that_cannot_work_is_refused(#[case] wire: Value, #[case] fault: StepFault) {
    let step: ParameterStep = serde_json::from_value(wire).unwrap();
    assert_eq!(step.check(), Err(fault));
}

#[rstest]
#[case(json!({"op": "split", "path": "/a"}))]
#[case(json!({"op": "remove", "path": "/a", "when": "/b"}))]
#[case(json!({"op": "remove", "path": "a"}))]
#[case(json!({"op": "move", "from": "/a"}))]
fn an_unknown_step_is_not_read(#[case] wire: Value) {
    assert!(serde_json::from_value::<ParameterStep>(wire).is_err());
}
