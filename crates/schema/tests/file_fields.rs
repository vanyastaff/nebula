//! A `File` in a Rust type is a file field, and a file field holds a `File`.

use nebula_schema::{
    AuthoredValue, File, FormInput, FormRoot, HasSchema, PendingValidation, Property, Schema,
    ValidSchema, field_key,
};
use pretty_assertions::assert_eq;
use rstest::rstest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, PartialEq, Serialize, Deserialize, Schema)]
struct Mail {
    to: String,
    #[property(display(label = "Letterhead"))]
    logo: Option<File>,
    attachments: Vec<File>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Schema)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
enum Avatar {
    Default,
    Upload(File),
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Schema)]
struct Profile {
    avatar: Avatar,
}

fn file(name: &str, content: &str) -> File {
    File::inline(name, content.as_bytes().to_vec()).unwrap()
}

fn typed<T: HasSchema + for<'de> Deserialize<'de>>(value: Value) -> T {
    let schema = T::schema().unwrap();
    let resolved = schema
        .validate(AuthoredValue::from_data(value).unwrap())
        .unwrap()
        .resolve_data()
        .unwrap();
    resolved.into_typed().unwrap()
}

fn codes(schema: &ValidSchema, value: Value) -> Vec<(String, String)> {
    schema
        .validate(AuthoredValue::from_data(value).unwrap())
        .unwrap_err()
        .errors()
        .map(|error| (error.path().to_string(), error.code().to_owned()))
        .collect()
}

#[test]
fn a_file_member_is_a_file_field() {
    let schema = Mail::schema().unwrap();
    let [_, Property::File(logo), Property::List(attachments)] = schema.root_shape().properties()
    else {
        panic!("unexpected fields: {:?}", schema.root_shape().properties());
    };
    assert!(!logo.multiple);
    assert_eq!(logo.label.as_deref(), Some("Letterhead"));
    assert!(matches!(
        attachments.item.as_deref(),
        Some(Property::File(_))
    ));

    let FormRoot::Fields { fields } = schema.form().unwrap().root else {
        panic!("a struct is a record");
    };
    assert!(matches!(fields[1].input, FormInput::File { .. }));
}

#[test]
fn a_typed_input_receives_its_files() {
    let mail = Mail {
        to: "a@example.com".to_owned(),
        logo: Some(file("logo.png", "png").with_mime_type("image/png")),
        attachments: vec![
            file("one.txt", "1"),
            File::from_url("https://example.com/two.txt").unwrap(),
        ],
    };
    assert_eq!(typed::<Mail>(serde_json::to_value(&mail).unwrap()), mail);

    let from_links: Mail = typed(json!({
        "to": "a@example.com",
        "attachments": ["https://example.com/two.txt"]
    }));
    assert_eq!(from_links.attachments, mail.attachments[1..]);
    assert_eq!(from_links.logo, None);
}

#[test]
fn a_file_can_be_the_payload_of_an_enum() {
    let profile = Profile {
        avatar: Avatar::Upload(file("me.png", "png")),
    };
    assert_eq!(
        typed::<Profile>(serde_json::to_value(&profile).unwrap()),
        profile
    );
    assert_eq!(
        codes(
            &Profile::schema().unwrap(),
            json!({"avatar": {"mode": "upload", "value": "me.png"}})
        ),
        [("/avatar/value".to_owned(), "type_mismatch".to_owned())]
    );
}

#[test]
fn a_file_can_be_the_whole_input_and_output() {
    let report = file("report.txt", "text");
    assert_eq!(
        typed::<File>(serde_json::to_value(&report).unwrap()),
        report
    );
    let link = "https://example.com/a.txt";
    assert_eq!(typed::<File>(json!(link)), File::from_url(link).unwrap());
}

#[rstest]
#[case::path(json!("/tmp/a.txt"))]
#[case::number(json!(1))]
#[case::unmarked_object(json!({"name": "a.txt", "data": ""}))]
fn anything_else_is_refused_where_it_stands(#[case] wrong: Value) {
    let schema = Mail::schema().unwrap();
    let value = json!({
        "to": "a@example.com",
        "logo": wrong,
        "attachments": ["https://example.com/a.txt", wrong]
    });
    let mismatch = |path: &str| (path.to_owned(), "type_mismatch".to_owned());
    assert_eq!(
        codes(&schema, value),
        [mismatch("/logo"), mismatch("/attachments/1")]
    );
}

#[test]
fn an_expression_stands_for_the_whole_file() {
    let schema = Schema::builder()
        .property(Property::file(field_key!("logo")))
        .build()
        .unwrap();
    let logo = |value: Value| {
        schema.validate(AuthoredValue::from_template_json(json!({ "logo": value })).unwrap())
    };

    let valid = logo(json!({"$expr": "$input.logo"})).unwrap();
    assert!(matches!(
        valid.pending(),
        [PendingValidation::Value { path }] if path.to_string() == "/logo"
    ));

    let inside = json!({"$type": "file", "url": {"$expr": "$input.link"}});
    let refused = logo(inside).unwrap_err();
    assert!(
        refused
            .errors()
            .any(|error| error.code() == "expression.forbidden")
    );
}
