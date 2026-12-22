//! `#[derive(Schema)]` on a struct whose field is a payload-carrying enum.
//!
//! The field becomes a mode, and serde is the oracle: whatever serde writes for
//! the struct is accepted, and reads back as the same value.

use nebula_schema::{
    __private::embedded_union, AuthoredValue, HasSchema, Property, RequiredMode, RootShape, Rule,
    Schema, SerdeTagging, ValidSchema, ValidationReport, field_key, schema_of,
};
use pretty_assertions::assert_eq;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
struct Basic {
    #[property(display(label = "User"))]
    user: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
enum Auth {
    #[property(display(label = "No auth"))]
    None,
    Basic(Basic),
    Header {
        name: String,
        count: u8,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
struct Request {
    url: String,
    #[property(display(label = "Authorization", group = "Security"))]
    auth: Auth,
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy_auth: Option<Auth>,
    fallbacks: Vec<Auth>,
}

fn basic() -> Auth {
    Auth::Basic(Basic {
        user: "ada".to_owned(),
        hint: None,
    })
}

fn header() -> Auth {
    Auth::Header {
        name: "x-key".to_owned(),
        count: 2,
    }
}

fn round_trip<T>(value: &T) -> T
where
    T: HasSchema + Serialize + DeserializeOwned,
{
    let wire = serde_json::to_value(value).expect("serde writes the value");
    schema_of::<T>()
        .expect("schema")
        .validate(AuthoredValue::from_data(wire).expect("literal data"))
        .expect("the schema accepts what serde wrote")
        .resolve_data()
        .expect("no expressions")
        .into_typed()
        .expect("serde reads the resolved value")
}

fn codes(schema: &ValidSchema, value: Value) -> Vec<(String, String)> {
    let outcome = AuthoredValue::from_data(value)
        .map_err(ValidationReport::from)
        .and_then(|value| schema.validate(value));
    let report = outcome.expect_err("the value is invalid");
    report
        .errors()
        .map(|error| (error.code().to_owned(), error.path().to_string()))
        .collect()
}

fn error_code<T: HasSchema>() -> (String, String) {
    let report = schema_of::<T>().expect_err("the declaration is refused");
    let error = report.errors().next().expect("one error");
    (error.code().to_owned(), error.to_string())
}

#[test]
fn serde_and_the_schema_agree_on_every_variant() {
    for auth in [Auth::None, basic(), header()] {
        for proxy_auth in [None, Some(auth.clone())] {
            let request = Request {
                url: "https://example.com".to_owned(),
                auth: auth.clone(),
                proxy_auth,
                fallbacks: vec![Auth::None, basic(), header()],
            };
            assert_eq!(round_trip(&request), request);
        }
    }
}

#[test]
fn the_field_is_a_mode_with_its_own_key_and_label() {
    let schema = schema_of::<Request>().unwrap();
    let [_, auth, proxy_auth, fallbacks] = schema.properties() else {
        panic!("four fields");
    };
    let Property::Mode(mode) = auth else {
        panic!("an enum field is a mode");
    };
    assert_eq!(mode.key.as_str(), "auth");
    assert_eq!(auth.label().unwrap(), "Authorization");
    assert_eq!(auth.required(), &RequiredMode::Always);
    assert_eq!(proxy_auth.required(), &RequiredMode::Never);
    let labels: Vec<_> = mode
        .variants
        .iter()
        .map(|variant| (variant.key.as_str(), variant.label.as_str()))
        .collect();
    assert_eq!(
        labels,
        [
            ("none", "No auth"),
            ("basic", "Basic"),
            ("header", "Header")
        ]
    );
    let Property::List(list) = fallbacks else {
        panic!("a vector is a list");
    };
    assert!(matches!(list.item.as_deref(), Some(Property::Mode(_))));
}

#[test]
fn a_wrong_choice_is_refused_at_its_own_address() {
    let schema = schema_of::<Request>().unwrap();
    let fallbacks = json!([{"mode": "none"}]);
    let request = |auth: Value| json!({"url": "u", "auth": auth, "fallbacks": fallbacks});

    let missing = codes(
        &schema,
        request(json!({"mode": "header", "value": {"name": "x"}})),
    );
    assert_eq!(
        missing,
        [("required".to_owned(), "/auth/value/count".to_owned())]
    );
    for wrong in [
        json!({"mode": "digest"}),
        json!({}),
        json!({"Basic": {"user": "ada"}}),
        json!("none"),
        json!(null),
    ] {
        let found = codes(&schema, request(wrong.clone()));
        assert!(
            found.iter().all(|(_, path)| path.starts_with("/auth")) && !found.is_empty(),
            "{wrong}: {found:?}"
        );
        let read = serde_json::from_value::<Request>(request(wrong));
        assert!(read.is_err(), "serde refuses it too");
    }
    assert_eq!(
        codes(&schema, json!({"url": "u", "fallbacks": fallbacks})),
        [("required".to_owned(), "/auth".to_owned())]
    );
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Schema)]
#[serde(tag = "mode", content = "value")]
enum Delivery {
    Message {
        format: String,
        #[property(
            display(visible_when(eq(field(format), "custom"))),
            input(required_when(eq(field(format), "custom")))
        )]
        template: Option<String>,
    },
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Schema)]
struct Channel {
    // The same key as in the payload: a condition that kept the payload's own
    // address would read this one.
    format: String,
    delivery: Delivery,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Schema)]
struct Alert {
    channel: Channel,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Schema)]
enum Step {
    Notify { channel: Channel },
}

#[test]
fn a_choice_inside_another_choice_keeps_its_conditions() {
    let schema = schema_of::<Step>().unwrap();
    let step = |format: &str| {
        let wire = json!({"Notify": {"channel": {
            "format": "plain",
            "delivery": {"mode": "Message", "value": {"format": format}},
        }}});
        schema.values_from_wire(wire).expect("external tagging")
    };
    assert!(schema.validate(step("plain")).is_ok());
    let report = schema.validate(step("custom")).unwrap_err();
    let error = report.errors().next().unwrap();
    assert_eq!(error.code(), "required");
    assert!(
        error
            .path()
            .to_string()
            .ends_with("/channel/delivery/value/template")
    );
    let form = serde_json::to_string(&schema.form().unwrap()).unwrap();
    assert!(form.contains(r#""path":"/Notify/channel/delivery/value/format""#));
}

#[derive(Deserialize, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
struct ApiToken(String);

impl nebula_schema::SecretInput for ApiToken {}

#[derive(Deserialize, Schema)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
enum Login {
    #[property(display(label = "No auth"))]
    None,
    Bearer {
        #[property(display(label = "Token"), input(secret))]
        token: ApiToken,
    },
}

#[derive(Deserialize, Schema)]
struct Session {
    login: Login,
}

#[test]
fn a_secret_in_a_choice_stays_protected() {
    const CANARY: &str = "sk-live-canary";
    let schema = schema_of::<Session>().unwrap();
    let form = serde_json::to_value(schema.form().unwrap()).unwrap();
    let bearer = &form["root"]["fields"][0]["input"]["variants"][1]["payload"];
    assert_eq!(bearer["input"]["fields"][0]["input"]["type"], "secret");

    let wire = json!({"login": {"mode": "bearer", "value": {"token": CANARY}}});
    let resolved = schema
        .validate(AuthoredValue::from_data(wire).unwrap())
        .unwrap()
        .resolve_data()
        .unwrap();
    assert!(!format!("{resolved:?}").contains(CANARY));
    let session: Session = resolved.into_typed_exposing_secrets().unwrap();
    assert!(matches!(session.login, Login::Bearer { token } if token.0 == CANARY));
}

#[test]
fn conditions_follow_the_payload_to_any_depth() {
    let channel = |format: &str| {
        json!({
            "format": "plain",
            "delivery": {"mode": "Message", "value": {"format": format}},
        })
    };
    for (schema, prefix, value) in [
        (
            schema_of::<Channel>().unwrap(),
            "",
            channel as fn(&str) -> Value,
        ),
        (schema_of::<Alert>().unwrap(), "/channel", |format| {
            json!({"channel": {
                "format": "plain",
                "delivery": {"mode": "Message", "value": {"format": format}},
            }})
        }),
    ] {
        assert_eq!(
            codes(&schema, value("custom")),
            [(
                "required".to_owned(),
                format!("{prefix}/delivery/value/template")
            )]
        );
        let accepted = AuthoredValue::from_data(value("plain")).unwrap();
        assert!(schema.validate(accepted).is_ok());

        let form = serde_json::to_string(&schema.form().unwrap()).unwrap();
        assert!(form.contains(&format!(r#""path":"{prefix}/delivery/value/format""#)));
        assert!(!form.contains("_nebula_union"));
    }
}

#[test]
fn a_list_of_choices_with_conditions_is_refused() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the derived schema is inspected")]
    struct Digest {
        deliveries: Vec<Delivery>,
    }
    assert_eq!(error_code::<Digest>().0, "schema.condition.list_item");
}

#[test]
fn another_serde_tagging_names_the_field_and_the_fix() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the derived schema is inspected")]
    enum External {
        Plain,
        Text { body: String },
    }
    #[derive(Schema)]
    #[serde(tag = "type", content = "data")]
    #[expect(dead_code, reason = "only the derived schema is inspected")]
    enum OtherKeys {
        Plain,
    }
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the derived schema is inspected")]
    struct WithExternal {
        body: External,
    }
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the derived schema is inspected")]
    struct WithOtherKeys {
        body: Option<OtherKeys>,
    }
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the derived schema is inspected")]
    struct WithList {
        body: Vec<External>,
    }

    for (code, message) in [
        error_code::<WithExternal>(),
        error_code::<WithOtherKeys>(),
        error_code::<WithList>(),
    ] {
        assert_eq!(code, "derive.unsupported_nested_tagging");
        assert!(message.contains("`body"), "{message}");
        assert!(
            message.contains(r#"#[serde(tag = "mode", content = "value")]"#),
            "{message}"
        );
    }
}

#[test]
fn rules_on_a_handwritten_union_are_kept() {
    let union = ValidSchema::union(
        Property::mode(field_key!("choice"))
            .variant_empty("a", "A")
            .variant_empty("b", "B")
            .with_rule(Rule::one_of([json!({"mode": "a"})]).unwrap()),
        SerdeTagging::Adjacent {
            tag: "mode".to_owned(),
            content: "value".to_owned(),
        },
    )
    .unwrap();
    let RootShape::Union(shape) = union.root_shape() else {
        panic!("a union");
    };
    let member = embedded_union(&field_key!("auth"), shape).unwrap();
    let schema = Schema::builder().property(member).build().unwrap();
    assert_eq!(
        codes(&schema, json!({"auth": {"mode": "b"}})),
        [("one_of".to_owned(), "/auth".to_owned())]
    );
}
