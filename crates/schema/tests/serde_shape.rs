//! The schema of a type and the shape that serde gives it are one: newtypes,
//! transparent structs and defaults.

use nebula_schema::{AuthoredValue, File, HasSchema, Schema, ValidSchema};
use pretty_assertions::assert_eq;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

fn schema_of<T: HasSchema>() -> ValidSchema {
    T::schema().expect("a schema")
}

fn read<T: HasSchema + DeserializeOwned>(data: Value) -> T {
    schema_of::<T>()
        .validate(AuthoredValue::from_data(data).expect("a JSON value"))
        .expect("a valid value")
        .resolve_data()
        .expect("plain data")
        .into_typed()
        .expect("a typed value")
}

fn build_error<T: HasSchema>() -> String {
    let report = T::schema().expect_err("a refusal");
    report.errors().next().expect("an error").code().to_owned()
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Schema)]
struct Title(String);

#[derive(Debug, PartialEq, Serialize, Deserialize, Schema)]
struct Count(u32);

#[derive(Debug, PartialEq, Serialize, Deserialize, Schema)]
#[serde(transparent)]
struct Label {
    text: String,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Schema)]
struct Point {
    x: i64,
    y: i64,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Schema)]
struct Origin(Point);

#[derive(Deserialize, Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Attachment(File);

#[test]
fn a_newtype_has_the_schema_of_its_payload() {
    assert_eq!(schema_of::<Title>(), schema_of::<String>());
    assert_eq!(schema_of::<Label>(), schema_of::<String>());
    assert_eq!(schema_of::<Count>(), schema_of::<u32>());
    assert_eq!(schema_of::<Origin>(), schema_of::<Point>());
    const { assert!(<Attachment as HasSchema>::IS_FILE) };
    assert_eq!(read::<Title>(json!("news")), Title("news".to_owned()));
    assert_eq!(read::<Count>(json!(3)), Count(3));
    assert_eq!(
        read::<Origin>(json!({"x": 1, "y": -1})),
        Origin(Point { x: 1, y: -1 })
    );
}

#[derive(Debug, PartialEq, Deserialize, Schema)]
struct Post {
    title: Title,
    label: Option<Label>,
    tags: Vec<Title>,
    origin: Origin,
}

#[test]
fn a_newtype_is_a_member_like_its_payload() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the schema is read")]
    struct Plain {
        title: String,
        label: Option<String>,
        tags: Vec<String>,
        origin: Point,
    }
    let form = |schema: ValidSchema| serde_json::to_value(schema.form().unwrap()).unwrap();
    assert_eq!(form(schema_of::<Post>()), form(schema_of::<Plain>()));
    assert_eq!(
        read::<Post>(json!({
            "title": "news",
            "label": "red",
            "tags": ["a", "b"],
            "origin": {"x": 0, "y": 0},
        })),
        Post {
            title: Title("news".to_owned()),
            label: Some(Label {
                text: "red".to_owned()
            }),
            tags: vec![Title("a".to_owned()), Title("b".to_owned())],
            origin: Origin(Point { x: 0, y: 0 }),
        }
    );
}

fn five() -> u32 {
    5
}

fn greeting() -> String {
    "hello".to_owned()
}

fn nothing() -> Vec<String> {
    Vec::new()
}

fn half() -> f64 {
    0.5
}

fn huge() -> Option<f64> {
    Some(1e300)
}

fn yes() -> Option<bool> {
    Some(true)
}

fn absent() -> Option<i64> {
    None
}

fn some_greeting() -> Option<String> {
    Some(greeting())
}

fn some_nothing() -> Option<Vec<String>> {
    Some(nothing())
}

#[derive(Debug, PartialEq, Deserialize, Schema)]
struct Defaults {
    #[property(input(default = 5))]
    #[serde(default = "five")]
    count: u32,
    #[property(input(default = "hello"))]
    #[serde(default = "greeting")]
    text: String,
    #[property(input(default = []))]
    #[serde(default = "nothing")]
    tags: Vec<String>,
    #[property(input(default = 0.5))]
    #[serde(default = "half")]
    ratio: f64,
    #[property(input(default = 1e300))]
    #[serde(default = "huge")]
    limit: Option<f64>,
    #[property(input(default = true))]
    #[serde(default = "yes")]
    active: Option<bool>,
    #[property(input(default = null))]
    #[serde(default = "absent")]
    offset: Option<i64>,
    #[property(input(default = "hello"))]
    #[serde(default = "some_greeting")]
    note: Option<String>,
    #[property(input(default = []))]
    #[serde(default = "some_nothing")]
    more: Option<Vec<String>>,
}

#[test]
fn equal_defaults_build() {
    assert_eq!(schema_of::<Defaults>().properties().len(), 9);
    let empty: Defaults = serde_json::from_value(json!({})).unwrap();
    assert_eq!(
        empty,
        Defaults {
            count: 5,
            text: "hello".to_owned(),
            tags: Vec::new(),
            ratio: 0.5,
            limit: Some(1e300),
            active: Some(true),
            offset: None,
            note: Some("hello".to_owned()),
            more: Some(Vec::new()),
        }
    );
}

#[derive(Schema, Deserialize)]
#[expect(dead_code, reason = "only the schema is read")]
struct Different {
    #[property(input(default = 6))]
    #[serde(default = "five")]
    count: u32,
}

#[derive(Schema, Deserialize)]
#[serde(tag = "kind", content = "value")]
#[expect(dead_code, reason = "only the schema is read")]
enum DifferentVariant {
    Empty,
    Text {
        #[property(input(default = "bye"))]
        #[serde(default = "greeting")]
        text: String,
    },
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Holder {
    rows: Vec<Different>,
}

#[test]
fn a_serde_default_that_differs_from_the_form_does_not_build() {
    assert_eq!(build_error::<Different>(), "derive.default_mismatch");
    assert_eq!(build_error::<DifferentVariant>(), "derive.default_mismatch");
    assert_eq!(build_error::<Holder>(), "derive.default_mismatch");
}
