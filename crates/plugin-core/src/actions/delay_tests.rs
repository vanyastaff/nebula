use std::future::Future;

use nebula_action::testing::TestContextBuilder;
use nebula_schema::AuthoredValue;
use serde_json::json;

use super::*;

fn run(input: DelayInput) -> impl Future<Output = Result<ActionResult<Value>, ActionError>> {
    let action = CoreDelay;
    let ctx = TestContextBuilder::new().build();
    async move { action.execute(input, &ctx).await }
}

fn for_input(amount: i64, unit: DurationUnit) -> DelayInput {
    DelayInput {
        data: None,
        spec: DelaySpec::For { amount, unit },
    }
}

fn until_input(datetime: &str) -> DelayInput {
    DelayInput {
        data: None,
        spec: DelaySpec::Until {
            datetime: datetime.into(),
        },
    }
}

/// Pull the `WaitCondition` out of a `Wait` result, or fail the test.
fn expect_wait(result: ActionResult<Value>) -> (WaitCondition, Option<ActionOutput<Value>>) {
    match result {
        ActionResult::Wait {
            condition,
            timeout,
            partial_output,
        } => {
            assert!(timeout.is_none(), "timer wait must carry timeout: None");
            (condition, partial_output)
        },
        other => panic!("expected ActionResult::Wait, got: {other:?}"),
    }
}

fn schema_values(value: Value) -> AuthoredValue {
    AuthoredValue::from_data(value).expect("fixture input is bounded literal data")
}

#[test]
fn input_schema_accepts_both_delay_modes_and_an_opaque_payload() {
    let schema = DelayInput::schema().expect("valid test catalog definition");

    for input in [
        json!({
            "mode": "for",
            "amount": 30,
            "unit": "seconds",
            "data": {"nested": [true, 7, null]}
        }),
        json!({"mode": "until", "datetime": "2026-06-19T00:00:00Z"}),
    ] {
        let resolved = schema
            .validate(schema_values(input.clone()))
            .expect("a valid delay input satisfies the advertised schema")
            .resolve_data()
            .unwrap();
        assert_eq!(resolved.into_json(), input);
    }
}

#[test]
fn input_schema_rejects_incomplete_or_ill_typed_delay_specs() {
    let schema = DelayInput::schema().expect("valid test catalog definition");

    for invalid in [
        json!({"amount": 30, "unit": "seconds"}),
        json!({"mode": "for", "unit": "seconds"}),
        json!({"mode": "for", "amount": 0, "unit": "seconds"}),
        json!({"mode": "for", "amount": 30, "unit": "fortnights"}),
        json!({"mode": "until"}),
        json!({"mode": "until", "datetime": 42}),
    ] {
        assert!(
            schema.validate(schema_values(invalid.clone())).is_err(),
            "invalid delay input unexpectedly satisfied the schema: {invalid}"
        );
    }
}

// ── For ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn for_seconds_parks_with_duration() {
    let (condition, _) = expect_wait(run(for_input(30, DurationUnit::Seconds)).await.unwrap());
    match condition {
        WaitCondition::Duration { duration } => {
            assert_eq!(duration, StdDuration::from_secs(30));
        },
        other => panic!("expected Duration(30s), got: {other:?}"),
    }
}

/// Pass-through payload is carried on `partial_output` so downstream sees
/// the original `data` after resume.
#[tokio::test]
async fn for_carries_data_passthrough() {
    let input = DelayInput {
        data: Some(json!({ "k": "v" })),
        spec: DelaySpec::For {
            amount: 5,
            unit: DurationUnit::Seconds,
        },
    };
    let (_, partial) = expect_wait(run(input).await.unwrap());
    let out = partial
        .and_then(ActionOutput::into_value)
        .expect("partial_output must be present");
    assert_eq!(out, json!({ "k": "v" }));
}

/// Absent `data` → `Value::Null` pass-through.
#[tokio::test]
async fn for_absent_data_is_null_passthrough() {
    let (_, partial) = expect_wait(run(for_input(5, DurationUnit::Seconds)).await.unwrap());
    let out = partial
        .and_then(ActionOutput::into_value)
        .expect("partial_output must be present");
    assert_eq!(out, Value::Null);
}

/// Sub-second `for` delay: 250 ms parks for exactly `Duration::from_millis(250)`.
///
/// RED witness: before the millisecond base, `DurationUnit` had no
/// `Milliseconds` variant and the finest representable wait was 1 s — a
/// 250 ms delay could not be expressed at all.
#[tokio::test]
async fn for_milliseconds_parks_sub_second() {
    let (condition, _) = expect_wait(
        run(for_input(250, DurationUnit::Milliseconds))
            .await
            .unwrap(),
    );
    match condition {
        WaitCondition::Duration { duration } => {
            assert_eq!(duration, StdDuration::from_millis(250));
        },
        other => panic!("expected Duration(250ms), got: {other:?}"),
    }
}

/// > 24h is refused rather than shortened.
///
/// RED witness: restore the old clamp in `build_delay_millis` → the action
/// returns a 24h `Wait` and this `unwrap_err` panics.
#[tokio::test]
async fn for_over_24h_is_fatal() {
    let err = run(for_input(2, DurationUnit::Days)).await.unwrap_err();
    assert!(
        matches!(err, ActionError::Fatal { .. }),
        "expected Fatal for a delay over the ceiling; got: {err:?}"
    );
}

/// Exactly 24h is at the ceiling and is accepted unchanged.
#[tokio::test]
async fn for_exactly_24h_is_accepted() {
    let (condition, _) = expect_wait(run(for_input(24, DurationUnit::Hours)).await.unwrap());
    match condition {
        WaitCondition::Duration { duration } => {
            assert_eq!(duration, StdDuration::from_millis(MAX_DELAY_MILLIS));
        },
        other => panic!("expected Duration(24h), got: {other:?}"),
    }
}

/// One millisecond over the ceiling is already refused.
#[tokio::test]
async fn for_just_over_ceiling_millis_is_fatal() {
    let over = i64::try_from(MAX_DELAY_MILLIS + 1).expect("ceiling+1 fits in i64");
    let err = run(for_input(over, DurationUnit::Milliseconds))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ActionError::Fatal { .. }),
        "expected Fatal one millisecond over the ceiling; got: {err:?}"
    );
}

/// Exactly the ceiling expressed in ms is accepted.
#[tokio::test]
async fn for_exactly_ceiling_millis_is_accepted() {
    let at = i64::try_from(MAX_DELAY_MILLIS).expect("ceiling fits in i64");
    let (condition, _) = expect_wait(
        run(for_input(at, DurationUnit::Milliseconds))
            .await
            .unwrap(),
    );
    match condition {
        WaitCondition::Duration { duration } => {
            assert_eq!(duration, StdDuration::from_millis(MAX_DELAY_MILLIS));
        },
        other => panic!("expected Duration at ceiling, got: {other:?}"),
    }
}

/// An existing `seconds` delay computes the identical wall-clock on the ms
/// base: 5 Seconds × 1 000 = 5 000 ms = exactly `from_secs(5)`. Guards against
/// a base-conversion regression.
#[tokio::test]
async fn for_seconds_same_wallclock() {
    let (condition, _) = expect_wait(run(for_input(5, DurationUnit::Seconds)).await.unwrap());
    match condition {
        WaitCondition::Duration { duration } => {
            assert_eq!(duration, StdDuration::from_secs(5));
        },
        other => panic!("expected Duration(5s), got: {other:?}"),
    }
}

/// Negative `amount` → Fatal.
///
/// Defense in depth: the explicit `amount < 0` guard yields a clear
/// field-named message, and the later `u64::try_from` floor independently
/// rejects any negative value — a negative delay can never reach `from_secs`.
#[tokio::test]
async fn for_negative_amount_is_fatal() {
    let err = run(for_input(-1, DurationUnit::Seconds)).await.unwrap_err();
    assert!(
        matches!(err, ActionError::Fatal { .. }),
        "expected Fatal for negative amount; got: {err:?}"
    );
}

/// Zero `amount` → Fatal.
#[tokio::test]
async fn for_zero_amount_is_fatal() {
    let err = run(for_input(0, DurationUnit::Seconds)).await.unwrap_err();
    assert!(
        matches!(err, ActionError::Fatal { .. }),
        "expected Fatal for zero amount; got: {err:?}"
    );
}

/// Overflow (`i64::MAX` weeks) → Fatal.
#[tokio::test]
async fn for_overflow_is_fatal() {
    let err = run(for_input(i64::MAX, DurationUnit::Weeks))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ActionError::Fatal { .. }),
        "expected Fatal for overflow; got: {err:?}"
    );
}

// ── Until ──────────────────────────────────────────────────────────────────

/// Valid offset-aware RFC3339 → `Wait{Until}` with the UTC-normalized instant.
#[tokio::test]
async fn until_valid_offset_parks_with_until() {
    let (condition, _) = expect_wait(run(until_input("2026-06-19T11:30:00+05:30")).await.unwrap());
    match condition {
        WaitCondition::Until { datetime } => {
            // +05:30 of 11:30 == 06:00 UTC.
            assert_eq!(datetime.to_rfc3339(), "2026-06-19T06:00:00+00:00");
        },
        other => panic!("expected Until, got: {other:?}"),
    }
}

/// A past timestamp is NOT an error — it parks and the engine wakes on the
/// next tick.
#[tokio::test]
async fn until_past_timestamp_is_not_an_error() {
    let (condition, _) = expect_wait(run(until_input("2000-01-01T00:00:00Z")).await.unwrap());
    assert!(matches!(condition, WaitCondition::Until { .. }));
}

/// Naive (no-offset) timestamp → Fatal.
///
/// RED witness: `2026-06-19T00:00:00` has no offset. If the parse accepted
/// naive strings, this `unwrap_err` would panic on an `Ok` value.
#[tokio::test]
async fn until_naive_no_offset_is_fatal() {
    let err = run(until_input("2026-06-19T00:00:00")).await.unwrap_err();
    assert!(
        matches!(err, ActionError::Fatal { .. }),
        "expected Fatal for naive (no-offset) timestamp; got: {err:?}"
    );
}

/// Malformed timestamp → Fatal.
#[tokio::test]
async fn until_malformed_is_fatal() {
    let err = run(until_input("not-a-timestamp")).await.unwrap_err();
    assert!(
        matches!(err, ActionError::Fatal { .. }),
        "expected Fatal for malformed timestamp; got: {err:?}"
    );
}

// ── Serde round-trips ──────────────────────────────────────────────────────

#[test]
fn serde_roundtrip_for() {
    let spec = DelaySpec::For {
        amount: 30,
        unit: DurationUnit::Seconds,
    };
    // Wire shape: {"mode":"for","amount":30,"unit":"seconds"}
    let wire = serde_json::to_value(&spec).unwrap();
    assert_eq!(wire["mode"], json!("for"));
    assert_eq!(wire["amount"], json!(30));
    assert_eq!(wire["unit"], json!("seconds"));
    let back: DelaySpec = serde_json::from_value(wire).unwrap();
    assert_eq!(back, spec);
}

#[test]
fn serde_roundtrip_until() {
    let spec = DelaySpec::Until {
        datetime: "2026-06-19T00:00:00Z".into(),
    };
    let wire = serde_json::to_value(&spec).unwrap();
    assert_eq!(wire["mode"], json!("until"));
    let back: DelaySpec = serde_json::from_value(wire).unwrap();
    assert_eq!(back, spec);
}

#[test]
fn deserialize_full_for_input_wire_shape() {
    let input: DelayInput =
        serde_json::from_value(json!({ "mode": "for", "amount": 30, "unit": "seconds" })).unwrap();
    assert!(input.data.is_none());
    assert_eq!(
        input.spec,
        DelaySpec::For {
            amount: 30,
            unit: DurationUnit::Seconds,
        }
    );
}

/// New `milliseconds` wire value round-trips to `DurationUnit::Milliseconds`.
#[test]
fn serde_roundtrip_for_milliseconds() {
    let spec = DelaySpec::For {
        amount: 250,
        unit: DurationUnit::Milliseconds,
    };
    // Wire shape: {"mode":"for","amount":250,"unit":"milliseconds"}
    let wire = serde_json::to_value(&spec).unwrap();
    assert_eq!(wire["mode"], json!("for"));
    assert_eq!(wire["amount"], json!(250));
    assert_eq!(wire["unit"], json!("milliseconds"));
    let back: DelaySpec = serde_json::from_value(wire).unwrap();
    assert_eq!(back, spec);
}

/// Backward-compatibility: the pre-existing `seconds` wire value still
/// deserializes unchanged after the millisecond-base rework.
#[test]
fn deserialize_legacy_seconds_wire_unchanged() {
    let spec: DelaySpec =
        serde_json::from_value(json!({ "mode": "for", "amount": 30, "unit": "seconds" })).unwrap();
    assert_eq!(
        spec,
        DelaySpec::For {
            amount: 30,
            unit: DurationUnit::Seconds,
        }
    );
}

// ── Metadata ───────────────────────────────────────────────────────────────

#[test]
fn action_key_is_core_dot_delay() {
    let factory = nebula_action::GenericStatelessFactory::<CoreDelay>::new()
        .expect("delay metadata must admit");
    assert_eq!(
        nebula_action::ActionFactory::definition(&factory)
            .base()
            .key()
            .as_str(),
        "core.delay"
    );
}

#[test]
fn action_display_name_is_delay() {
    let factory = nebula_action::GenericStatelessFactory::<CoreDelay>::new()
        .expect("delay metadata must admit");
    assert_eq!(
        nebula_action::ActionFactory::definition(&factory)
            .base()
            .name()
            .to_owned(),
        "Delay"
    );
}

#[test]
fn the_schema_refuses_an_instant_that_the_node_could_not_read() {
    let schema = DelayInput::schema().unwrap();
    let check = |datetime: &str| {
        let wire = json!({"mode": "until", "datetime": datetime});
        schema
            .validate(schema_values(wire))
            .map(drop)
            .map_err(|report| {
                let error = report.errors().next().unwrap();
                format!("{} {}", error.code(), error.path())
            })
    };
    assert_eq!(check("2026-06-19T00:00:00Z"), Ok(()));
    assert!(parse_until_utc("2026-06-19T00:00:00Z").is_ok());
    for wrong in ["tomorrow", "2026-06-19", "2026-06-19T00:00:00"] {
        assert_eq!(check(wrong), Err("invalid_format /datetime".to_owned()));
        assert!(parse_until_utc(wrong).is_err(), "{wrong}");
    }
}
