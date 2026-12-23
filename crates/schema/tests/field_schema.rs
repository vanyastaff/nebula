use nebula_schema::{
    AuthoredValue, BooleanWidget, ExpressionMode, NumberWidget, Property, RequiredMode, Schema,
    SecretWidget, SelectWidget, StringWidget, Transformer, ValidSchema, VisibilityMode, field_key,
};
use serde_json::json;

fn raw_schema(fields: impl IntoIterator<Item = Property>) -> Schema {
    let fields: Vec<Property> = fields.into_iter().collect();
    serde_json::from_value(json!({ "fields": fields })).expect("raw schema from field list")
}

#[test]
fn builds_typed_fields_with_rules() {
    let field = Property::string(field_key!("name"))
        .label("Name")
        .required()
        .min_length(2)
        .max_length(32)
        .into_property();

    assert_eq!(field.key().as_str(), "name");
    assert_eq!(field.rules().len(), 2);
    assert!(matches!(field.required(), RequiredMode::Always));
}

#[test]
fn supports_select_and_number_builders() {
    let select = Property::select(field_key!("mode"))
        .widget(SelectWidget::Combobox)
        .option("a", "Option A")
        .multiple()
        .searchable()
        .into_property();

    let number = Property::number(field_key!("retries"))
        .integer()
        .widget(NumberWidget::Stepper)
        .min(0)
        .max(10)
        .into_property();

    assert_eq!(select.key().as_str(), "mode");
    assert_eq!(number.key().as_str(), "retries");
}

#[test]
fn try_field_constructors_reject_invalid_keys() {
    let err = Property::try_string("bad-key").expect_err("invalid key should fail");
    assert_eq!(err.code(), "invalid_key");
    assert!(Property::try_dynamic(" also bad ").is_err());
}

#[test]
fn try_field_constructors_accept_valid_keys() {
    let string = Property::try_string("name").expect("valid key");
    let select = Property::try_select("mode").expect("valid key");
    assert_eq!(string.key().as_str(), "name");
    assert_eq!(select.key().as_str(), "mode");
}

#[test]
fn schema_add_and_find_work() {
    let schema = raw_schema(vec![
        Property::string(field_key!("name"))
            .widget(StringWidget::Plain)
            .into(),
        Property::secret(field_key!("api_key"))
            .widget(SecretWidget::Plain)
            .into(),
        Property::boolean(field_key!("enabled"))
            .widget(BooleanWidget::Toggle)
            .into(),
    ]);

    assert_eq!(schema.len(), 3);
    assert!(!schema.is_empty());
    assert!(schema.find_property("api_key").is_some());
    assert!(schema.find_property("missing").is_none());
}

#[test]
fn schema_builder_rejects_duplicate_key() {
    let result = Schema::builder()
        .property(Property::string(field_key!("name")).min_length(2))
        .property(Property::string(field_key!("name")).min_length(10))
        .build();

    let err = result.expect_err("duplicate key should cause build to fail");
    assert!(err.errors().any(|e| e.code() == "duplicate_key"));
}

#[test]
fn serde_roundtrip_field_and_schema() {
    let schema = raw_schema(vec![
        Property::string(field_key!("username"))
            .visible_when(
                nebula_validator::Rule::predicate(
                    nebula_validator::Predicate::eq("enabled", json!(true)).unwrap(),
                )
                .expect("bounded visibility rule"),
            )
            .required()
            .into(),
    ]);

    let encoded = serde_json::to_value(&schema).expect("schema serializes");
    let decoded: Schema = serde_json::from_value(encoded).expect("schema deserializes");
    let field = decoded.find_property("username").expect("field exists");

    assert!(matches!(field.visible(), VisibilityMode::When(_)));
    assert!(matches!(field.required(), RequiredMode::Always));
}

#[test]
fn validate_reports_missing_required() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("username")).required())
        .build()
        .expect("valid schema");
    let values = AuthoredValue::object();
    let report = schema.validate(values).unwrap_err();

    assert!(report.has_errors());
    assert_eq!(report.errors().count(), 1);
    assert!(report.errors().any(|e| e.path().to_string() == "/username"));
    assert!(report.errors().any(|e| e.code() == "required"));
}

#[test]
fn validate_applies_requiredness_and_rules_independently_of_visibility() {
    let schema = Schema::builder()
        .property(Property::boolean(field_key!("enabled")).required())
        .property(
            Property::string(field_key!("api_key"))
                .visible_when(
                    nebula_validator::Rule::predicate(
                        nebula_validator::Predicate::eq("enabled", json!(true)).unwrap(),
                    )
                    .expect("bounded visibility rule"),
                )
                .required()
                .min_length(5),
        )
        .build()
        .expect("valid schema");

    let mut values = AuthoredValue::object();
    values
        .insert(
            ("enabled").to_string(),
            AuthoredValue::from_template_json(json!(false)).unwrap(),
        )
        .expect("test-only known-good key");
    let report = schema.validate(values.clone()).unwrap_err();
    assert!(
        report
            .errors()
            .any(|error| error.code() == "required" && error.path().to_string() == "/api_key")
    );

    values
        .insert(
            "api_key".to_string(),
            AuthoredValue::from_data(json!("abc")).unwrap(),
        )
        .unwrap();
    let report = schema.validate(values.clone()).unwrap_err();
    assert!(
        report
            .errors()
            .any(|error| error.path().to_string() == "/api_key")
    );

    values
        .insert(
            ("enabled").to_string(),
            AuthoredValue::from_template_json(json!(true)).unwrap(),
        )
        .expect("test-only known-good key");
    values
        .insert(
            ("api_key").to_string(),
            AuthoredValue::from_template_json(json!("abc")).unwrap(),
        )
        .expect("test-only known-good key");
    let report = schema.validate(values.clone()).unwrap_err();
    assert!(report.has_errors());
    assert!(report.errors().any(|e| e.path().to_string() == "/api_key"));
}

#[test]
fn validate_enforces_scalar_type_mismatches() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("name")).required())
        .property(Property::number(field_key!("retries")).required())
        .property(Property::boolean(field_key!("enabled")).required())
        .build()
        .expect("valid schema");
    let mut values = AuthoredValue::object();
    values
        .insert(
            ("name").to_string(),
            AuthoredValue::from_template_json(json!(123)).unwrap(),
        )
        .expect("test-only known-good key");
    values
        .insert(
            ("retries").to_string(),
            AuthoredValue::from_template_json(json!("bad")).unwrap(),
        )
        .expect("test-only known-good key");
    values
        .insert(
            ("enabled").to_string(),
            AuthoredValue::from_template_json(json!("true")).unwrap(),
        )
        .expect("test-only known-good key");

    let report = schema.validate(values.clone()).unwrap_err();
    assert!(report.has_errors());
    assert!(
        report
            .errors()
            .any(|e| e.path().to_string() == "/name" && e.code() == "type_mismatch")
    );
    assert!(
        report
            .errors()
            .any(|e| e.path().to_string() == "/retries" && e.code() == "type_mismatch")
    );
    assert!(
        report
            .errors()
            .any(|e| e.path().to_string() == "/enabled" && e.code() == "type_mismatch")
    );
}

#[test]
fn validate_applies_transformers_before_rules() {
    let schema = Schema::builder()
        .property(
            Property::string(field_key!("api_key"))
                .with_transformer(Transformer::Trim)
                .with_rule(nebula_validator::Rule::max_length(6)),
        )
        .build()
        .expect("valid schema");
    let mut values = AuthoredValue::object();
    values
        .insert(
            ("api_key").to_string(),
            AuthoredValue::from_template_json(json!("  SECRET  ")).unwrap(),
        )
        .expect("test-only known-good key");

    assert!(schema.validate(values.clone()).is_ok());
}

#[test]
fn validate_enforces_file_value_shape() {
    let schema = Schema::builder()
        .property(Property::file(field_key!("single")).required())
        .property(Property::file(field_key!("many")).multiple().required())
        .build()
        .expect("valid schema");
    let mut values = AuthoredValue::object();
    values
        .insert(
            ("single").to_string(),
            AuthoredValue::from_template_json(json!(true)).unwrap(),
        )
        .expect("test-only known-good key");
    values
        .insert(
            ("many").to_string(),
            AuthoredValue::from_template_json(json!(["https://example.com/a.txt", "a.txt", 42]))
                .unwrap(),
        )
        .expect("test-only known-good key");

    let report = schema.validate(values.clone()).unwrap_err();
    assert!(report.has_errors());
    assert!(
        report
            .errors()
            .any(|e| e.path().to_string() == "/single" && e.code() == "type_mismatch")
    );
    for path in ["/many/1", "/many/2"] {
        assert!(
            report
                .errors()
                .any(|e| e.path().to_string() == path && e.code() == "type_mismatch"),
            "{path}"
        );
    }
    assert!(!report.errors().any(|e| e.path().to_string() == "/many/0"));
}

#[test]
fn serde_roundtrip_supports_all_field_variants() {
    use nebula_schema::InputHint;

    let schema = raw_schema(vec![
        Property::string(field_key!("s")).into(),
        Property::secret(field_key!("sec")).into(),
        Property::number(field_key!("n")).into(),
        Property::boolean(field_key!("b")).into(),
        Property::select(field_key!("sel")).option("a", "A").into(),
        Property::object(field_key!("obj"))
            .property(Property::string(field_key!("child")))
            .into(),
        Property::list(field_key!("list"))
            .item(Property::string(field_key!("item")))
            .into(),
        Property::mode(field_key!("mode"))
            .variant("simple", "Simple", Property::string(field_key!("payload")))
            .into(),
        Property::code(field_key!("code")).into(),
        // Date/DateTime/Time/Color → StringField with hint (replaces removed variants)
        Property::string(field_key!("date"))
            .hint(InputHint::Date)
            .into(),
        Property::string(field_key!("datetime"))
            .hint(InputHint::DateTime)
            .into(),
        Property::string(field_key!("time"))
            .hint(InputHint::Time)
            .into(),
        Property::string(field_key!("color_field"))
            .hint(InputHint::Color)
            .into(),
        Property::file(field_key!("file")).into(),
        // Hidden → visible(Never) on any field
        Property::string(field_key!("hidden_field"))
            .visible(VisibilityMode::Never)
            .into(),
        Property::json(field_key!("json")).into(),
        Property::dynamic(field_key!("dynamic")).into(),
        Property::notice(field_key!("notice")).into(),
    ]);

    let encoded = serde_json::to_value(&schema).expect("serialize full variant schema");
    let decoded: Schema = serde_json::from_value(encoded).expect("deserialize full variant schema");

    // The 5 removed variants are represented as string fields with hints.
    assert_eq!(decoded.len(), 18);
    assert!(decoded.find_property("notice").is_some());
}

// ── Forward-compatible `Property::Unknown` preservation ─────────────────────────
//
// A field document a *newer* writer produced may carry a `type` this version
// does not know. Rather than failing the whole read, the unrecognized field is
// preserved as `Property::Unknown` — every key and value is kept (object key order
// is normalized by the wire backend), while the shared `key`/`visible`/`required`
// are recovered so the editor can still place it.

/// A field of a future kind (`richtext`) with a novel `toolbar` key this version
/// has never seen. `visible`/`required` use the real internally-tagged wire shape.
fn future_field_json() -> serde_json::Value {
    json!({
        "type": "richtext",
        "key": "bio",
        "label": "Biography",
        "visible": { "kind": "never" },
        "required": { "kind": "always" },
        "toolbar": ["bold", "italic"]
    })
}

#[test]
fn unknown_field_type_round_trips_structurally() {
    let original = future_field_json();
    let field: Property =
        serde_json::from_value(original.clone()).expect("an unrecognized type deserializes");
    assert!(
        matches!(field, Property::Unknown(_)),
        "an unrecognized `type` must deserialize to Property::Unknown, got {field:?}"
    );

    // Every key and value survives (incl. the novel `toolbar`); compared as JSON
    // `Value`, which proves structural losslessness (key order is not retained —
    // serde_json normalizes it — so this is not a byte-for-byte claim).
    let reserialized = serde_json::to_value(&field).expect("Unknown re-serializes");
    assert_eq!(
        reserialized, original,
        "every key and value of the raw object must round-trip"
    );
}

/// `computed` was a kind before wire version 3; a document that has one stays readable.
#[test]
fn a_removed_kind_is_preserved_as_unknown() {
    let original = json!({"type": "computed", "key": "total", "returns": "number"});
    let field: Property = serde_json::from_value(original.clone()).unwrap();
    assert!(matches!(field, Property::Unknown(_)));
    assert_eq!(serde_json::to_value(&field).unwrap(), original);
}

#[test]
fn unknown_field_recovers_shared_fields_and_is_opaque() {
    let field: Property = serde_json::from_value(future_field_json()).expect("deserializes");

    // Recovered so the editor can place and toggle the field.
    assert_eq!(field.key().as_str(), "bio");
    assert!(matches!(field.visible(), VisibilityMode::Never));
    assert!(matches!(field.required(), RequiredMode::Always));

    // Opaque: this version understands none of its value contract.
    assert_eq!(field.type_name(), "unknown");
    assert!(field.rules().is_empty(), "no rules are understood");
    assert!(
        field.transformers().is_empty(),
        "no transformers are understood"
    );
    assert!(field.default().is_none(), "no default is recovered");
    assert!(
        matches!(field.expression(), ExpressionMode::Forbidden),
        "expressions cannot be evaluated in an opaque field"
    );
}

#[test]
fn unknown_field_accessors_expose_real_kind_and_raw() {
    let field: Property = serde_json::from_value(future_field_json()).expect("deserializes");

    // `type_name()` collapses to "unknown"; `unknown_type()` keeps the real kind.
    assert_eq!(
        field.unknown_type(),
        Some("richtext"),
        "the real future kind is exposed for migration, not the literal 'unknown'"
    );
    let raw = field
        .raw_object()
        .expect("an Unknown field exposes its raw object");
    assert_eq!(
        raw.get("toolbar"),
        Some(&json!(["bold", "italic"])),
        "novel keys remain readable so a migration can interpret them"
    );

    // Known variants return `None` from both accessors.
    let known = Property::string(field_key!("name")).into_property();
    assert!(known.unknown_type().is_none());
    assert!(known.raw_object().is_none());
}

#[test]
fn unknown_field_without_valid_key_is_a_hard_error() {
    // The key is the field's identity; without it the schema's keyed map would be
    // corrupt and the editor could not place the field — so a missing/invalid key
    // is a hard error even on the forward-compat path.
    let missing_key = json!({ "type": "richtext", "label": "no key" });
    let err = serde_json::from_value::<Property>(missing_key).expect_err("missing key must error");
    assert!(
        err.to_string().contains("key"),
        "the error should name the missing key, got: {err}"
    );

    let invalid_key = json!({ "type": "richtext", "key": "not a valid key" });
    assert!(
        serde_json::from_value::<Property>(invalid_key).is_err(),
        "a syntactically invalid key must error"
    );
}

#[test]
fn unknown_field_with_non_string_type_reports_type_not_missing() {
    // A present-but-non-string `type` is a wrong-type error, not a missing field —
    // the diagnostic must not mislead by saying "missing field `type`".
    let non_string_type = json!({ "type": 42, "key": "bio" });
    let err = serde_json::from_value::<Property>(non_string_type)
        .expect_err("non-string type must error");
    let message = err.to_string();
    assert!(
        message.contains("string"),
        "error should say `type` must be a string, got: {message}"
    );
    assert!(
        !message.contains("missing"),
        "`type` is present (just mistyped), so it is not missing: {message}"
    );
}

#[test]
fn unknown_field_defaults_unreadable_shared_fields_yet_preserves_raw() {
    // A future `visible` shape this version cannot parse must NOT fail the read:
    // the recovered mode falls back to the default, while the true value is still
    // preserved in `raw` and round-trips.
    let original = json!({
        "type": "richtext",
        "key": "bio",
        "visible": { "kind": "some_future_mode", "threshold": 3 }
    });
    let field: Property = serde_json::from_value(original.clone())
        .expect("an unparseable `visible` must not fail the read");

    assert!(
        matches!(field.visible(), VisibilityMode::Always),
        "an unparseable `visible` falls back to the default mode"
    );
    let reserialized = serde_json::to_value(&field).expect("re-serializes");
    assert_eq!(
        reserialized, original,
        "the true `visible` value is still preserved in raw and round-trips"
    );
}

#[test]
fn known_field_type_with_bad_payload_errors_instead_of_degrading_to_unknown() {
    // A *recognized* type with a malformed body is corruption, not forward-compat;
    // it must error rather than silently become an opaque Unknown that hides the bug.
    let bad_string = json!({ "type": "string", "key": "name", "rules": "not-an-array" });
    let result = serde_json::from_value::<Property>(bad_string);
    assert!(
        result.is_err(),
        "a known type with a bad payload must error, not preserve as Unknown: {result:?}"
    );
}

#[test]
fn unknown_field_survives_full_valid_schema_build() {
    // A full `{"fields": [...]}` document carrying an Unknown field alongside a
    // known one must pass the build/lint passes and be retrievable — the
    // forward-compat acceptance path. The known field is serialized from a real
    // builder so its wire shape (hint/widget/…) is complete.
    let known = serde_json::to_value(Property::string(field_key!("name")).into_property())
        .expect("known field serializes");
    let valid: ValidSchema = serde_json::from_value(json!({
        "fields": [known, { "type": "richtext", "key": "bio", "toolbar": ["bold"] }]
    }))
    .expect("a schema document with an Unknown field builds");

    let bio = valid
        .find_property(&field_key!("bio"))
        .expect("the Unknown field is retained in the built schema");
    assert!(matches!(bio, Property::Unknown(_)));
    assert_eq!(bio.unknown_type(), Some("richtext"));
}

#[test]
fn unknown_field_cannot_admit_supplied_or_absent_values() {
    // Historical kind metadata is readable, but never an unchecked value domain.
    let valid: ValidSchema = serde_json::from_value(json!({
        "policy_version": 2,
        "fields": [{ "type": "richtext", "key": "bio", "required": { "kind": "always" } }]
    }))
    .expect("a required Unknown field builds");

    let mut values = AuthoredValue::object();
    values
        .insert(
            ("bio").to_string(),
            AuthoredValue::from_template_json(json!({ "blocks": [1, 2, 3] })).unwrap(),
        )
        .expect("test-only known-good key");
    for input in [values, AuthoredValue::object()] {
        let report = valid
            .validate(input)
            .expect_err("unsupported kinds cannot admit input");
        let errors: Vec<_> = report
            .errors()
            .map(|error| (error.code(), error.path().to_string()))
            .collect();
        assert_eq!(
            errors,
            [("schema.unsupported_property_kind", "/bio".to_owned())]
        );
    }
}

#[test]
fn unknown_field_nested_in_object_is_preserved() {
    // The recursion through Object::fields preserves a nested unknown kind. Build
    // a real object (so its own wire shape is complete), then splice an unknown
    // child into its `fields` to exercise the nested-deserialize path.
    let object = Property::object(field_key!("config"))
        .property(Property::string(field_key!("placeholder")))
        .into_property();
    let mut document = serde_json::to_value(&object).expect("object serializes");
    document["fields"] = json!([{ "type": "richtext", "key": "bio", "toolbar": ["bold"] }]);

    let field: Property = serde_json::from_value(document.clone())
        .expect("an object containing a nested unknown kind deserializes");
    assert!(matches!(field, Property::Object(_)));
    assert_eq!(
        serde_json::to_value(&field).expect("re-serializes"),
        document,
        "the nested Unknown field round-trips through its enclosing object"
    );
}
