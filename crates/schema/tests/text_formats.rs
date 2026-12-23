//! A text with one strict spelling: what the server takes, what the form and the
//! JSON Schema say, and the Rust types that bring their format along.

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, Utc};
use nebula_schema::{
    AuthoredValue, HasSchema, InputHint, Property, PropertyTypeContract, Rule, Schema,
    SchemaDirection, TextFormat, ValidSchema, field_key,
};
use pretty_assertions::assert_eq;
use serde::Deserialize;
use serde_json::{Value, json};

fn codes(schema: &ValidSchema, value: Value) -> Vec<String> {
    let value = AuthoredValue::from_data(value).expect("a JSON value");
    match schema.validate(value) {
        Ok(_) => Vec::new(),
        Err(report) => report
            .errors()
            .map(|error| format!("{} {}", error.code(), error.path()))
            .collect(),
    }
}

fn form_field(schema: &ValidSchema, index: usize) -> Value {
    let form = serde_json::to_value(schema.form().expect("a form")).expect("a JSON form");
    form["root"]["fields"][index].clone()
}

#[derive(Debug, PartialEq, Deserialize, Schema)]
struct Reminder {
    due: NaiveDate,
    at: Option<NaiveTime>,
    remind: DateTime<Utc>,
    #[property(display(label = "Seen"))]
    seen: Option<DateTime<FixedOffset>>,
    holidays: Vec<NaiveDate>,
    #[property(validate(format = decimal))]
    total: String,
    #[property(validate(each(format = int64)))]
    chats: Vec<String>,
}

fn reminder() -> Value {
    json!({
        "due": "2026-12-31",
        "at": "09:30:00",
        "remind": "2026-12-30T12:00:00+03:00",
        "holidays": ["2027-01-01"],
        "total": "12345678901234567.89",
        "chats": ["9007199254740993"],
    })
}

#[test]
fn a_date_type_brings_its_format() {
    let schema = Reminder::schema().expect("a schema");
    assert_eq!(codes(&schema, reminder()), Vec::<String>::new());

    let value = AuthoredValue::from_data(reminder()).expect("a JSON value");
    let typed: Reminder = schema
        .validate(value)
        .expect("a valid value")
        .resolve_data()
        .expect("no expressions")
        .into_typed()
        .expect("chrono reads what the format takes");
    assert_eq!(typed.remind.to_rfc3339(), "2026-12-30T09:00:00+00:00");
    assert_eq!(typed.total, "12345678901234567.89");
    assert_eq!(typed.chats, ["9007199254740993"]);
}

#[test]
fn a_wrong_spelling_is_refused_at_its_own_address() {
    let schema = Reminder::schema().expect("a schema");
    for (pointer, wrong, error) in [
        ("/due", "2026-02-31", "invalid_format /due"),
        ("/due", "nope", "invalid_format /due"),
        ("/at", "09:30", "invalid_format /at"),
        ("/remind", "2026-12-30T12:00:00", "invalid_format /remind"),
        ("/holidays/0", "1 January", "invalid_format /holidays/0"),
        ("/total", "12,5", "invalid_format /total"),
        ("/chats/0", "@channel", "invalid_format /chats/0"),
    ] {
        let mut value = reminder();
        *value.pointer_mut(pointer).expect("a member") = json!(wrong);
        assert_eq!(codes(&schema, value), [error], "{wrong}");
    }
}

#[test]
fn a_number_in_place_of_the_text_is_refused() {
    let mut value = reminder();
    value["total"] = json!(12.5);
    let schema = Reminder::schema().expect("a schema");
    assert_eq!(codes(&schema, value), ["type_mismatch /total"]);
}

#[test]
fn chrono_reads_every_text_that_its_format_accepts() {
    for text in ["2026-12-23", "2028-02-29", "0000-01-01", "9999-12-31"] {
        assert!(TextFormat::Date.accepts(text), "{text}");
        assert!(text.parse::<NaiveDate>().is_ok(), "{text}");
    }
    for text in [
        "00:00:00",
        "23:59:60",
        "09:30:00.1",
        "09:30:00.1234567890123",
    ] {
        assert!(TextFormat::Time.accepts(text), "{text}");
        assert!(
            serde_json::from_value::<NaiveTime>(json!(text)).is_ok(),
            "{text}"
        );
    }
    for text in [
        "2026-12-23T09:30:00Z",
        "2026-12-23t09:30:00z",
        "2026-12-23T09:30:00.1234567890123+23:59",
        "2026-12-23T23:59:60-05:30",
    ] {
        assert!(TextFormat::DateTime.accepts(text), "{text}");
        assert!(
            serde_json::from_value::<DateTime<Utc>>(json!(text)).is_ok(),
            "{text}"
        );
        assert!(
            serde_json::from_value::<DateTime<FixedOffset>>(json!(text)).is_ok(),
            "{text}"
        );
    }
}

#[test]
fn the_form_names_the_format_and_picks_the_input() {
    let schema = Reminder::schema().expect("a schema");
    let shown = |index| {
        let field = form_field(&schema, index);
        (
            field["input"]["type"].clone(),
            field["input"]["hint"].clone(),
            field["constraints"]["format"].clone(),
        )
    };
    let text = |hint: &str, format: &str| (json!("string"), json!(hint), json!(format));
    assert_eq!(shown(0), text("date", "date"));
    assert_eq!(shown(1), text("time", "time"));
    assert_eq!(shown(2), text("date_time", "date_time"));
    assert_eq!(shown(5), text("text", "decimal"));
    assert_eq!(form_field(&schema, 3)["label"], "Seen");
    assert_eq!(form_field(&schema, 1)["required"], "never");
    assert!(
        !form_field(&schema, 0)
            .as_object()
            .expect("a field")
            .contains_key("server_rules")
    );
}

#[test]
fn a_hint_of_the_author_wins() {
    let field = Property::string(field_key!("due"))
        .hint(InputHint::Markdown)
        .format(TextFormat::Date);
    assert_eq!(field.hint, InputHint::Markdown);
    // A hint alone still checks nothing.
    let schema = Schema::builder()
        .property(Property::string(field_key!("due")).hint(InputHint::Date))
        .build()
        .expect("a schema");
    assert_eq!(codes(&schema, json!({"due": "nope"})), Vec::<String>::new());
}

#[test]
fn a_condition_on_a_text_that_the_format_refuses_is_refused() {
    let build = |date: &str| {
        Schema::builder()
            .property(Property::string(field_key!("due")).format(TextFormat::Date))
            .property(
                Property::string(field_key!("note")).visible_when(
                    Rule::predicate(nebula_schema::Predicate::Eq(
                        nebula_validator::foundation::FieldPath::parse("/due")
                            .expect("a valid pointer"),
                        json!(date),
                    ))
                    .expect("a valid condition"),
                ),
            )
            .build()
    };
    assert!(build("2026-12-31").is_ok());
    let report = build("31.12.2026").expect_err("the date is never spelled so");
    let codes: Vec<_> = report
        .errors()
        .map(nebula_schema::ValidationError::code)
        .collect();
    assert_eq!(codes, ["rule.impossible_value"]);
}

#[test]
fn a_date_type_describes_itself() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the schema is read")]
    struct Shift {
        date: NaiveDate,
        moments: Vec<DateTime<Utc>>,
        #[property(validate(format = decimal))]
        total: String,
    }
    let graph =
        <Shift as PropertyTypeContract>::definition(SchemaDirection::Input).expect("a graph");
    let text = serde_json::to_string(&graph.to_document()).expect("a JSON graph");
    for rule in [
        r#"{"format":"date"}"#,
        r#"{"format":"date_time"}"#,
        r#"{"format":"decimal"}"#,
    ] {
        assert!(text.contains(rule), "{rule} in {text}");
    }
}

#[cfg(feature = "schemars")]
#[test]
fn json_schema_takes_the_same_texts() {
    use nebula_schema::ExpressionMode;

    let samples = [
        (TextFormat::Date, "2026-12-31", "2026-02-31"),
        (TextFormat::Time, "09:30:00.5", "09:30"),
        (TextFormat::Time, "23:59:60", "24:00:00"),
        (
            TextFormat::DateTime,
            "2026-12-31T09:30:00Z",
            "2026-12-31T09:30:00",
        ),
        (TextFormat::Duration, "P2W", "P1Y"),
        (TextFormat::Duration, "P1DT12H", "P1DT"),
        (TextFormat::Duration, "PT90M", "P90M"),
        (TextFormat::Duration, "P1D", "P"),
        (TextFormat::Decimal, "-0.10", "1e3"),
        (TextFormat::Decimal, "12345678901234567.89", ".5"),
        (TextFormat::Int64, "-9007199254740993", "007"),
        (TextFormat::Int64, "0", "1.0"),
        (
            TextFormat::Uuid,
            "67437565-9b2e-4065-a038-4494cfe4a47a",
            "674375659b2e",
        ),
    ];
    for (format, good, bad) in samples {
        let schema = Schema::builder()
            .property(
                Property::string(field_key!("value"))
                    .format(format)
                    .expression_mode(ExpressionMode::Forbidden),
            )
            .build()
            .expect("a schema");
        let exported = schema.json_schema().expect("a document").to_value();
        let validator = jsonschema::options()
            .should_validate_formats(true)
            .build(&exported)
            .expect("a valid JSON Schema");
        for (text, valid) in [(good, true), (bad, false)] {
            let value = json!({ "value": text });
            assert_eq!(
                validator.is_valid(&value),
                valid,
                "{format} {text}: {exported}"
            );
            assert_eq!(codes(&schema, value).is_empty(), valid, "{format} {text}");
        }
    }
}
