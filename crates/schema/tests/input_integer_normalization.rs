//! Integer input preparation shares the exact scalar normalization boundary.

use std::fmt::Debug;

use nebula_schema::{
    AuthoredValue, CompiledProgram, EngineExpressionContext, EvalFuture, Expression,
    ExpressionContext, HasSchema, Schema, ValidationReport, ValueTree,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[derive(Debug, PartialEq, Deserialize, Schema)]
struct NestedIntegers {
    values: Vec<i64>,
    limit: Option<i64>,
}

#[derive(Debug, PartialEq, Deserialize, Schema)]
struct EvaluatedInteger {
    #[property(input(expressions = required))]
    value: i64,
}

struct Evaluation(Value);
impl ExpressionContext for Evaluation {
    fn evaluate<'a>(&'a self, _: &'a CompiledProgram) -> EvalFuture<'a> {
        Box::pin(async move { Ok(self.0.clone()) })
    }
}

fn typed<T: HasSchema + DeserializeOwned>(data: Value) -> Result<T, ValidationReport> {
    let input = AuthoredValue::from_data(data).expect("a JSON value");
    let resolved = T::schema()?.validate(input)?.resolve_data()?;
    resolved.into_typed::<T>().map_err(ValidationReport::from)
}

/// The first diagnostic of a refused value.
fn refusal<T: HasSchema + DeserializeOwned + Debug>(data: Value) -> String {
    let shown = data.to_string();
    let report = typed::<T>(data).expect_err(&shown);
    let error = report.errors().next().expect("an error");
    format!("{} {}", error.code(), error.path())
}

#[test]
fn integral_input_numbers_normalize_without_saturating_or_coercing_strings() {
    for (authored, expected) in [(json!(1.0), 1), (json!(i64::MIN as f64), i64::MIN)] {
        assert_eq!(typed::<i64>(authored).expect("an integer"), expected);
    }
    for (invalid, code) in [
        (json!(1.5), "type_mismatch "),
        (json!("1"), "type_mismatch "),
        (json!(i64::MAX as f64), "max "),
        (json!(u64::MAX), "max "),
    ] {
        assert_eq!(refusal::<i64>(invalid), code);
    }
    assert_eq!(typed::<u64>(json!(u64::MAX)).expect("u64"), u64::MAX);
    assert_eq!(refusal::<u64>(json!(u64::MAX as f64)), "type_mismatch ");
}

#[test]
fn nested_integers_normalize_before_validation_and_decode() {
    assert_eq!(
        typed::<NestedIntegers>(json!({"values": [1.0, -2.0], "limit": 3.0})).expect("a record"),
        NestedIntegers {
            values: vec![1, -2],
            limit: Some(3),
        }
    );
    for (invalid, code) in [
        (json!(1.5), "type_mismatch"),
        (json!("1"), "type_mismatch"),
        (json!(1e30), "max"),
        (json!(u64::MAX), "max"),
    ] {
        assert_eq!(
            refusal::<NestedIntegers>(json!({"values": [0, invalid]})),
            format!("{code} /values/1")
        );
        assert_eq!(
            refusal::<NestedIntegers>(json!({"values": [0], "limit": invalid})),
            format!("{code} /limit")
        );
    }
}

#[tokio::test]
async fn evaluated_integer_numbers_use_the_same_preparation_and_range_checks() {
    let schema = EvaluatedInteger::schema().expect("a schema");
    let resolve = async |result: Value| {
        let fields = indexmap::IndexMap::from_iter([(
            "value".to_owned(),
            ValueTree::Expression(Expression::new("{{ 1.0 }}")),
        )]);
        schema
            .validate(AuthoredValue::Object(fields))
            .expect("an expression")
            .resolve(&Evaluation(result))
            .await
    };
    let resolved = resolve(json!(1.0)).await.expect("an integer");
    assert_eq!(
        resolved.into_typed::<EvaluatedInteger>().expect("a record"),
        EvaluatedInteger { value: 1 }
    );
    for invalid in [json!(1.5), json!(1e30), json!("1")] {
        assert!(resolve(invalid).await.is_err());
    }
}

#[tokio::test]
async fn a_division_without_a_remainder_fills_an_integer_field() {
    let authored =
        AuthoredValue::from_template_json(json!({"value": "{{ 10 / 2 }}"})).expect("an expression");
    let resolved = EvaluatedInteger::schema()
        .expect("a schema")
        .validate(authored)
        .expect("a valid expression")
        .resolve(&EngineExpressionContext::with_input(json!({})))
        .await
        .expect("an integer");
    assert_eq!(resolved.values().to_json(), json!({"value": 5}));
    assert_eq!(
        resolved.into_typed::<EvaluatedInteger>().expect("a record"),
        EvaluatedInteger { value: 5 }
    );
}

#[test]
fn a_float_keeps_its_floating_point_form() {
    let resolved = f64::schema()
        .expect("a schema")
        .validate(AuthoredValue::from_data(json!(1.0)).expect("a number"))
        .expect("a valid number");
    assert!(
        resolved
            .values()
            .to_json()
            .as_number()
            .expect("a number")
            .is_f64()
    );
}
