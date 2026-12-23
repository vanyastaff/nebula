//! Integration tests that emit every testable entry from `STANDARD_CODES`.
//!
//! # Coverage notes
//!
//! The codes in `STANDARD_CODES` map to codes produced by two layers:
//! - `ValidSchema::validate` (proof-token pipeline)
//! - `SchemaBuilder::build` (lint/build time via `lint_tree`)
//! - directional graph contracts (`InputContract`, output admission, derived
//!   codec definitions), whose tests also assert `STANDARD_CODES` membership
//!
//! Rule-failure codes flow through from `nebula-validator` verbatim — the
//! schema crate performs no namespace remap. So a too-short string surfaces
//! the validator-native `"min_length"`, a numeric lower-bound failure
//! `"min"`, and the format rules (pattern / email / url) all surface
//! `"invalid_format"` disambiguated by their `pattern` / `expected` params.
//! Schema-owned structural codes (`type_mismatch`, `items.*`, `option.*`,
//! `mode.*`, `expression.*`, `required`) are emitted by the schema crate and
//! unchanged.
//!
//! # Loader-family codes
//!
//! The following `STANDARD_CODES` entries are loader-registry-scoped. They
//! require an async runtime (`#[tokio::test]`) and a `LoaderRegistry`, so
//! they live in `crates/schema/tests/lint_and_loader.rs` rather than here:
//!
//! - `"loader.not_registered"` — `loader_registry_reports_missing_loader_registration`.
//! - `"loader.failed"` — covered via `loader.rs` unit tests
//!   (`loader_failure_wraps_as_loader_failed`).
//! - `"field.not_found"` — `load_select_options_unknown_key_emits_field_not_found`.
//! - `"field.type_mismatch"` — `load_select_options_wrong_field_type_emits_type_mismatch`,
//!   `load_dynamic_records_wrong_field_type_emits_type_mismatch`.
//! - `"loader.missing_config"` — `load_select_options_without_loader_emits_missing_config`.

use nebula_schema::{
    AuthoredValue, CompiledProgram, EngineExpressionContext, EvalFuture, ExpressionContext,
    FieldKey, InputContract, Property, STANDARD_CODES, Schema, SchemaGraphDocument, SecretValue,
    ValidationError, ValidationReport, ValuePath, ValueTree, field_key,
};
use serde_json::json;

fn fk(s: &str) -> FieldKey {
    FieldKey::new(s).unwrap()
}

fn has_code(r: &ValidationReport, code: &str) -> bool {
    r.errors().any(|e| e.code() == code)
}

fn raw_schema(fields: impl IntoIterator<Item = Property>) -> Schema {
    let fields: Vec<Property> = fields.into_iter().collect();
    serde_json::from_value(json!({ "fields": fields })).expect("raw schema from field list")
}

// ── Value-validation codes ──────────────────────────────────────────────────

#[test]
fn emits_required() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("x")).required())
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "required"),
        "codes: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_type_mismatch_string() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("x")))
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"x": 42})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "type_mismatch"),
        "codes: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_type_mismatch_number() {
    let schema = Schema::builder()
        .property(Property::number(field_key!("x")))
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"x": "not_a_number"})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(has_code(&err, "type_mismatch"));
}

#[test]
fn emits_type_mismatch_boolean() {
    let schema = Schema::builder()
        .property(Property::boolean(field_key!("x")))
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"x": "yes"})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(has_code(&err, "type_mismatch"));
}

// ── String length codes (validator-native: min_length / max_length) ─────────

#[test]
fn emits_min_length() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("x")).min_length(5))
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"x": "hi"})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "min_length"),
        "expected min_length, got: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_max_length() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("x")).max_length(3))
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"x": "abcdef"})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "max_length"),
        "expected max_length, got: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

// ── Numeric range codes (validator-native: min / max) ───────────────────────

#[test]
fn emits_min() {
    let schema = Schema::builder()
        .property(Property::number(field_key!("x")).min(10))
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"x": 3})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "min"),
        "expected min, got: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_max() {
    let schema = Schema::builder()
        .property(Property::number(field_key!("x")).max(10))
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"x": 99})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "max"),
        "expected max, got: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

// ── Format codes — pattern / url / email all surface the validator-native
// `invalid_format` (the schema crate no longer remaps to a per-rule
// namespace; the merge is verbatim). Each is exercised separately so a
// regression in any one rule's wiring through the single crossing fails. ──

#[test]
fn emits_invalid_format_for_pattern() {
    let schema = Schema::builder()
        .property(
            Property::string(field_key!("x"))
                .pattern("^[a-z]+$")
                .unwrap(),
        )
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"x": "HI"})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "invalid_format"),
        "expected invalid_format from pattern rule, got: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_invalid_format_for_url() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("x")).url())
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"x": "not-a-url"})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "invalid_format"),
        "expected invalid_format from url rule, got: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_invalid_format_for_email() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("x")).email())
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"x": "not-an-email"})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "invalid_format"),
        "expected invalid_format from email rule, got: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

// ── List item count codes ────────────────────────────────────────────────────

#[test]
fn emits_items_min() {
    let schema = Schema::builder()
        .property(
            Property::list(field_key!("xs"))
                .item(Property::string(fk("_item")))
                .min_items(3),
        )
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"xs": ["a"]})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "items.min"),
        "codes: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_items_max() {
    let schema = Schema::builder()
        .property(
            Property::list(field_key!("xs"))
                .item(Property::string(fk("_item")))
                .max_items(2),
        )
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"xs": ["a", "b", "c"]})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "items.max"),
        "codes: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_items_unique() {
    let schema = Schema::builder()
        .property(
            Property::list(field_key!("xs"))
                .item(Property::string(fk("_item")))
                .unique(),
        )
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"xs": ["a", "b", "a"]})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "items.unique"),
        "codes: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_option_invalid() {
    let schema = Schema::builder()
        .property(
            Property::select(field_key!("color"))
                .option("red", "Red")
                .option("blue", "Blue"),
        )
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"color": "green"})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "option.invalid"),
        "codes: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

// ── Mode codes ──────────────────────────────────────────────────────────────

#[test]
fn emits_mode_invalid() {
    let schema = Schema::builder()
        .property(Property::mode(field_key!("m")).variant("a", "A", Property::string(fk("val"))))
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"m": {"mode": "nonexistent"}})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "mode.invalid"),
        "codes: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_mode_required() {
    let schema = Schema::builder()
        .property(Property::mode(field_key!("m")).variant("a", "A", Property::string(fk("val"))))
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({
        "m": {
            "value": "missing mode selector"
        }
    }))
    .unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "mode.required"),
        "codes: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

// ── Expression codes ──────────────────────────────────────────────────────

#[test]
fn emits_expression_forbidden() {
    // BooleanField has ExpressionMode::Forbidden by default.
    let schema = Schema::builder()
        .property(Property::boolean(field_key!("flag")))
        .build()
        .unwrap();
    let vs = AuthoredValue::from_template_json(json!({"flag": "{{ $x }}"})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(has_code(&err, "expression.forbidden"));
}

#[test]
fn emits_expression_required() {
    let schema = Schema::builder()
        .property(
            Property::string(field_key!("derived"))
                .expression_mode(nebula_schema::ExpressionMode::Required),
        )
        .build()
        .unwrap();
    let vs = AuthoredValue::from_data(json!({"derived": "literal"})).unwrap();
    let err = schema.validate(vs).unwrap_err();
    assert!(
        has_code(&err, "expression.required"),
        "expected expression.required, got: {:?}",
        err.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_expression_parse() {
    let schema = Schema::builder()
        .property(Property::number(field_key!("n")))
        .build()
        .unwrap();
    let values = AuthoredValue::from_template_json(json!({"n": {"$expr": "{{ 1 + }}"}})).unwrap();
    let report = schema.validate(values).unwrap_err();
    assert!(
        has_code(&report, "expression.parse"),
        "expected expression.parse, got: {:?}",
        report
            .errors()
            .map(ValidationError::code)
            .collect::<Vec<_>>()
    );
}

struct RuntimeFailCtx;

impl ExpressionContext for RuntimeFailCtx {
    fn evaluate<'a>(&'a self, _ast: &'a CompiledProgram) -> EvalFuture<'a> {
        Box::pin(async move {
            Err(ValidationError::builder("expression.runtime")
                .message("forced runtime failure")
                .build())
        })
    }
}

struct ConstCtx(serde_json::Value);

impl ExpressionContext for ConstCtx {
    fn evaluate<'a>(&'a self, _ast: &'a CompiledProgram) -> EvalFuture<'a> {
        Box::pin(async move { Ok(self.0.clone()) })
    }
}

#[tokio::test]
async fn emits_expression_time_limit() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("x")))
        .build()
        .unwrap();
    let values = AuthoredValue::from_template_json(
        json!({"x": {"$expr": "{{ to_string(map([1, 2, 3, 4, 5, 6, 7, 8], x => x + 1)) }}"}}),
    )
    .unwrap();
    let validated = schema.validate(values).unwrap();
    let engine = nebula_expression::ExpressionEngine::new().with_policy(
        nebula_expression::EvaluationPolicy::new()
            .with_max_eval_duration(std::time::Duration::ZERO),
    );
    let context = EngineExpressionContext::new(engine, nebula_expression::EvaluationContext::new());
    let report = validated.resolve(&context).await.unwrap_err();
    assert!(
        has_code(&report, "expression.time_limit"),
        "expected expression.time_limit, got: {:?}",
        report
            .errors()
            .map(ValidationError::code)
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn emits_expression_runtime() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("x")))
        .build()
        .unwrap();
    let values = AuthoredValue::from_template_json(json!({"x": {"$expr": "{{ $bad }}"}})).unwrap();
    let validated = schema.validate(values).unwrap();
    let report = validated.resolve(&RuntimeFailCtx).await.unwrap_err();
    assert!(
        has_code(&report, "expression.runtime"),
        "expected expression.runtime, got: {:?}",
        report
            .errors()
            .map(ValidationError::code)
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn emits_expression_type_mismatch() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("x")))
        .build()
        .unwrap();
    let values = AuthoredValue::from_template_json(json!({"x": {"$expr": "{{ $n }}"}})).unwrap();
    let validated = schema.validate(values).unwrap();
    let report = validated.resolve(&ConstCtx(json!(123))).await.unwrap_err();
    assert!(
        has_code(&report, "expression.type_mismatch"),
        "expected expression.type_mismatch, got: {:?}",
        report
            .errors()
            .map(ValidationError::code)
            .collect::<Vec<_>>()
    );
}

// ── Build-time (lint) codes ──────────────────────────────────────────────

#[test]
fn emits_invalid_key() {
    // invalid_key is emitted by FieldKey::new when the key is malformed.
    let err = FieldKey::new("has-dash").unwrap_err();
    assert_eq!(err.code(), "invalid_key");

    let err2 = FieldKey::new("").unwrap_err();
    assert_eq!(err2.code(), "invalid_key");
}

#[test]
fn emits_invalid_key_for_mode_variant_path_segment() {
    let report = Schema::builder()
        .property(Property::mode(field_key!("auth")).variant(
            "oauth-token",
            "OAuth",
            Property::string(fk("token")),
        ))
        .build()
        .unwrap_err();
    assert!(has_code(&report, "invalid_key"));
}

#[test]
fn emits_duplicate_key() {
    let report = Schema::builder()
        .property(Property::string(fk("x")))
        .property(Property::number(fk("x")))
        .build()
        .unwrap_err();
    assert!(
        has_code(&report, "duplicate_key"),
        "codes: {:?}",
        report
            .errors()
            .map(ValidationError::code)
            .collect::<Vec<_>>()
    );
}

#[test]
fn emits_missing_item_schema() {
    // A List field with no item schema.
    let report = Schema::builder()
        .property(Property::list(field_key!("xs")))
        .build()
        .unwrap_err();
    assert!(
        has_code(&report, "missing_item_schema"),
        "codes: {:?}",
        report
            .errors()
            .map(ValidationError::code)
            .collect::<Vec<_>>()
    );
}

#[test]
fn emits_invalid_default_variant() {
    let report = Schema::builder()
        .property(Property::mode(field_key!("m")).default_variant("nonexistent"))
        .build()
        .unwrap_err();
    assert!(has_code(&report, "invalid_default_variant"));
}

#[test]
fn emits_duplicate_variant() {
    let report = Schema::builder()
        .property(
            Property::mode(field_key!("m"))
                .variant("v", "V one", Property::string(fk("x")))
                .variant("v", "V two", Property::string(fk("y"))),
        )
        .build()
        .unwrap_err();
    assert!(has_code(&report, "duplicate_variant"));
}

#[test]
fn emits_schema_index_overflow() {
    let mut builder = Schema::builder();
    for i in 0..(usize::from(u16::MAX) + 2) {
        builder = builder.property(Property::string(fk(&format!("f{i}"))));
    }
    let report = builder.build().unwrap_err();
    assert!(has_code(&report, "schema.index_overflow"));
}

#[test]
fn emits_schema_depth_limit() {
    let mut leaf = Property::string(field_key!("leaf")).into_property();
    for i in 0..usize::from(u8::MAX) {
        leaf = Property::object(fk(&format!("n{i}")))
            .property(leaf)
            .into_property();
    }

    let report = Schema::builder().property(leaf).build().unwrap_err();
    assert!(has_code(&report, "schema.depth_limit"));
}

#[test]
fn emits_secret_default_forbidden() {
    // Defaults on Property::Secret hard-code plaintext into the schema and
    // are blocked by lint at build time.
    let report = Schema::builder()
        .property(Property::secret(field_key!("api_key")).default(json!("hardcoded-token")))
        .build()
        .unwrap_err();
    assert!(
        has_code(&report, "secret.default_forbidden"),
        "got: {:?}",
        report
            .errors()
            .map(ValidationError::code)
            .collect::<Vec<_>>()
    );
}

#[test]
fn emits_recursion_limit_on_deeply_nested_value_input() {
    use nebula_schema::value::MAX_VALUE_DEPTH;

    // Nest plain JSON objects 5 levels past MAX_VALUE_DEPTH to trigger the
    // ingress depth-guard in `AuthoredValue::from_data`.
    let mut current = json!({ "leaf": 1 });
    for _ in 0..usize::from(MAX_VALUE_DEPTH) + 5 {
        let mut wrapped = serde_json::Map::with_capacity(1);
        wrapped.insert("n".to_owned(), current);
        current = serde_json::Value::Object(wrapped);
    }
    let payload = json!({ "top": current });

    let err = AuthoredValue::from_data(payload).expect_err("must reject deep input");
    assert_eq!(err.code(), "recursion_limit", "got: {}", err.message());
}

#[test]
fn emits_rule_contradictory() {
    // min_length > max_length → rule.contradictory error.
    let report = Schema::builder()
        .property(
            Property::string(field_key!("x"))
                .min_length(10)
                .max_length(5),
        )
        .build()
        .unwrap_err();
    assert!(
        has_code(&report, "rule.contradictory"),
        "all codes: {:?}",
        report.iter().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_self_dependency() {
    // A DynamicField whose depends_on references its own key → self_dependency.
    use nebula_schema::{DynamicField, FieldPath};

    let path = FieldPath::parse("deps").unwrap();
    let field = DynamicField::new(field_key!("deps"))
        .loader("my_loader")
        .depends_on(path)
        .into_property();

    let report = Schema::builder().property(field).build().unwrap_err();
    assert!(
        has_code(&report, "self_dependency"),
        "codes: {:?}",
        report.iter().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_visibility_cycle() {
    // A's visibility references B, B's visibility references A → cycle.
    use nebula_validator::{Predicate, Rule, foundation::FieldPath};

    // IsTrue predicate on field `b` causes field `a` to reference `b`.
    let rule_a_references_b = Rule::predicate(Predicate::IsTrue(FieldPath::parse("/b").unwrap()))
        .expect("bounded visibility rule");
    let rule_b_references_a = Rule::predicate(Predicate::IsTrue(FieldPath::parse("/a").unwrap()))
        .expect("bounded visibility rule");

    let schema = raw_schema(vec![
        Property::string(fk("a"))
            .visible_when(rule_a_references_b)
            .into(),
        Property::string(fk("b"))
            .visible_when(rule_b_references_a)
            .into(),
    ]);

    let lint = schema.lint();
    assert!(
        lint.errors().any(|d| d.code() == "visibility_cycle"),
        "expected visibility_cycle, got: {:?}",
        lint.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_required_cycle() {
    // A's required predicate references B, B's required predicate references A.
    use nebula_validator::{Predicate, Rule, foundation::FieldPath};

    let rule_a_references_b = Rule::predicate(Predicate::IsTrue(FieldPath::parse("/b").unwrap()))
        .expect("bounded requiredness rule");
    let rule_b_references_a = Rule::predicate(Predicate::IsTrue(FieldPath::parse("/a").unwrap()))
        .expect("bounded requiredness rule");

    let schema = raw_schema(vec![
        Property::string(fk("a"))
            .required_when(rule_a_references_b)
            .into(),
        Property::string(fk("b"))
            .required_when(rule_b_references_a)
            .into(),
    ]);

    let lint = schema.lint();
    assert!(
        lint.errors().any(|d| d.code() == "required_cycle"),
        "expected required_cycle, got: {:?}",
        lint.errors().map(ValidationError::code).collect::<Vec<_>>()
    );
}

#[test]
fn emits_dangling_reference() {
    // A rule referencing an unknown field key → dangling_reference.
    use nebula_validator::{Predicate, Rule, foundation::FieldPath};

    let rule_unknown = Rule::predicate(Predicate::IsTrue(
        FieldPath::parse("/nonexistent_field").unwrap(),
    ))
    .expect("bounded dangling-reference rule");
    let report = Schema::builder()
        .property(Property::string(field_key!("x")).visible_when(rule_unknown))
        .build()
        .unwrap_err();
    assert!(
        has_code(&report, "dangling_reference"),
        "codes: {:?}",
        report.iter().map(ValidationError::code).collect::<Vec<_>>()
    );
}

// ── Warning codes (tested via ValidationReport from Schema::lint()) ────────

#[test]
fn emits_missing_loader_warning() {
    let schema = raw_schema(vec![Property::select(fk("s")).dynamic().into()]);
    let lint = schema.lint();
    assert!(
        lint.has_warnings(),
        "expected warnings for dynamic select without loader"
    );
    assert!(
        lint.warnings().any(|d| d.code() == "missing_loader"),
        "expected missing_loader, got: {:?}",
        lint.warnings()
            .map(ValidationError::code)
            .collect::<Vec<_>>()
    );
}

#[test]
fn emits_loader_without_dynamic_warning() {
    // A select with a loader key but dynamic=false → loader_without_dynamic.
    use nebula_schema::{Property, SelectField};
    let mut sf = SelectField::new(field_key!("s2"));
    sf.dynamic = false;
    sf.loader = Some("my_loader".into());
    let schema = raw_schema(vec![Property::Select(sf)]);
    let lint = schema.lint();
    assert!(
        lint.warnings()
            .any(|d| d.code() == "loader_without_dynamic"),
        "expected loader_without_dynamic, got: {:?}",
        lint.warnings()
            .map(ValidationError::code)
            .collect::<Vec<_>>()
    );
}

#[test]
fn emits_duplicate_dependency_warning() {
    let dep = nebula_schema::FieldPath::parse("team_id").unwrap();
    let schema = raw_schema(vec![
        Property::select(fk("workspace"))
            .dynamic()
            .loader("workspace_loader")
            .depends_on(dep.clone())
            .depends_on(dep)
            .into(),
    ]);
    let lint = schema.lint();
    assert!(
        lint.warnings().any(|d| d.code() == "duplicate_dependency"),
        "expected duplicate_dependency, got: {:?}",
        lint.warnings()
            .map(ValidationError::code)
            .collect::<Vec<_>>()
    );
}

#[test]
fn emits_missing_variant_label_warning() {
    // mode variant with empty label → missing_variant_label warning.
    let result = Schema::builder()
        .property(Property::mode(field_key!("m")).variant("v", "", Property::string(fk("x"))))
        .build();
    match result {
        Ok(schema) => {
            // Warning is advisory — build succeeded. Verify via lint().
            let lint = raw_schema(vec![
                Property::mode(fk("m"))
                    .variant("v", "", Property::string(fk("x")))
                    .into(),
            ])
            .lint();
            assert!(
                lint.warnings().any(|d| d.code() == "missing_variant_label"),
                "expected missing_variant_label in lint output, got: {:?}",
                lint.warnings()
                    .map(ValidationError::code)
                    .collect::<Vec<_>>()
            );
            let _ = schema;
        },
        Err(report) => {
            assert!(
                report.iter().any(|e| e.code() == "missing_variant_label"),
                "expected missing_variant_label, got: {:?}",
                report.iter().map(ValidationError::code).collect::<Vec<_>>()
            );
        },
    }
}

#[test]
fn emits_notice_misuse() {
    // NoticeField with required=Always → notice.misuse warning via lint_tree/SchemaBuilder.
    use nebula_schema::{NoticeField, Property, RequiredMode};

    let mut nf = NoticeField::new(field_key!("n"));
    nf.required = RequiredMode::Always;
    let schema = raw_schema(vec![Property::Notice(nf)]);
    let lint = schema.lint();
    assert!(
        lint.warnings().any(|d| d.code() == "notice.misuse"),
        "expected notice.misuse, got: {:?}",
        lint.warnings()
            .map(ValidationError::code)
            .collect::<Vec<_>>()
    );
}

#[test]
fn emits_notice_missing_description() {
    // NoticeField without description → notice_missing_description warning.
    use nebula_schema::{NoticeField, Property};

    let nf = NoticeField::new(field_key!("info"));
    let schema = raw_schema(vec![Property::Notice(nf)]);
    let lint = schema.lint();
    assert!(
        lint.warnings()
            .any(|d| d.code() == "notice_missing_description"),
        "expected notice_missing_description, got: {:?}",
        lint.warnings()
            .map(ValidationError::code)
            .collect::<Vec<_>>()
    );
}

#[test]
fn emits_rule_incompatible_warning() {
    use nebula_validator::Rule;

    let schema = raw_schema(vec![
        Property::number(fk("n"))
            .with_rule(Rule::pattern("^[0-9]+$").unwrap())
            .into(),
    ]);
    let lint = schema.lint();
    assert!(
        lint.warnings().any(|d| d.code() == "rule.incompatible"),
        "expected rule.incompatible, got: {:?}",
        lint.warnings()
            .map(ValidationError::code)
            .collect::<Vec<_>>()
    );
}

// ── Directional contract and graph runtime codes ────────────────────────────

fn graph_contract(root: serde_json::Value, definitions: serde_json::Value) -> InputContract {
    let graph = serde_json::from_value::<SchemaGraphDocument>(
        json!({"version":3,"root":root,"definitions":definitions}),
    )
    .unwrap()
    .admit()
    .unwrap();
    InputContract::from_graph(&graph).unwrap()
}

fn text_contract(use_site: serde_json::Value) -> InputContract {
    graph_contract(use_site, json!([{"key":"text","body":{"kind":"string"}}]))
}

/// The emitted code is both present and registered as a standard code.
fn assert_standard(report: &ValidationReport, code: &str) {
    assert!(has_code(report, code), "expected `{code}` in {report:?}");
    assert!(
        STANDARD_CODES.contains(&code),
        "`{code}` is emitted but missing from STANDARD_CODES"
    );
}

#[test]
fn emits_graph_value_admission_codes() {
    let report = text_contract(json!({"target":"text","null":"reject"}))
        .validate_data(json!(null))
        .unwrap_err();
    assert_standard(&report, "value.null_rejected");
    let report = text_contract(json!({"target":"text","null":"reject","empty_string":"reject"}))
        .validate_data(json!(""))
        .unwrap_err();
    assert_standard(&report, "value.empty_rejected");
    let array = |body: serde_json::Value| {
        graph_contract(
            json!({"target":"array","null":"reject"}),
            json!([{"key":"array","body":body},{"key":"text","body":{"kind":"string"}}]),
        )
    };
    let report =
        array(json!({"kind":"array","min_items":2,"element":{"target":"text","null":"reject"}}))
            .validate_data(json!(["a"]))
            .unwrap_err();
    assert_standard(&report, "value.array_bounds");
    let report =
        array(json!({"kind":"array","unique":true,"element":{"target":"text","null":"reject"}}))
            .validate_data(json!(["a", "a"]))
            .unwrap_err();
    assert_standard(&report, "value.array_unique");
    let report = graph_contract(
        json!({"target":"record","null":"reject"}),
        json!([{"key":"record","body":{"kind":"record","properties":[],"additional_properties":"closed"}}]),
    )
    .validate_data(json!({"extra": 1}))
    .unwrap_err();
    assert_standard(&report, "value.undeclared");
    let report = graph_contract(
        json!({"target":"choice","null":"reject"}),
        json!([{"key":"choice","body":{"kind":"union","tagging":{"adjacent":{"tag":"kind","content":"data"}},
            "variants":[{"key":"none","payload":null}]}}]),
    )
    .validate_data(json!({}))
    .unwrap_err();
    assert_standard(&report, "union.malformed");
    let report = text_contract(json!({"target":"text","null":"reject"}))
        .validate(ValueTree::Secret(SecretValue::string("x".to_owned())))
        .unwrap_err();
    assert_standard(&report, "secret.undeclared");
}

#[test]
fn emits_directional_custody_codes() {
    let numbers = InputContract::for_type::<u32>().unwrap();
    let other = InputContract::for_type::<u64>().unwrap();
    let error = numbers
        .validate_data(json!(7))
        .unwrap()
        .into_typed::<u64>(&other)
        .unwrap_err();
    assert_standard(&error.into(), "schema.input.contract_mismatch");
    let report = numbers.record().readmit_output().unwrap_err();
    assert_standard(&report, "schema.contract.evidence_mismatch");
    let record = graph_contract(
        json!({"target":"record","null":"reject"}),
        json!([
            {"key":"record","body":{"kind":"record","properties":[
                {"key":"value","target":"text","presence":"optional","null":"reject","expression":"allowed"}
            ],"additional_properties":"closed"}},
            {"key":"text","body":{"kind":"string"}}
        ]),
    );
    let report = record
        .validate_symbolic(
            AuthoredValue::from_data(json!({})).unwrap(),
            &[ValuePath::single("missing")],
        )
        .unwrap_err();
    assert_standard(&report, "schema.reference.undeclared");
    let report = record
        .validate_symbolic(
            AuthoredValue::from_data(json!({})).unwrap(),
            &[ValuePath::single("value")],
        )
        .unwrap()
        .resolve_data()
        .unwrap_err();
    assert_standard(&report, "validation.symbolic_input");
}

#[test]
fn emits_output_admission_codes() {
    let protected = Schema::builder()
        .property(Property::secret(field_key!("token")))
        .build()
        .unwrap();
    let report = protected.validate_output_data(json!({})).unwrap_err();
    assert_standard(&report, "schema.output.protected_domain");
    let renamed = Schema::builder()
        .property(
            Property::string(field_key!("name"))
                .emit_as("wire_name")
                .unwrap(),
        )
        .build()
        .unwrap();
    let report = renamed
        .validate_output_data(json!({"name": "ok"}))
        .unwrap_err();
    assert_standard(&report, "schema.output.unprojected_key");
}

fn six() -> u32 {
    6
}

#[derive(nebula_schema::Schema, serde::Deserialize)]
struct MismatchedDefault {
    #[field(default = 7)]
    #[serde(default = "six")]
    value: u32,
}

#[test]
fn emits_codec_default_mismatch() {
    use nebula_schema::{PropertyType, SchemaDirection};
    let report = MismatchedDefault::definition(SchemaDirection::Input).unwrap_err();
    assert_standard(&report, "schema.codec.default_mismatch");
    let _ = serde_json::from_value::<MismatchedDefault>(json!({})).map(|value| value.value);
}
