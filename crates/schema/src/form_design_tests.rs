use serde_json::json;

use super::*;
use crate::AuthoredValue;

fn design(fields: Value) -> FormDesign {
    serde_json::from_value(fields).expect("a design")
}

fn places(report: &ValidationReport) -> Vec<(String, String)> {
    report
        .errors()
        .map(|error| (error.path().to_string(), error.code().to_owned()))
        .collect()
}

fn place(path: &str, code: &str) -> (String, String) {
    (path.to_owned(), code.to_owned())
}

fn every_kind() -> FormDesign {
    design(json!([
        {"name": "title", "label": "Title", "type": "text", "required": true, "max_length": 5},
        {"name": "why", "label": "Why", "type": "long_text", "help": "In your words"},
        {"name": "count", "label": "Count", "type": "integer", "min": 1, "max": 10},
        {"name": "share", "label": "Share", "type": "number", "max": 0.5},
        {"name": "sum", "label": "Sum", "type": "decimal"},
        {"name": "urgent", "label": "Urgent", "type": "boolean"},
        {"name": "team", "label": "Team", "type": "choice",
         "options": [{"value": "a", "label": "A"}, {"value": "b", "label": "B"}]},
        {"name": "day", "label": "Day", "type": "date"}
    ]))
}

#[test]
fn what_fits_comes_back_with_every_field() {
    let given = json!({
        "title": "Pumps", "why": "one\ntwo", "count": 3, "share": 0.25, "sum": "12.50",
        "urgent": false, "team": "b", "day": "2026-12-24"
    });
    let values = every_kind().read(given.clone()).expect("these fit");
    assert_eq!(Value::Object(values), given);

    let empty = json!({"title": "x", "why": "  ", "count": null, "day": ""});
    let values = every_kind().read(empty).expect("the rest may be left out");
    assert_eq!(values.len(), 8);
    assert_eq!(values["title"], json!("x"));
    assert!(
        values
            .iter()
            .all(|(name, value)| name == "title" || value.is_null())
    );
}

#[test]
fn what_does_not_fit_says_where() {
    let report = every_kind()
        .read(json!({
            "title": " ", "why": 1, "count": 11, "share": 0.6, "sum": "1e3",
            "urgent": "yes", "team": "c", "day": "24.12.2026", "other": 1
        }))
        .expect_err("nothing of this fits");
    let found: Vec<_> = report.errors().map(|e| e.path().to_string()).collect();
    for name in [
        "title", "why", "count", "share", "sum", "urgent", "team", "day", "other",
    ] {
        assert!(found.contains(&format!("/{name}")), "{name}: {found:?}");
    }
    let one = |values| places(&every_kind().read(values).expect_err("does not fit"));
    assert_eq!(one(json!({})), [place("/title", "required")]);
    assert_eq!(
        one(json!({"title": "x", "a/b": 1})),
        [place("/a~1b", "unknown_field")]
    );
    assert_eq!(
        one(json!({"title": "too long"})),
        [place("/title", "max_length")]
    );
    assert_eq!(
        one(json!({"title": "a\0"})),
        [place("/title", "nul_character")]
    );
    assert_eq!(one(json!([])), [place("", "type_mismatch")]);
}

#[test]
fn a_proposal_is_what_fits() {
    let given = json!({"title": "too long", "count": 3, "day": "", "team": "a", "other": 1});
    let proposal = every_kind().proposal(&given);
    assert_eq!(Value::Object(proposal), json!({"count": 3, "team": "a"}));
    assert!(every_kind().proposal(&json!([1])).is_empty());
}

/// Large data from an expression must not make the question impossible to ask.
#[test]
fn a_proposal_has_a_limit() {
    let fields = (0..20).map(|n| DesignedField::new(format!("f{n}"), "F", DesignedKind::LongText));
    let design = FormDesign::new(fields);
    let long = "я".repeat(MAX_DESIGNED_LONG_TEXT_CHARS);
    let all: Map<_, _> = (0..19)
        .map(|n| (format!("f{n}"), Value::from(long.clone())))
        .chain([("f19".to_owned(), Value::from("short"))])
        .collect();
    let proposal = design.proposal(&all.into());
    assert_eq!(proposal.len(), 5);
    assert!(proposal.contains_key("f19"));
    assert!(encoded_len(&proposal) <= MAX_PROPOSAL_BYTES);
}

/// PostgreSQL gives `1e16` back without the exponent.
#[test]
fn a_whole_number_has_one_form() {
    let design = FormDesign::new([
        DesignedField::new("n", "N", DesignedKind::Number),
        DesignedField::new("i", "I", DesignedKind::Integer),
    ]);
    let text = r#"{"n": 1e16, "i": 2.0}"#;
    let values = design.read(serde_json::from_str(text).unwrap()).unwrap();
    assert_eq!(
        Value::Object(values),
        json!({"n": 10_000_000_000_000_000_u64, "i": 2})
    );
    for kept in [json!(0.5), json!(-3), json!(1e300)] {
        let read = design.read(json!({"n": kept})).unwrap();
        assert_eq!(read["n"], kept);
    }
}

#[test]
fn a_flood_of_unknown_fields_gets_a_short_answer() {
    let flood: Map<_, _> = (0..10_000).map(|n| (format!("x{n}"), json!(1))).collect();
    let report = every_kind().read(flood.into()).expect_err("unknown");
    assert!(report.errors().count() <= MAX_DESIGNED_FIELDS as usize + 1);
}

/// Text of a person stays text, whatever it looks like.
#[test]
fn a_value_is_never_code() {
    let given = json!({"title": "{{1}}", "why": "{{ $env.KEY }}"});
    let values = every_kind().read(given).expect("text");
    assert_eq!(values["title"], json!("{{1}}"));
    assert_eq!(values["why"], json!("{{ $env.KEY }}"));
}

#[test]
fn a_design_that_makes_no_form_says_where() {
    let refused = |fields| places(&design(fields).schema().expect_err("no form"));
    let text = |name: &str| json!({"name": name, "label": "L", "type": "text"});
    assert_eq!(refused(json!([text("a"), text("b c")]))[0].0, "/1");
    assert!(!refused(json!([text("a"), text("a")])).is_empty());
    assert_eq!(
        refused(json!([{"name": "a", "label": "L", "type": "choice"}])),
        [place("/0", "form_design.invalid")]
    );
    assert_eq!(
        refused(json!([{"name": "a", "label": "L", "type": "integer", "min": 2, "max": 1}])),
        [place("/0", "form_design.invalid")]
    );
    let many: Vec<_> = (0..=MAX_DESIGNED_FIELDS)
        .map(|n| text(&format!("f{n}")))
        .collect();
    assert_eq!(refused(json!(many)), [place("", "form_design.invalid")]);
    for field in [
        json!({"name": "a", "label": "L", "type": "integer", "min": 1.2, "max": 1.8}),
        json!({"name": "a", "label": "L\0", "type": "text"}),
        json!({"name": "a", "label": "L", "type": "choice",
               "options": [{"value": " ", "label": "None"}]}),
    ] {
        assert_eq!(
            refused(json!([field])),
            [place("/0", "form_design.invalid")],
            "{field}"
        );
    }
    let options: Vec<_> = (0..100)
        .map(|n| json!({"value": format!("{n}{}", "x".repeat(90)), "label": "y".repeat(100)}))
        .collect();
    let large: Vec<_> = (0..10)
        .map(|n| json!({"name": format!("f{n}"), "label": "L", "type": "choice", "options": options}))
        .collect();
    assert_eq!(refused(json!(large)), [place("", "form_design.invalid")]);
    // What a kind has no use for stays without effect.
    let stale = json!([{"name": "a", "label": "L", "type": "text", "min": 2,
                        "options": [{"value": "x", "label": "X"}]}]);
    assert!(design(stale).schema().is_ok());
    assert!(
        FormDesign::default()
            .read(json!({}))
            .expect("no fields")
            .is_empty()
    );
}

/// The parameter takes exactly the designs that make a form.
#[test]
fn the_parameter_refuses_what_makes_no_form() {
    let schema = Schema::builder()
        .property(FormDesign::property(field_key!("fields")).expect("the parameter"))
        .build()
        .expect("its schema");
    let check = |fields: Value| {
        let values = AuthoredValue::from_data(json!({"fields": fields})).expect("data");
        match schema
            .validate(values)
            .and_then(crate::ValidValues::resolve_data)
        {
            Ok(_) => Vec::new(),
            Err(report) => places(&report),
        }
    };
    let good = serde_json::to_value(every_kind()).expect("a design is JSON");
    assert_eq!(check(good), []);
    let text = |name: &str| json!({"name": name, "label": "L", "type": "text"});
    assert_eq!(check(json!([text("b c")]))[0].0, "/fields/0/name");
    assert_eq!(check(json!([text("a"), text("a")]))[0].1, "unique_by");
    assert_eq!(
        check(json!([text("a"), {"name": "b", "label": "L", "type": "choice"}])),
        [place("/fields/1/options", "required")]
    );
    let stale = json!([{"name": "a", "label": "L", "type": "text", "options": [], "min": 1}]);
    assert_eq!(check(stale), []);
    let blank = json!([{"name": "a", "label": "L", "type": "choice",
                        "options": [{"value": " ", "label": "None"}]}]);
    assert_eq!(check(blank)[0].0, "/fields/0/options/0/value");
    let option = json!({"value": "x", "label": "X"});
    let twice = json!([{"name": "a", "label": "L", "type": "choice", "options": [option, option]}]);
    assert_eq!(check(twice)[0].1, "unique_by");
}

#[test]
fn the_form_shows_the_design() {
    let form = every_kind()
        .schema()
        .expect("a schema")
        .form()
        .expect("a form");
    let form = serde_json::to_value(form).expect("a form is JSON");
    let text = form.to_string();
    for shown in ["Title", "In your words", "2026", "\"date\"", "\"decimal\""] {
        assert!(text.contains(shown) != (shown == "2026"), "{shown}: {text}");
    }
    assert!(
        !text.contains("\"allowed\""),
        "no field takes an expression: {text}"
    );
}
