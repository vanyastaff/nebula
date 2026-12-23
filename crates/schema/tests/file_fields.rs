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

#[derive(Debug, Deserialize, Schema)]
struct Application {
    #[property(validate(file(accept = ".pdf, image/*", max_size = 8)))]
    resume: File,
    #[property(validate(file(max_size = 8), items(max = 2)))]
    extra: Option<Vec<File>>,
}

#[test]
fn a_field_takes_only_the_files_it_declares() {
    let schema = Application::schema().unwrap();
    let small = file("cv.pdf", "%PDF-1.7");
    let accepted = json!({"resume": small, "extra": [small, "https://example.com/big.iso"]});
    let application = typed::<Application>(accepted);
    assert_eq!(application.resume, small);
    assert_eq!(application.extra.unwrap().len(), 2);

    let refused = json!({
        "resume": file("cv.exe", "MZ"),
        "extra": [small, file("note.txt", "123456789")]
    });
    assert_eq!(
        codes(&schema, refused),
        [
            ("/resume".to_owned(), "file.type".to_owned()),
            ("/extra/1".to_owned(), "file.max_size".to_owned())
        ]
    );
    assert_eq!(
        codes(&schema, json!({"resume": file("cv.pdf", "not a document")})),
        [
            ("/resume".to_owned(), "file.max_size".to_owned()),
            ("/resume".to_owned(), "file.content".to_owned())
        ]
    );
}

#[test]
fn the_form_and_the_shared_graph_know_the_limits() {
    use nebula_schema::{PropertyTypeContract, SchemaDirection};

    let form = serde_json::to_value(Application::schema().unwrap().form().unwrap()).unwrap();
    let input = &form["root"]["fields"][0]["input"];
    assert_eq!(input["accept"], ".pdf, image/*");
    assert_eq!(input["max_size"], 8);

    let report = <Application as PropertyTypeContract>::definition(SchemaDirection::Input)
        .expect_err("the graph has no file kind and must not drop the limits");
    assert_eq!(
        report.errors().next().unwrap().code(),
        "schema.type.file_limits"
    );
}

#[test]
fn a_malformed_accept_list_does_not_build() {
    let upload = || Property::file(field_key!("upload")).accept("pdf");
    for property in [
        Property::from(upload()),
        Property::list(field_key!("uploads")).item(upload()).into(),
        Property::mode(field_key!("source"))
            .variant("upload", "Upload", upload())
            .into(),
    ] {
        let report = Schema::builder().property(property).build().unwrap_err();
        assert_eq!(
            report.errors().next().unwrap().code(),
            "file.invalid_accept"
        );
    }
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
