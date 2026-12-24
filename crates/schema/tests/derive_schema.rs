//! Integration tests for `#[derive(Schema)]` and `#[derive(EnumSelect)]`.

use nebula_schema::{
    AuthoredValue, BooleanWidget, EnumSelect, ExpressionMode, FieldKey, HasSchema,
    HasSelectOptions, InputHint, Property, RequiredMode, Schema, SchemaKind, SecretInput,
    SecretWidget, SelectWidget, StringWidget, ValidationError, VisibilityMode, schema_of,
};
use serde::Deserialize;
use serde_json::json;
use zeroize::{Zeroize, ZeroizeOnDrop};

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct TestSecret(String);

impl SecretInput for TestSecret {}

// ── #[derive(Schema)] ──────────────────────────────────────────────────────

#[derive(Schema)]
#[expect(dead_code, reason = "fields are exercised via HasSchema::schema")]
struct HttpInput {
    #[property(
        display(label = "URL", hint = "url"),
        validate(url, length(max = 8192))
    )]
    url: String,

    #[property(
        display(label = "Method", description = "HTTP method"),
        input(default = "GET")
    )]
    method: String,

    #[property(display(label = "Body", widget = textarea), validate(length(max = 1024)))]
    body: Option<String>,

    #[property(display(label = "Timeout (seconds)"), validate(range(1..=300)))]
    timeout: Option<u32>,

    #[property(display(label = "Verbose"), input(expressions = forbidden))]
    verbose: bool,

    #[property(display(label = "API Key"), input(secret))]
    api_key: TestSecret,
}

#[test]
fn derive_schema_matches_hand_written_schema() {
    let derived = HttpInput::schema().unwrap();
    // 6 fields declared (skip would exclude).
    assert_eq!(derived.properties().len(), 6);

    // url — required String with url + max_length.
    match &derived.properties()[0] {
        Property::String(s) => {
            assert_eq!(s.key.as_str(), "url");
            assert_eq!(s.label.as_deref(), Some("URL"));
            assert!(matches!(s.required, RequiredMode::Always));
            assert!(matches!(s.hint, InputHint::Url));
            assert!(s.rules.len() >= 2);
        },
        other => panic!("expected StringField, got {other:?}"),
    }

    // method — plain string with default "GET".
    match &derived.properties()[1] {
        Property::String(s) => {
            assert_eq!(s.key.as_str(), "method");
            assert_eq!(s.default.as_ref(), Some(&json!("GET")));
        },
        other => panic!("expected StringField, got {other:?}"),
    }

    // body — Option<String> + multiline widget.
    match &derived.properties()[2] {
        Property::String(s) => {
            assert_eq!(s.key.as_str(), "body");
            assert!(matches!(s.required, RequiredMode::Never));
            assert!(matches!(s.widget, StringWidget::Multiline));
        },
        other => panic!("expected StringField, got {other:?}"),
    }

    // timeout — Option<u32> with range.
    match &derived.properties()[3] {
        Property::Number(n) => {
            assert_eq!(n.key.as_str(), "timeout");
            assert!(n.integer);
            assert!(matches!(n.required, RequiredMode::Never));
            assert!(n.rules.len() >= 2);
        },
        other => panic!("expected NumberField, got {other:?}"),
    }

    // verbose — bool with no_expression.
    match &derived.properties()[4] {
        Property::Boolean(b) => {
            assert_eq!(b.key.as_str(), "verbose");
            assert!(matches!(b.expression, ExpressionMode::Forbidden));
        },
        other => panic!("expected BooleanField, got {other:?}"),
    }

    // api_key — secret, because input(secret) switched String → SecretField.
    match &derived.properties()[5] {
        Property::Secret(s) => {
            assert_eq!(s.key.as_str(), "api_key");
            assert!(matches!(s.required, RequiredMode::Always));
        },
        other => panic!("expected SecretField, got {other:?}"),
    }
}

#[derive(Schema)]
#[expect(dead_code, reason = "fields are exercised via HasSchema::schema")]
struct PropertyInput {
    #[property(
        display(
            label = "URL",
            description = "Endpoint",
            placeholder = "https://example.test",
            hint = "url",
            widget = text,
            group = "request"
        ),
        input(required, expressions = forbidden),
        validate(non_empty, url, length(max = 8192))
    )]
    url: String,

    #[property(display(label = "Body", widget = textarea), validate(length(max = 1024)))]
    body: Option<String>,

    #[property(display(widget = checkbox), input(expressions = forbidden))]
    enabled: bool,

    #[property(display(widget = password), input(secret, required), validate(non_empty))]
    api_key: TestSecret,

    #[property(display(hidden))]
    internal_note: Option<String>,
}

#[test]
fn property_attribute_maps_to_schema_semantics_without_ui_authority() {
    let schema = PropertyInput::schema().unwrap();
    assert_eq!(schema.properties().len(), 5);

    match &schema.properties()[0] {
        Property::String(field) => {
            assert_eq!(field.key.as_str(), "url");
            assert_eq!(field.label.as_deref(), Some("URL"));
            assert_eq!(field.description.as_deref(), Some("Endpoint"));
            assert_eq!(field.placeholder.as_deref(), Some("https://example.test"));
            assert_eq!(field.group.as_deref(), Some("request"));
            assert_eq!(field.hint, InputHint::Url);
            assert_eq!(field.widget, StringWidget::Plain);
            assert!(matches!(field.required, RequiredMode::Always));
            assert!(matches!(field.expression, ExpressionMode::Forbidden));
            assert!(
                field.rules.len() >= 3,
                "non_empty, url, and max-length rules must all survive"
            );
        },
        other => panic!("expected url StringField, got {other:?}"),
    }

    match &schema.properties()[1] {
        Property::String(field) => {
            assert_eq!(field.key.as_str(), "body");
            assert_eq!(field.widget, StringWidget::Multiline);
            assert!(matches!(field.required, RequiredMode::Never));
        },
        other => panic!("expected body StringField, got {other:?}"),
    }

    match &schema.properties()[2] {
        Property::Boolean(field) => {
            assert_eq!(field.key.as_str(), "enabled");
            assert_eq!(field.widget, BooleanWidget::Checkbox);
            assert!(matches!(field.expression, ExpressionMode::Forbidden));
        },
        other => panic!("expected BooleanField, got {other:?}"),
    }

    match &schema.properties()[3] {
        Property::Secret(field) => {
            assert_eq!(field.key.as_str(), "api_key");
            assert_eq!(field.widget, SecretWidget::Plain);
            assert!(matches!(field.required, RequiredMode::Always));
        },
        other => panic!("expected SecretField, got {other:?}"),
    }

    match &schema.properties()[4] {
        Property::String(field) => {
            assert_eq!(field.key.as_str(), "internal_note");
            assert!(matches!(field.visible, VisibilityMode::Never));
            assert!(matches!(field.required, RequiredMode::Never));
        },
        other => panic!("expected hidden StringField, got {other:?}"),
    }
}

#[test]
fn derive_schema_is_cached() {
    let a = HttpInput::schema().unwrap();
    let b = HttpInput::schema().unwrap();
    // `PartialEq` would succeed on structural equality even if the cache
    // is broken — `ptr_eq` is the actual invariant we care about.
    assert!(
        a.ptr_eq(&b),
        "derive(Schema) must cache the built schema behind a shared Arc"
    );
}

#[derive(Schema)]
#[expect(dead_code, reason = "fields exercised via derive")]
struct Tag {
    name: String,
}

#[derive(Schema)]
#[expect(dead_code, reason = "fields exercised via derive")]
struct TagList {
    tags: Vec<String>,
    owner: Option<Tag>,
}

#[test]
fn derive_handles_vec_and_nested_user_type() {
    let schema = TagList::schema().unwrap();
    assert_eq!(schema.properties().len(), 2);

    match &schema.properties()[0] {
        Property::List(l) => {
            assert_eq!(l.key.as_str(), "tags");
            assert!(l.item.is_some());
            match l.item.as_deref().unwrap() {
                Property::String(_) => {},
                other => panic!("expected String list item, got {other:?}"),
            }
        },
        other => panic!("expected ListField, got {other:?}"),
    }

    match &schema.properties()[1] {
        Property::Object(o) => {
            assert_eq!(o.key.as_str(), "owner");
            // Tag has one field (name) — inlined via user-defined object.
            assert_eq!(o.fields.len(), 1);
            assert_eq!(o.fields[0].key().as_str(), "name");
        },
        other => panic!("expected ObjectField, got {other:?}"),
    }
}

#[derive(Schema)]
#[expect(dead_code)]
struct WithSkip {
    keep: String,
    #[serde(skip)]
    _internal: u64,
}

#[test]
fn derive_respects_skip() {
    let s = WithSkip::schema().unwrap();
    assert_eq!(s.properties().len(), 1);
    assert_eq!(s.properties()[0].key().as_str(), "keep");
}

#[derive(Schema)]
#[schema(reserved("legacy_token", "v1_secret"))]
#[expect(dead_code)]
struct WithReservedKeys {
    name: String,
    enabled: bool,
}

#[test]
fn derive_reserved_keys_do_not_materialize_or_block_other_fields() {
    let s = WithReservedKeys::schema().unwrap();
    let keys: Vec<&str> = s.properties().iter().map(|f| f.key().as_str()).collect();
    // The real fields build normally — reserving unrelated keys is a no-op for them.
    assert_eq!(keys, ["name", "enabled"]);
    // The reserved keys are guard rails only: they are not materialized as fields.
    assert!(!keys.contains(&"legacy_token"));
    assert!(!keys.contains(&"v1_secret"));
}

#[derive(Schema)]
#[schema(reserved("dropped"))]
#[expect(dead_code)]
struct ReservedMatchesSkippedField {
    keep: String,
    // A skipped field has no wire key, so reserving its name is not a collision —
    // this pins the skip-before-key-collection ordering in the derive.
    #[serde(skip)]
    dropped: u64,
}

#[test]
fn derive_reserved_key_matching_a_skipped_field_is_allowed() {
    let s = ReservedMatchesSkippedField::schema().unwrap();
    let keys: Vec<&str> = s.properties().iter().map(|f| f.key().as_str()).collect();
    assert_eq!(
        keys,
        ["keep"],
        "the skipped `dropped` field never reaches the schema"
    );
}

#[derive(Schema, serde::Deserialize)]
#[schema(reserved("removed"))]
#[expect(dead_code)]
struct AliasDoesNotCollide {
    // An alias that does NOT match a reserved key is allowed — only a collision
    // is rejected, aliases are not blanket-forbidden on reserved-key structs.
    #[serde(alias = "name_old")]
    name: String,
}

#[test]
fn derive_reserved_allows_a_non_colliding_serde_alias() {
    let s = AliasDoesNotCollide::schema().unwrap();
    let keys: Vec<&str> = s.properties().iter().map(|f| f.key().as_str()).collect();
    assert_eq!(keys, ["name"]);
}

// ── #[derive(EnumSelect)] ──────────────────────────────────────────────────

#[derive(EnumSelect, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[expect(dead_code, reason = "variants exercised via derive")]
enum HttpMethod {
    Get,
    Post,
    Put,
    #[property(display(label = "HTTP DELETE"))]
    Delete,
}

#[test]
fn derive_enum_select_generates_options() {
    let options = HttpMethod::select_options();
    assert_eq!(options.len(), 4);
    assert_eq!(options[0].value, json!("get"));
    assert_eq!(options[0].label, "Get");
    assert_eq!(options[1].value, json!("post"));
    assert_eq!(options[3].value, json!("delete"));
    assert_eq!(options[3].label, "HTTP DELETE");
}

#[derive(Schema)]
#[expect(dead_code, reason = "fields exercised via HasSchema::schema")]
struct RequestLine {
    #[property(display(label = "HTTP method"), input(default = "get"))]
    method: HttpMethod,
    #[property(display(label = "Optional override"))]
    alt: Option<HttpMethod>,
    #[property(
        display(label = "Allowed", group = "limits"),
        input(default = []),
        validate(items(max = 3))
    )]
    allowed: Vec<HttpMethod>,
    #[property(display(widget = radio), input(expressions = allowed))]
    shown_as_radio: HttpMethod,
}

#[test]
fn derive_enum_select_field_becomes_select() {
    let schema = RequestLine::schema().unwrap();
    assert_eq!(schema.properties().len(), 4);

    match &schema.properties()[0] {
        Property::Select(s) => {
            assert_eq!(s.key.as_str(), "method");
            assert_eq!(s.options.len(), 4);
            assert_eq!(s.default.as_ref(), Some(&json!("get")));
            assert!(matches!(s.required, RequiredMode::Always));
        },
        other => panic!("expected SelectField for an enum, got {other:?}"),
    }

    match &schema.properties()[1] {
        Property::Select(s) => {
            assert_eq!(s.key.as_str(), "alt");
            assert_eq!(s.options.len(), 4);
            assert!(matches!(s.required, RequiredMode::Never));
        },
        other => panic!("expected SelectField for optional enum, got {other:?}"),
    }

    match &schema.properties()[2] {
        Property::Select(s) => {
            assert_eq!(s.key.as_str(), "allowed");
            assert_eq!(s.options.len(), 4);
            assert!(s.multiple);
            assert_eq!(s.default.as_ref(), Some(&json!([])));
            assert_eq!(s.group.as_deref(), Some("limits"));
            assert_eq!(s.rules.len(), 1);
        },
        other => panic!("expected SelectField for a list of an enum, got {other:?}"),
    }

    match &schema.properties()[3] {
        Property::Select(s) => {
            assert_eq!(s.options.len(), 4);
            assert_eq!(s.widget, SelectWidget::Radio);
            assert_eq!(s.expression, ExpressionMode::Allowed);
        },
        other => panic!("expected SelectField for a radio group, got {other:?}"),
    }
}

#[test]
fn a_list_of_an_enum_takes_several_answers_of_the_declared_ones() {
    let schema = RequestLine::schema().unwrap();
    let check = |allowed: serde_json::Value| {
        let values = json!({"method": "get", "shown_as_radio": "post", "allowed": allowed});
        schema
            .validate(AuthoredValue::from_data(values).unwrap())
            .map(drop)
            .map_err(|report| report.errors().next().unwrap().code().to_owned())
    };
    assert_eq!(check(json!(["get", "put"])), Ok(()));
    assert_eq!(
        check(json!(["get", "patch"])),
        Err("option.invalid".to_owned())
    );
    assert_eq!(
        check(json!(["get", "put", "post", "delete"])),
        Err("max_size".to_owned())
    );
}

/// A name for the enum, which serde writes as the enum itself.
#[derive(Schema, serde::Serialize)]
struct Verb(HttpMethod);

#[derive(Schema, serde::Serialize)]
#[expect(dead_code, reason = "exercised via HasSchema::schema")]
enum Trigger {
    Any,
    On(HttpMethod),
}

#[test]
fn an_enum_stays_a_choice_wherever_it_stands() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "exercised via HasSchema::schema")]
    struct Outer {
        verb: Verb,
    }

    let options = HttpMethod::select_options();
    let schema = Outer::schema().unwrap();
    let Property::Select(verb) = &schema.properties()[0] else {
        panic!("a newtype over an enum is a select");
    };
    assert_eq!(verb.options, options);

    let schema = Trigger::schema().unwrap();
    let Property::Mode(trigger) = &schema.properties()[0] else {
        panic!("an enum with a payload is a union");
    };
    let Property::Select(on) = trigger.variants[1].field.as_ref() else {
        panic!("the payload is a select");
    };
    assert_eq!(on.options, options);

    // As a whole value it is a text that is one of the options.
    let schema = schema_of::<HttpMethod>().unwrap();
    assert_eq!(schema.kind(), SchemaKind::Scalar);
    assert!(
        schema
            .validate(AuthoredValue::from_data(json!("put")).unwrap())
            .is_ok()
    );
    assert!(
        schema
            .validate(AuthoredValue::from_data(json!("patch")).unwrap())
            .is_err()
    );
}

#[derive(Schema)]
#[expect(dead_code)]
struct Uses {
    #[property(display(label = "Plain string"))]
    value: String,
}

#[test]
fn sanity_build_many_fields_via_derive() {
    // Confirm that `.property(Uses::schema().into())` also works via builder.
    let s = Schema::builder()
        .properties(Uses::schema().unwrap().properties().iter().cloned())
        .build()
        .expect("derived fields build into a new Schema");
    assert_eq!(s.properties().len(), 1);
}

// ── raw identifiers (keywords as field names) ──────────────────────────────

#[derive(Schema)]
#[expect(dead_code, reason = "fields exercised via HasSchema::schema")]
struct RawIdentFields {
    // `r#type` / `r#async` use Rust keywords as field names. The derive must
    // strip the raw-identifier prefix to the schema keys `type` / `async`
    // (matching serde) instead of panicking at runtime on the `#` in `r#type`.
    r#type: String,
    r#async: bool,
}

#[test]
fn derive_schema_strips_raw_identifier_prefix() {
    let schema = RawIdentFields::schema().unwrap();
    let keys: Vec<&str> = schema
        .properties()
        .iter()
        .map(|f| f.key().as_str())
        .collect();
    assert_eq!(keys, ["type", "async"]);
}

// ── serde key alignment (C1 keystone) ──────────────────────────────────────

#[derive(Schema, serde::Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct CamelConfig {
    user_name: String,
    api_key_id: String,
}

#[test]
fn derive_schema_honors_serde_rename_all_matching_wire() {
    // The schema key MUST equal serde's wire key, otherwise the validator checks a
    // field the deserializer never produces. Before this fix the keys stayed
    // `user_name` / `api_key_id` while serde emitted `userName` / `apiKeyId`.
    let schema = CamelConfig::schema().unwrap();
    let schema_keys: Vec<&str> = schema
        .properties()
        .iter()
        .map(|f| f.key().as_str())
        .collect();
    assert_eq!(schema_keys, ["userName", "apiKeyId"]);

    // Parity guard: every schema key is an actual serde wire key (order-independent
    // because serde_json sorts object keys without `preserve_order`).
    let wire = serde_json::to_value(CamelConfig::default()).expect("serializes");
    let wire_obj = wire.as_object().expect("struct serializes to an object");
    assert_eq!(schema_keys.len(), wire_obj.len());
    for key in &schema_keys {
        assert!(
            wire_obj.contains_key(*key),
            "schema key `{key}` is not a serde wire key; wire = {wire_obj:?}"
        );
    }
}

#[derive(Schema, serde::Deserialize)]
#[expect(dead_code, reason = "exercised via HasSchema::schema")]
struct RenamedField {
    #[serde(rename = "apiKey")]
    api_key: String,
}

#[test]
fn derive_schema_honors_serde_field_rename() {
    let schema = RenamedField::schema().unwrap();
    assert_eq!(schema.properties()[0].key().as_str(), "apiKey");
}

#[derive(Schema, serde::Deserialize)]
#[expect(dead_code, reason = "exercised via HasSchema::schema")]
struct WithSkipped {
    kept: String,
    #[serde(skip)]
    internal: String,
}

#[test]
fn derive_schema_drops_serde_skipped_field() {
    let schema = WithSkipped::schema().unwrap();
    let keys: Vec<&str> = schema
        .properties()
        .iter()
        .map(|f| f.key().as_str())
        .collect();
    assert_eq!(keys, ["kept"]);
}

#[derive(EnumSelect, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[expect(dead_code, reason = "variants exercised via derive")]
enum ScreamingMethod {
    GetThing,
    PutThing,
}

#[test]
fn derive_enum_select_honors_serde_rename_all() {
    let options = ScreamingMethod::select_options();
    assert_eq!(options[0].value, json!("GET_THING"));
    assert_eq!(options[1].value, json!("PUT_THING"));
}

#[derive(EnumSelect, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum AcronymRenamed {
    HTTPProxy,
}

#[test]
fn derive_enum_select_value_matches_serde_for_acronym_rename_all() {
    // serde's variant `snake_case` is naive — `_` before every capital — so
    // `HTTPProxy` becomes `h_t_t_p_proxy`, NOT `http_proxy`. The catalog
    // value must equal serde's wire name exactly or the option cannot round-trip.
    let catalog = AcronymRenamed::select_options()[0].value.clone();
    let wire = serde_json::to_value(AcronymRenamed::HTTPProxy).expect("serializes");
    assert_eq!(catalog, wire);
    assert_eq!(catalog, json!("h_t_t_p_proxy"));
}

// ── field aliases (Step 12b) ────────────────────────────────────────────────

#[derive(Schema, serde::Deserialize)]
#[expect(dead_code, reason = "exercised via HasSchema::schema")]
struct AliasedInput {
    #[serde(alias = "display_name", alias = "displayName")]
    name: String,
}

#[test]
fn derive_serde_alias_becomes_read_alias() {
    // `#[serde(alias)]` keys become read-aliases — serde deserializes them AND the
    // schema accepts them, keeping wire and schema in sync.
    let schema = AliasedInput::schema().unwrap();
    let aliases: Vec<&str> = schema.properties()[0]
        .read_aliases()
        .iter()
        .map(FieldKey::as_str)
        .collect();
    assert_eq!(aliases, ["display_name", "displayName"]);

    // Input under an alias is accepted and folded onto the canonical key.
    let valid = schema
        .validate(AuthoredValue::from_data(json!({"displayName": "Alice"})).unwrap())
        .expect("alias-keyed input must be accepted");
    assert_eq!(
        valid.values().get("name").unwrap().to_json(),
        json!("Alice")
    );
    assert!(valid.values().get("displayName").is_none());
}

#[test]
fn a_hand_written_field_emits_under_its_own_output_key() {
    let schema = Schema::builder()
        .property(
            Property::string(FieldKey::new("internal_id").unwrap())
                .emit_as("externalId")
                .unwrap(),
        )
        .build()
        .unwrap();

    // Projection emits the field under the emit_as key, not the canonical key.
    let projected = schema
        .project(&AuthoredValue::from_data(json!({"internal_id": "x1"})).unwrap())
        .unwrap();
    assert_eq!(projected["externalId"], json!("x1"));
    assert!(projected.get("internal_id").is_none());
}

#[test]
fn a_field_may_read_from_and_emit_to_one_key() {
    // Reading from and emitting to the SAME wire key on one field is round-trip
    // stable, so it must build; two fields that share a key do not.
    let schema = Schema::builder()
        .property(
            Property::string(FieldKey::new("internal").unwrap())
                .read_alias("wire")
                .unwrap()
                .emit_as("wire")
                .unwrap(),
        )
        .build()
        .unwrap();
    let field = &schema.properties()[0];
    assert_eq!(field.read_aliases()[0].as_str(), "wire");
    assert_eq!(field.emit_as().map(FieldKey::as_str), Some("wire"));
}

#[derive(Schema, serde::Deserialize)]
#[expect(
    dead_code,
    reason = "checked builder chaining is exercised through its schema"
)]
struct PatternAlias {
    #[serde(alias = "legacy")]
    #[property(validate(pattern = "^[a-z]+$"))]
    value: String,
}

#[test]
fn checked_pattern_and_alias_builders_preserve_validation() {
    let schema = PatternAlias::schema().unwrap();
    let valid = schema
        .validate(AuthoredValue::from_data(json!({"legacy": "valid"})).unwrap())
        .unwrap();
    assert_eq!(valid.values().to_json(), json!({"value": "valid"}));
    assert_eq!(valid.to_wire_json(), json!({"value": "valid"}));
    let report = schema
        .validate(AuthoredValue::from_data(json!({"legacy": "INVALID"})).unwrap())
        .unwrap_err();
    assert_eq!(report.errors().count(), 1);
    assert_eq!(report.errors().next().unwrap().code(), "invalid_format");
    assert_eq!(report.errors().next().unwrap().path().to_string(), "/value");
}

struct EmptyRecord;
nebula_schema::impl_empty_has_schema!(EmptyRecord);

#[test]
fn builtin_fallible_schemas_preserve_empty_and_any_identity() {
    let unit = schema_of::<()>().unwrap();
    let empty = nebula_schema::ValidSchema::empty();
    let explicit_empty = schema_of::<EmptyRecord>().unwrap();
    let any = schema_of::<serde_json::Value>().unwrap();
    assert_eq!(empty.kind(), SchemaKind::Record);
    assert!(empty.properties().is_empty());
    assert!(empty.ptr_eq(&explicit_empty));
    assert_eq!(any.kind(), SchemaKind::Any);
    assert!(any.ptr_eq(&schema_of::<serde_json::Value>().unwrap()));
    assert_eq!(
        unit.scalar_schema().unwrap().kind(),
        nebula_schema::ScalarKind::Null
    );
    assert_eq!(
        schema_of::<String>()
            .unwrap()
            .scalar_schema()
            .unwrap()
            .kind(),
        nebula_schema::ScalarKind::String
    );
    assert_eq!(
        schema_of::<i32>().unwrap().scalar_schema().unwrap().kind(),
        nebula_schema::ScalarKind::Integer
    );
    assert_ne!(unit, empty);
    assert_ne!(unit, any);
    assert_ne!(empty, any);
}

#[derive(Schema, serde::Deserialize)]
#[expect(dead_code, reason = "exercised via HasSchema::schema")]
struct DuplicateAlias {
    #[expect(
        clippy::duplicated_attributes,
        reason = "the duplicate alias is the case under test"
    )]
    #[serde(alias = "alt", alias = "alt")]
    name: String,
}

#[test]
fn derive_duplicate_serde_alias_is_deduped_not_rejected() {
    // serde tolerates a repeated alias on one field; the derive dedups so the
    // generated schema has exactly ONE read-alias and builds — without the dedup
    // the runtime scope_duplicate lint would reject its schema.
    let schema = DuplicateAlias::schema().unwrap();
    let aliases: Vec<&str> = schema.properties()[0]
        .read_aliases()
        .iter()
        .map(FieldKey::as_str)
        .collect();
    assert_eq!(aliases, ["alt"]);
}

// ── EnumSelect values are serde's ──────────────────────────────────────────

/// Without `rename_all` serde writes a variant's name as it stands.
#[derive(EnumSelect, serde::Serialize, Clone, Copy)]
enum PlainNames {
    SimpleVariant,
    #[serde(rename = "other")]
    AnotherOne,
}

#[test]
fn enum_select_without_rename_all_takes_the_variant_name() {
    let options = PlainNames::select_options();
    for (option, variant) in options
        .iter()
        .zip([PlainNames::SimpleVariant, PlainNames::AnotherOne])
    {
        assert_eq!(option.value, serde_json::to_value(variant).unwrap());
    }
    assert_eq!(options[0].value, json!("SimpleVariant"));
    assert_eq!(options[1].value, json!("other"));
}

/// Same enum but with `#[serde(rename_all = "snake_case")]` explicitly set:
/// catalog values and serde wire names align.
#[derive(EnumSelect, serde::Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum AlignedWithSerdeEnum {
    SimpleVariant,
    AnotherOne,
}

#[test]
fn enum_select_with_snake_case_rename_all_matches_serde_wire() {
    // With explicit `rename_all = "snake_case"` the catalog value equals serde's
    // wire representation — the round-trip is safe.
    let options = AlignedWithSerdeEnum::select_options();
    for (i, variant) in [
        AlignedWithSerdeEnum::SimpleVariant,
        AlignedWithSerdeEnum::AnotherOne,
    ]
    .iter()
    .enumerate()
    {
        let wire = serde_json::to_value(variant).expect("serializes");
        assert_eq!(
            options[i].value, wire,
            "catalog value must equal serde wire name when rename_all = snake_case is set"
        );
    }
}

// ── Defaults ───────────────────────────────────────────────────────────────

#[test]
fn a_default_is_checked_against_the_options() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "exercised via HasSchema::schema")]
    struct WrongVariant {
        #[property(input(default = "patch"))]
        method: HttpMethod,
    }
    let report = WrongVariant::schema().expect_err("the enum has no such variant");
    let codes: Vec<_> = report.errors().map(ValidationError::code).collect();
    assert_eq!(codes, ["default.type_mismatch"]);
}

#[test]
fn a_negative_default_and_a_negative_range_are_literals() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "exercised via HasSchema::schema")]
    struct Zone {
        #[property(input(default = -5), validate(range(-12..=14)))]
        offset: i32,
    }
    let schema = Zone::schema().unwrap();
    let Property::Number(offset) = &schema.properties()[0] else {
        panic!("an integer is a number field");
    };
    assert_eq!(offset.default, Some(json!(-5)));
    let check = |offset: i32| {
        let values = AuthoredValue::from_data(json!({ "offset": offset })).unwrap();
        schema.validate(values).is_ok()
    };
    assert!(check(-12) && check(14));
    assert!(!check(-13) && !check(15));
}

// ── `#[validate(..)]` belongs to the other derive ──────────────────────────

#[derive(Schema, nebula_validator::Validator)]
struct FormAndValue {
    #[property(validate(length(max = 5)))]
    #[validate(min_length = 2)]
    name: String,
}

#[test]
fn a_type_that_derives_both_keeps_the_two_sets_of_rules_apart() {
    let schema = FormAndValue::schema().unwrap();
    let form_takes = |name: &str| {
        let values = AuthoredValue::from_data(json!({ "name": name })).unwrap();
        schema.validate(values).is_ok()
    };
    let value_takes = |name: &str| {
        let name = name.to_owned();
        FormAndValue { name }.validate_fields().is_ok()
    };
    assert!(form_takes("a") && !value_takes("a"));
    assert!(!form_takes("abcdef") && value_takes("abcdef"));
}

#[derive(Schema)]
#[expect(dead_code, reason = "fields are exercised via HasSchema::schema")]
struct Keys {
    #[property(display(widget = textarea), input(secret))]
    private_key: Option<TestSecret>,
    #[property(display(widget = textarea), validate(items(max = 2), each(non_empty)))]
    certificates: Vec<String>,
}

#[test]
fn a_key_and_a_list_of_texts_have_several_lines() {
    let schema = Keys::schema().unwrap();
    let Property::Secret(private_key) = &schema.properties()[0] else {
        panic!("a secret stays one, whatever its widget");
    };
    assert_eq!(private_key.widget, SecretWidget::Multiline);

    let form = serde_json::to_value(schema.form().unwrap()).unwrap();
    let input = |place: &str| form.pointer(place).cloned().unwrap();
    assert_eq!(
        input("/root/fields/0/input"),
        json!({"type": "secret", "widget": "multiline"})
    );
    assert_eq!(input("/root/fields/1/input/widget"), "plain");
    assert_eq!(input("/root/fields/1/input/item/input/widget"), "multiline");

    // The line breaks are part of the value, the last one too.
    let data = json!({"certificates": ["-----BEGIN-----\nabc\n-----END-----\n"]});
    let read = schema
        .validate(AuthoredValue::from_data(data.clone()).unwrap())
        .unwrap()
        .resolve_data()
        .unwrap()
        .into_typed::<serde_json::Value>()
        .unwrap();
    assert_eq!(read, data);
}
