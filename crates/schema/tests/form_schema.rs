//! The form contract: what a client reads to draw a configuration form.

use nebula_schema::{
    AuthoredValue, FORM_SCHEMA_VERSION, FieldKey, FileField, FormExportError, FormField, FormRoot,
    FormSchema, HasSchema, HasSelectOptions, ModeField, NoticeSeverity, Property, Rule,
    ScalarSchema, Schema, SelectOption, SerdeTagging, ValidSchema, VisibilityMode, field_key,
};
use nebula_validator::{Predicate, TextFormat, foundation::FieldPath};
use pretty_assertions::assert_eq;
use serde_json::{Value, json};

fn form(schema: &ValidSchema) -> Value {
    let form = schema.form().expect("schema has a form");
    let wire = serde_json::to_value(&form).expect("form serializes");
    let read: FormSchema = serde_json::from_value(wire.clone()).expect("form deserializes");
    assert_eq!(read, form, "the document must survive its own wire format");
    wire
}

fn field<'a>(form: &'a Value, key: &str) -> &'a Value {
    form["root"]["fields"]
        .as_array()
        .expect("record form")
        .iter()
        .find(|field| field["key"] == key)
        .expect("declared field")
}

fn eq(pointer: &str, value: impl Into<Value>) -> Rule {
    let path = FieldPath::from_pointer(pointer).expect("pointer");
    Rule::predicate(Predicate::Eq(path, value.into())).expect("bounded rule")
}

#[derive(serde::Deserialize, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
struct ClientKey(String);

impl nebula_schema::SecretInput for ClientKey {}

#[derive(Schema)]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Connection {
    #[property(display(label = "Mode", group = "Transport"))]
    mode: String,
    #[property(
        display(label = "Host", placeholder = "db.internal", group = "Transport"),
        validate(length(min = 1, max = 255), pattern = "^[a-z.]+$")
    )]
    host: String,
    #[property(input(default = 5432), validate(range(1..=65535)))]
    port: u16,
    #[property(
        display(visible_when(eq(field(mode), "tls"))),
        input(secret, required_when(eq(field(mode), "tls")))
    )]
    client_key: Option<ClientKey>,
}

#[test]
fn a_record_form_keeps_order_presentation_and_constraints() {
    let form = form(&Connection::schema().unwrap());
    assert_eq!(form["version"], FORM_SCHEMA_VERSION);
    assert_eq!(form["root"]["kind"], "fields");
    let keys: Vec<_> = form["root"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|field| field["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["mode", "host", "port", "client_key"]);

    assert_eq!(
        field(&form, "host"),
        &json!({
            "key": "host",
            "label": "Host",
            "placeholder": "db.internal",
            "group": "Transport",
            "visible": "always",
            "required": "always",
            "expression": "allowed",
            "constraints": {"min_length": 1, "max_length": 255, "pattern": "^[a-z.]+$"},
            "input": {"type": "string", "hint": "text", "widget": "plain"}
        })
    );
    // The type's own range is narrowed by the author's, not reported twice.
    let port = field(&form, "port");
    assert_eq!(port["constraints"], json!({"min": 1, "max": 65535}));
    assert_eq!(port["default"], 5432);
    assert_eq!(port["label"], "Port");
    assert_eq!(port.get("server_rules"), None);
}

#[test]
fn derived_conditions_reach_the_form_and_the_validator() {
    let schema = Connection::schema().unwrap();
    let form = form(&schema);
    let expected = json!({"when": {"op": "eq", "path": "/mode", "value": "tls"}});
    let key = field(&form, "client_key");
    assert_eq!(key["visible"], expected);
    assert_eq!(key["required"], expected);
    assert_eq!(key["input"], json!({"type": "secret", "widget": "plain"}));

    assert!(is_valid(
        &schema,
        json!({"mode": "plain", "host": "db", "port": 1})
    ));
    assert!(!is_valid(
        &schema,
        json!({"mode": "tls", "host": "db", "port": 1})
    ));
}

fn is_valid(schema: &ValidSchema, value: Value) -> bool {
    let values = schema.values_from_wire(value).expect("wire shape");
    schema.validate(values).is_ok()
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Service {
    // Same key as inside `Connection`: a condition that is not rebased would
    // silently read this one.
    mode: String,
    primary: Connection,
    replica: Option<Connection>,
}

#[test]
fn a_nested_condition_reads_its_own_record() {
    let schema = Service::schema().unwrap();
    let form = form(&schema);
    for parent in ["primary", "replica"] {
        let nested = field(&form, parent)["input"]["fields"].as_array().unwrap();
        let key = nested.iter().find(|f| f["key"] == "client_key").unwrap();
        assert_eq!(key["visible"]["when"]["path"], format!("/{parent}/mode"));
    }

    let service = |outer: &str, inner: &str| json!({"mode": outer, "primary": {"mode": inner, "host": "db", "port": 1}});
    assert!(is_valid(&schema, service("tls", "plain")));
    assert!(!is_valid(&schema, service("plain", "tls")));
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Fleet {
    service: Service,
}

#[test]
fn conditions_follow_every_level_of_nesting() {
    let form = form(&Fleet::schema().unwrap());
    let service = field(&form, "service")["input"]["fields"]
        .as_array()
        .unwrap();
    let primary = service.iter().find(|f| f["key"] == "primary").unwrap();
    let fields = primary["input"]["fields"].as_array().unwrap();
    let key = fields.iter().find(|f| f["key"] == "client_key").unwrap();
    assert_eq!(key["visible"]["when"]["path"], "/service/primary/mode");
}

#[derive(Schema)]
#[serde(rename_all = "snake_case")]
#[expect(dead_code, reason = "only the derived schema is inspected")]
enum Auth {
    None,
    Tls(Connection),
    Token {
        kind: String,
        #[property(display(visible_when(ne(field(kind), "anonymous"))))]
        token: Option<String>,
    },
}

#[derive(Schema)]
#[serde(tag = "type", content = "data")]
#[expect(dead_code, reason = "only the derived schema is inspected")]
enum TaggedAuth {
    Tls(Connection),
}

fn payload_field<'a>(variant: &'a Value, key: &str) -> &'a Value {
    variant["payload"]["input"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["key"] == key)
        .unwrap()
}

#[test]
fn a_union_form_addresses_the_submitted_shape() {
    let schema = Auth::schema().unwrap();
    let external = form(&schema);
    assert_eq!(external["root"]["kind"], "choice");
    assert_eq!(external["root"]["tagging"], "external");
    let variants = external["root"]["variants"].as_array().unwrap();
    assert_eq!(variants[0], json!({"key": "none", "label": "None"}));
    assert_eq!(
        payload_field(&variants[1], "client_key")["visible"]["when"]["path"],
        "/tls/mode"
    );
    assert_eq!(
        payload_field(&variants[2], "token")["visible"]["when"]["path"],
        "/token/kind"
    );
    assert!(is_valid(
        &schema,
        json!({"tls": {"mode": "plain", "host": "db", "port": 1}})
    ));
    assert!(!is_valid(
        &schema,
        json!({"tls": {"mode": "tls", "host": "db", "port": 1}})
    ));

    let adjacent = form(&TaggedAuth::schema().unwrap());
    assert_eq!(
        adjacent["root"]["tagging"],
        json!({"adjacent": {"tag": "type", "content": "data"}})
    );
    assert_eq!(
        payload_field(&adjacent["root"]["variants"][0], "client_key")["visible"]["when"]["path"],
        "/data/mode"
    );
}

#[derive(Schema)]
#[schema(condition(custom, eq(field(preset), "custom")))]
#[expect(dead_code, reason = "only the derived schema is inspected")]
struct Named {
    #[serde(rename = "presetName")]
    preset: String,
    #[property(
        display(visible_when(all(condition(custom), not(is_true(field(simple)))))),
        input(required_when(condition(custom)))
    )]
    body: Option<String>,
    simple: Option<bool>,
}

#[test]
fn named_conditions_use_the_wire_keys() {
    let form = form(&Named::schema().unwrap());
    let custom = json!({"op": "eq", "path": "/presetName", "value": "custom"});
    let body = field(&form, "body");
    assert_eq!(body["required"], json!({"when": custom}));
    assert_eq!(
        body["visible"],
        json!({"when": {"op": "all", "conditions": [
            custom,
            {"op": "not", "condition": {"op": "is_true", "path": "/simple"}}
        ]}})
    );
}

#[test]
fn secrets_never_leave_the_schema_through_a_form() {
    const CANARY: &str = "canary-secret";
    let schema = Schema::builder()
        .property(
            Property::object(field_key!("auth"))
                .property(Property::string(field_key!("user")))
                .property(
                    Property::secret(field_key!("password"))
                        .with_rule(Rule::one_of([CANARY]).unwrap()),
                ),
        )
        .build()
        .unwrap();
    let form = form(&schema);
    assert!(!form.to_string().contains(CANARY));
    let password = &field(&form, "auth")["input"]["fields"][1];
    assert_eq!(password["server_rules"], true);
}

#[test]
fn rules_a_client_cannot_check_are_announced() {
    let either = Rule::any([Rule::min_length(3), Rule::email()]).unwrap();
    let schema = Schema::builder()
        .property(Property::string(field_key!("code")).with_rule(either))
        .root_rule(Rule::min_length(1))
        .build()
        .unwrap();
    let form = form(&schema);
    assert_eq!(form["server_rules"], true);
    assert_eq!(form.get("rules"), None);
    assert_eq!(field(&form, "code")["server_rules"], true);
    assert_eq!(field(&form, "code").get("constraints"), None);
}

/// The rule under every key, on a field that it can stand on.
fn field_with_rule(key: &str) -> Property {
    let rule = |operand: Value| -> Rule {
        serde_json::from_value(json!({ key: operand })).unwrap_or_else(|e| panic!("{key}: {e}"))
    };
    let text = |rule| Property::string(field_key!("value")).with_rule(rule).into();
    let number = |rule| Property::number(field_key!("value")).with_rule(rule).into();
    let list = |rule| {
        let id = Property::string(field_key!("id"));
        Property::list(field_key!("value"))
            .item(Property::object(field_key!("item")).property(id))
            .with_rule(rule)
            .into()
    };
    match key {
        "min_length" | "max_length" | "max_bytes" => text(rule(json!(3))),
        "format" => text(rule(json!("date"))),
        "pattern" => text(rule(json!("^a"))),
        "min" | "max" | "greater_than" | "less_than" => number(rule(json!(3))),
        "one_of" => text(rule(json!(["a", "b"]))),
        "min_items" | "max_items" => list(rule(json!(3))),
        "unique_by" => list(rule(json!("/id"))),
        "email" => text(Rule::email()),
        "url" => text(Rule::url()),
        "eq" | "ne" => text(rule(json!(["/text", "a"]))),
        "gt" | "gte" | "lt" | "lte" => text(rule(json!(["/number", 1]))),
        "is_true" | "is_false" => text(rule(json!("/flag"))),
        "set" | "empty" => text(rule(json!("/text"))),
        "contains" => text(rule(json!(["/texts", "a"]))),
        "matches" => text(rule(json!(["/text", "^a"]))),
        "in" => text(rule(json!(["/text", ["a", "b"]]))),
        "at_least_one" | "exactly_one" | "at_most_one" => text(rule(json!(["/text", "/number"]))),
        "before" | "ordered" => text(rule(json!(["/number", "/other_number"]))),
        "all" | "any" => text(rule(json!([{"set": "/text"}, {"is_true": "/flag"}]))),
        "not" => text(rule(json!({"set": "/text"}))),
        "described" => text(rule(json!([{"set": "/text"}, "Fill the text"]))),
        other => panic!("the form does not say how it describes the rule `{other}`"),
    }
}

/// A rule that the form cannot describe is fine for one author's rule and a gap
/// for a kind of rule: every client would learn of it only from a refusal.
#[test]
fn the_form_describes_every_kind_of_rule() {
    for key in Rule::wire_keys() {
        let schema = Schema::builder()
            .property(field_with_rule(key))
            .property(Property::string(field_key!("text")))
            .property(Property::number(field_key!("number")))
            .property(Property::number(field_key!("other_number")))
            .property(Property::boolean(field_key!("flag")))
            .property(
                Property::list(field_key!("texts")).item(Property::string(field_key!("item"))),
            )
            .build()
            .unwrap_or_else(|report| panic!("{key}: {report}"));
        let form = form(&schema);
        let value = field(&form, "value");
        assert_eq!(value.get("server_rules"), None, "{key}");
        assert!(
            value.get("constraints").is_some() || value.get("rules").is_some(),
            "{key}: {value}"
        );
    }
}

#[test]
fn the_form_names_every_text_format() {
    for &format in TextFormat::ALL {
        let schema = Schema::builder()
            .property(Property::string(field_key!("value")).with_rule(Rule::format(format)))
            .build()
            .unwrap();
        let form = form(&schema);
        assert_eq!(
            field(&form, "value").get("server_rules"),
            None,
            "{format:?}"
        );
    }
}

#[test]
fn a_mode_payload_uses_the_envelope_address() {
    let schema = Schema::builder()
        .property(
            Property::mode(field_key!("auth"))
                .variant_empty("none", "No auth")
                .variant(
                    "basic",
                    "Basic",
                    Property::object(field_key!("payload"))
                        .property(Property::string(field_key!("realm")))
                        .property(
                            Property::string(field_key!("user"))
                                .visible_when(eq("/auth/value/realm", "main")),
                        ),
                )
                .default_variant("none"),
        )
        .build()
        .unwrap();
    let form = form(&schema);
    let input = &field(&form, "auth")["input"];
    assert_eq!(input["type"], "mode");
    assert_eq!(input["default_variant"], "none");
    assert_eq!(
        input["variants"][0],
        json!({"key": "none", "label": "No auth"})
    );
    let user = payload_field(&input["variants"][1], "user");
    assert_eq!(user["visible"]["when"]["path"], "/auth/value/realm");
}

#[test]
fn an_option_source_names_its_dependencies_by_value_address() {
    let schema = Schema::builder()
        .property(
            Property::object(field_key!("base")).property(Property::string(field_key!("region"))),
        )
        .property(
            Property::select(field_key!("table"))
                .loader("tables")
                .depends_on(nebula_schema::FieldPath::parse("base.region").unwrap()),
        )
        .build()
        .unwrap();
    assert_eq!(
        field(&form(&schema), "table")["input"]["source"],
        json!({"loader": "tables", "depends_on": ["/base/region"]})
    );
}

#[test]
fn roots_without_fields_have_their_own_shape() {
    assert_eq!(form(&ValidSchema::any())["root"], json!({"kind": "any"}));
    assert_eq!(
        form(&ValidSchema::scalar(ScalarSchema::null()).unwrap())["root"],
        json!({"kind": "none"})
    );
    let integer = ScalarSchema::integer(1, 9).unwrap();
    assert_eq!(
        form(&ValidSchema::scalar(integer).unwrap())["root"],
        json!({"kind": "value", "scalar": "integer", "constraints": {"min": 1, "max": 9}})
    );
}

#[test]
fn an_unknown_property_kind_has_no_form() {
    let current = Schema::builder()
        .property(Property::string(field_key!("known")))
        .build()
        .unwrap();
    let mut wire = serde_json::to_value(&current).unwrap();
    wire["fields"][0]["type"] = json!("hologram");
    let schema: ValidSchema = serde_json::from_value(wire).unwrap();
    assert!(matches!(
        schema.form(),
        Err(FormExportError::UnsupportedSchema(_))
    ));
}

enum Region {}

impl HasSelectOptions for Region {
    fn select_options() -> Vec<SelectOption> {
        vec![SelectOption::new("eu", "Europe").with_description("Frankfurt")]
    }
}

#[test]
fn select_options_keep_labels_and_descriptions() {
    let schema = Schema::builder()
        .property(
            Property::select(FieldKey::new("region").unwrap())
                .extend_options(Region::select_options()),
        )
        .build()
        .unwrap();
    let form = schema.form().unwrap();
    let FormRoot::Fields { fields } = &form.root else {
        panic!("record form");
    };
    let [FormField { input, .. }] = fields.as_slice() else {
        panic!("one field");
    };
    assert_eq!(
        serde_json::to_value(input).unwrap()["options"],
        json!([{"value": "eu", "label": "Europe", "description": "Frankfurt"}])
    );
}

#[test]
fn a_literal_only_form_offers_no_expression_at_any_depth() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "schema-only fixture")]
    struct Header {
        name: String,
    }
    #[derive(Schema)]
    #[expect(dead_code, reason = "schema-only fixture")]
    struct Target {
        url: String,
        headers: Vec<Header>,
        fallback: Header,
    }
    #[derive(Schema)]
    #[expect(dead_code, reason = "schema-only fixture")]
    enum Destination {
        Http(Target),
        Discard,
    }

    let offers = |form: FormSchema| {
        serde_json::to_string(&form)
            .unwrap()
            .matches(r#""expression":"allowed""#)
            .count()
    };
    for schema in [Target::schema().unwrap(), Destination::schema().unwrap()] {
        let form = schema.form().unwrap();
        assert!(offers(form.clone()) > 0);
        assert_eq!(offers(form.literal_only()), 0);
    }
}

#[test]
fn a_json_field_takes_any_value() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "declares the fields")]
    struct Input {
        payload: Value,
        extra: Option<Value>,
    }

    let schema = Input::schema().expect("schema");

    let form = form(&schema);
    assert_eq!(
        field(&form, "payload")["input"],
        json!({"type": "json"}),
        "a derived JSON value has no loader to wait for"
    );
    for value in [json!(1), json!("text"), json!([1, {}]), json!({"a": 1})] {
        assert!(is_valid(&schema, json!({"payload": value})), "{value}");
    }
    assert!(is_valid(&schema, json!({"payload": 1, "extra": null})));
    assert!(
        !is_valid(&schema, json!({"payload": null})),
        "required means a value other than null"
    );
}

#[test]
fn a_notice_shows_its_severity_and_asks_for_no_value() {
    let schema = Schema::builder()
        .property(
            Property::notice(field_key!("warning"))
                .description("Existing rows will be replaced.")
                .severity(NoticeSeverity::Danger),
        )
        .build()
        .unwrap();
    let form = form(&schema);
    let notice = field(&form, "warning");
    assert_eq!(
        notice["input"],
        json!({"type": "notice", "severity": "danger"})
    );
    assert_eq!(notice["required"], "never");
}

#[test]
fn a_rule_on_the_whole_choice_is_announced() {
    let auth = |mode: ModeField| {
        let mode = mode.variant(
            "token",
            "Token",
            Property::string(FieldKey::new("token").unwrap()),
        );
        form(&ValidSchema::union(mode, SerdeTagging::External).unwrap())
    };
    let plain = Property::mode(field_key!("auth"));
    let ruled = plain.clone().with_rule(eq("/auth/value", "x"));
    assert_eq!(auth(plain).get("server_rules"), None);
    assert_eq!(auth(ruled)["server_rules"], true);
}

#[test]
fn a_dependency_reaches_through_nested_lists() {
    let cell =
        Property::object(field_key!("cell")).property(Property::string(field_key!("region")));
    let schema = Schema::builder()
        .property(
            Property::list(field_key!("matrix")).item(Property::list(field_key!("row")).item(cell)),
        )
        .property(
            Property::select(field_key!("table"))
                .loader("tables")
                .depends_on(nebula_schema::FieldPath::parse("matrix[0][0].region").unwrap()),
        )
        .build()
        .unwrap();
    assert_eq!(
        field(&form(&schema), "table")["input"]["source"]["depends_on"],
        json!(["/matrix/0/0/region"])
    );
}

#[test]
fn accepted_values_that_contain_a_secret_are_withheld() {
    const CANARY: &str = "sk-live-canary";
    let secret = || Property::secret(field_key!("token"));
    let schema = Schema::builder()
        .property(
            Property::object(field_key!("auth"))
                .property(secret())
                .with_rule(Rule::one_of([json!({"token": CANARY})]).unwrap()),
        )
        .property(
            Property::list(field_key!("tokens"))
                .item(secret())
                .with_rule(Rule::one_of([json!([CANARY])]).unwrap()),
        )
        .build()
        .expect("schema");

    let form = form(&schema);
    assert!(!form.to_string().contains(CANARY));
    for key in ["auth", "tokens"] {
        assert_eq!(field(&form, key)["server_rules"], true, "{key}");
    }
}

#[test]
fn a_condition_never_publishes_a_value_that_contains_a_secret() {
    let conditional = |rule: Rule| {
        Schema::builder()
            .property(
                Property::mode(field_key!("auth")).variant(
                    "bearer",
                    "Bearer",
                    Property::object(field_key!("bearer"))
                        .property(Property::secret(field_key!("token")).required()),
                ),
            )
            .property(Property::string(field_key!("region")).visible_when(rule))
            .build()
            .expect("schema")
    };

    for (pointer, value) in [
        (
            "/auth",
            json!({"mode": "bearer", "value": {"token": "canary"}}),
        ),
        ("/auth/value", json!({"token": "canary"})),
    ] {
        let error = conditional(eq(pointer, value)).form().unwrap_err();
        assert!(
            matches!(&error, FormExportError::SecretComparison { field } if field == "region"),
            "{pointer}: {error}"
        );
        assert!(!format!("{error} {error:?}").contains("canary"));
    }
    form(&conditional(eq("/auth/mode", "bearer")));
}

#[test]
fn the_stricter_bound_wins_beyond_float_precision() {
    let schema = Schema::builder()
        .property(
            Property::number(field_key!("offset"))
                .with_rule(Rule::min_value_f64(9_007_199_254_740_992.0).unwrap())
                .with_rule(Rule::min_value(9_007_199_254_740_993)),
        )
        .build()
        .expect("schema");

    let form = form(&schema);
    let offset = field(&form, "offset");
    assert_eq!(
        offset["constraints"]["min"],
        json!(9_007_199_254_740_993_i64)
    );
}

#[test]
fn a_hidden_field_keeps_its_requirement() {
    let schema = Schema::builder()
        .property(
            Property::string(field_key!("region"))
                .visible(VisibilityMode::Never)
                .required()
                .default(json!("eu")),
        )
        .build()
        .expect("schema");

    let form = form(&schema);
    let region = field(&form, "region");
    assert_eq!(region["visible"], "never");
    assert_eq!(region["required"], "always");
    let accepts = |value: Value| {
        let value = AuthoredValue::from_data(value).expect("literal data");
        schema.validate(value).is_ok()
    };
    assert!(accepts(json!({"region": region["default"]})));
    assert!(!accepts(json!({})));
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Header {
    #[property(display(label = "Name"))]
    name: String,
    value: Option<String>,
}

#[test]
fn a_key_value_list_shows_its_widget_and_its_unique_key() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the schema is read")]
    struct Request {
        #[property(display(widget = key_value), validate(unique_by(name)))]
        headers: Vec<Header>,
    }

    let schema = Request::schema().unwrap();
    let form = serde_json::to_value(schema.form().unwrap()).unwrap();
    let headers = &form["root"]["fields"][0];
    assert_eq!(headers["input"]["type"], "list");
    assert_eq!(headers["input"]["widget"], "key_value");
    assert_eq!(headers["constraints"], json!({"unique_by": "/name"}));
    assert_eq!(headers.get("server_rules"), None, "the form says it all");

    let check = |headers: Value| {
        let values = AuthoredValue::from_data(json!({ "headers": headers })).unwrap();
        schema.validate(values)?.resolve_data()
    };
    let rows = |names: [&str; 2]| json!([{"name": names[0], "value": "1"}, {"name": names[1]}]);
    assert!(check(rows(["a", "b"])).is_ok());
    let report = check(rows(["a", "a"])).unwrap_err();
    let error = report.errors().next().unwrap();
    assert_eq!(error.code(), "unique_by");
    assert_eq!(error.path().to_string(), "/headers");
}

#[test]
fn a_key_value_list_needs_pairs_and_a_unique_key_that_exists() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the schema is read")]
    struct Words {
        #[property(display(widget = key_value))]
        words: Vec<String>,
    }
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the schema is read")]
    struct NoSuchKey {
        #[property(validate(unique_by(title)))]
        headers: Vec<Header>,
    }
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the schema is read")]
    struct NotRecords {
        #[property(validate(unique_by(title)))]
        headers: Vec<String>,
    }

    for (report, code) in [
        (Words::schema().unwrap_err(), "widget.key_value_item"),
        (NoSuchKey::schema().unwrap_err(), "dangling_reference"),
        (NotRecords::schema().unwrap_err(), "dangling_reference"),
    ] {
        assert_eq!(report.errors().next().unwrap().code(), code);
    }
}

#[rstest::rstest]
#[case::one_file(Property::file(field_key!("upload")), false)]
#[case::several_files(Property::file(field_key!("upload")).multiple(), true)]
fn a_unique_key_may_be_a_position_in_an_item_that_is_a_list(
    #[case] item: FileField,
    #[case] builds: bool,
) {
    let uploads = Property::list(field_key!("uploads"))
        .item(item)
        .with_rule(Rule::unique_by("/0").unwrap());
    assert_eq!(Schema::builder().property(uploads).build().is_ok(), builds);
}
