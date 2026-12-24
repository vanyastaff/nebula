use std::{num::NonZeroU32, time::Duration};

use tokio::time::Instant;

use super::*;
use crate::ErrorKind;

fn nz(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).expect("non-zero test value")
}

fn per_second(requests: u32, burst: u32) -> Rate {
    Rate::per_second(nz(requests))
        .with_burst(nz(burst))
        .unwrap()
}

fn limiter(rate: Rate) -> ResourceLimiter {
    ResourceLimiter::new(
        Some(Quota::new(
            Arc::new(MemoryLimitStore::new()),
            LimitKey::new("test:row").unwrap(),
            rate,
        )),
        None,
        Duration::from_mins(1),
        ResourceKey::new("test.resource").unwrap(),
        Arc::new(EventBus::new(16)),
    )
}

/// An account limit of `account` plus one message per second per chat.
fn chat_limiter(account: Rate) -> (Arc<ResourceLimiter>, Arc<MemoryLimitStore>) {
    let store = Arc::new(MemoryLimitStore::new());
    let base = LimitKey::new("acct:test").unwrap();
    let shared: Arc<dyn ErasedLimitStore> = store.clone();
    let limiter = ResourceLimiter::new(
        Some(Quota::new(Arc::clone(&shared), base.clone(), account)),
        Some(KeyedLimits::new(
            shared,
            base,
            vec![("chat_id", per_second(1, 1))],
        )),
        Duration::from_mins(1),
        ResourceKey::new("test.resource").unwrap(),
        Arc::new(EventBus::new(16)),
    );
    (Arc::new(limiter), store)
}

/// A provider's "slow down" naming `retry_after`.
const fn throttled(retry_after: Duration) -> Verdict {
    Verdict::Throttled {
        retry_after: Some(retry_after),
    }
}

/// Reports the verdict on a call granted right now, after everything
/// reported before it.
async fn report(limits: &ResourceLimiter, verdict: Verdict, key: Option<(&str, &str)>) {
    tokio::time::advance(Duration::from_millis(1)).await;
    limits.report(verdict, key, Instant::now()).await;
}

/// Time until `limits` admits the next call.
async fn wait_for_slot(limits: &ResourceLimiter) -> Duration {
    let started = Instant::now();
    limits.ready(None).await.expect("admitted");
    started.elapsed()
}

#[test]
fn without_an_override_the_declared_rate_applies() {
    let declared = per_second(30, 30);
    let policy = ResiliencePolicy::new().rate(declared);
    assert_eq!(policy.effective_rate(None).unwrap(), Some(declared));
    assert_eq!(ResiliencePolicy::new().effective_rate(None).unwrap(), None);
}

#[test]
fn tighten_only_accepts_slower_and_rejects_faster_overrides() {
    let policy = ResiliencePolicy::new().rate(per_second(30, 30));
    assert_eq!(
        policy.effective_rate(Some(per_second(10, 5))).unwrap(),
        Some(per_second(10, 5))
    );
    for looser in [per_second(60, 30), per_second(30, 60)] {
        let error = policy.effective_rate(Some(looser)).unwrap_err();
        assert_eq!(error.kind(), &ErrorKind::Permanent);
    }
    // With nothing declared, any limit is a tightening.
    assert!(
        ResiliencePolicy::new()
            .effective_rate(Some(per_second(5, 1)))
            .is_ok()
    );
}

#[test]
fn fixed_rejects_every_override_and_up_to_caps_at_the_ceiling() {
    let fixed = ResiliencePolicy::new()
        .rate(per_second(30, 30))
        .overrides(Override::Fixed);
    assert!(fixed.effective_rate(Some(per_second(1, 1))).is_err());

    let tiered = ResiliencePolicy::new()
        .rate(per_second(30, 30))
        .overrides(Override::UpTo(per_second(1_000, 1_000)));
    assert!(tiered.effective_rate(Some(per_second(500, 500))).is_ok());
    assert!(
        tiered
            .effective_rate(Some(per_second(2_000, 1_000)))
            .is_err()
    );
}

#[test]
fn settings_parse_strictly_and_publish_a_schema() {
    let parsed: RateLimitSettings = serde_json::from_value(
        serde_json::json!({ "requests": 30, "period_ms": 1000, "burst": 5 }),
    )
    .expect("valid");
    assert_eq!(parsed, RateLimitSettings::new(30, 1_000).with_burst(5));
    assert_eq!(parsed.to_rate().unwrap(), per_second(30, 5));
    for invalid in [
        serde_json::json!({ "rate": { "requests": 30 } }),
        serde_json::json!({ "rate": { "requests": 30, "period_ms": 1000, "per_second": 1 } }),
        serde_json::json!({ "rate": { "requests": 0, "period_ms": 1000 } }),
        serde_json::json!({ "requests": 30, "period_ms": 1000 }),
    ] {
        assert!(
            ResilienceOverride::from_value(Some(&invalid))
                .and_then(|document| document.requested_rate())
                .is_err(),
            "{invalid}"
        );
    }
    assert_eq!(
        ResilienceOverride::from_value(Some(&serde_json::Value::Null)).unwrap(),
        ResilienceOverride::default()
    );
    nebula_schema::schema_of::<ResilienceOverride>().expect("resilience override schema");
}

#[test]
fn override_refusals_name_the_field_and_rule_never_the_values() {
    let declared = ResiliencePolicy::new().rate(per_second(30, 30));
    let faster = ResilienceOverride::rate(RateLimitSettings::new(9_999, 1_000));
    let error = faster.apply(&declared).expect_err("tighten only");
    let message = error.to_string();
    assert!(
        message.starts_with("resilience_override.rate:"),
        "{message}"
    );
    assert!(!message.contains("9999"), "{message}");

    let fixed = declared.clone().overrides(Override::Fixed);
    let slower = ResilienceOverride::rate(RateLimitSettings::new(1, 1_000));
    assert!(slower.apply(&fixed).is_err());
    assert_eq!(
        slower.apply(&declared).unwrap(),
        Some(per_second(1, 1)),
        "a slower rate is a tightening"
    );
    assert_eq!(
        ResilienceOverride::default().apply(&declared).unwrap(),
        Some(per_second(30, 30)),
        "no override enforces the declared rate"
    );
}

#[tokio::test(start_paused = true)]
async fn ready_waits_within_the_deadline_and_fails_fast_beyond_it() {
    let limiter = limiter(per_second(10, 1));
    limiter.ready(None).await.expect("free");
    let started = Instant::now();
    limiter
        .ready(Some(std::time::Instant::now() + Duration::from_secs(1)))
        .await
        .expect("slot within the deadline");
    assert_eq!(started.elapsed(), Duration::from_millis(100));

    let started = Instant::now();
    let error = limiter
        .ready(Some(std::time::Instant::now()))
        .await
        .expect_err("next slot is 100 ms away, the deadline is now");
    assert_eq!(started.elapsed(), Duration::ZERO, "no pointless wait");
    assert!(matches!(
        error.kind(),
        ErrorKind::Exhausted { retry_after: Some(after) } if *after == Duration::from_millis(100)
    ));
}

#[tokio::test(start_paused = true)]
async fn penalty_is_capped_by_the_policy() {
    let limiter = limiter(per_second(10, 1));
    limiter
        .penalize(Duration::from_hours(1))
        .await
        .expect("penalty applies");
    let started = Instant::now();
    limiter
        .ready(None)
        .await
        .expect("waits out the capped penalty");
    assert_eq!(started.elapsed(), Duration::from_mins(1));
}

#[tokio::test(start_paused = true)]
async fn a_throttled_call_pauses_the_quota_for_its_retry_after() {
    let limits = limiter(per_second(100, 1));
    limits.ready(None).await.expect("the call's permit");
    report(&limits, throttled(Duration::from_secs(30)), None).await;
    assert_eq!(wait_for_slot(&limits).await, Duration::from_secs(30));
}

#[tokio::test(start_paused = true)]
async fn unsignalled_throttling_backs_off_exponentially_and_resets() {
    let limits = limiter(per_second(100, 1));
    let unsignalled = Verdict::Throttled { retry_after: None };
    // Each step is jittered over its upper half: 0.5–1 s, 1–2 s, 2–4 s.
    // Waits include one 10 ms emission interval of the 100/s rate.
    let within = |wait: Duration, step: u64| {
        let step = Duration::from_secs(step);
        wait >= step / 2 && wait <= step + Duration::from_millis(10)
    };
    limits.ready(None).await.expect("the first call's permit");
    for step in [1, 2, 4] {
        report(&limits, unsignalled, None).await;
        let wait = wait_for_slot(&limits).await;
        assert!(within(wait, step), "step {step} s waited {wait:?}");
    }
    // Any other outcome, success or not, resets the backoff.
    report(&limits, Verdict::Pass, None).await;
    limits.ready(None).await.expect("the next call's permit");
    report(&limits, unsignalled, None).await;
    let wait = wait_for_slot(&limits).await;
    assert!(within(wait, 1), "after a reset waited {wait:?}");
}

#[tokio::test(start_paused = true)]
async fn one_keys_refusals_do_not_escalate_another_keys_backoff() {
    let (limits, _) = chat_limiter(per_second(100, 100));
    let refused = Verdict::KeyThrottled { retry_after: None };
    // Chat 1 is refused three times; its pauses escalate.
    for _ in 0..3 {
        limits
            .ready_for("chat_id", 1, None)
            .await
            .expect("chat 1 admitted");
        report(&limits, refused, Some(("chat_id", "1"))).await;
    }
    // Chat 2's first refusal starts from the first step, 0.5–1 s.
    limits
        .ready_for("chat_id", 2, None)
        .await
        .expect("chat 2 admitted");
    report(&limits, refused, Some(("chat_id", "2"))).await;
    let started = Instant::now();
    limits
        .ready_for("chat_id", 2, None)
        .await
        .expect("admitted after its own pause");
    assert!(
        started.elapsed() <= Duration::from_secs(1) + Duration::from_millis(10),
        "chat 2 waited {:?}, escalated by chat 1",
        started.elapsed()
    );
}

#[tokio::test(start_paused = true)]
async fn a_limiter_without_a_rate_only_honours_pauses() {
    let limits = ResourceLimiter::detached();
    assert_eq!(limits.rate(), None);
    for _ in 0..1_000 {
        assert_eq!(wait_for_slot(&limits).await, Duration::ZERO);
    }
    report(&limits, throttled(Duration::from_secs(20)), None).await;
    let error = limits
        .ready(Some(std::time::Instant::now()))
        .await
        .expect_err("paused past the deadline");
    assert!(matches!(
        error.kind(),
        ErrorKind::Exhausted { retry_after: Some(after) } if *after == Duration::from_secs(20)
    ));
    assert_eq!(wait_for_slot(&limits).await, Duration::from_secs(20));
    assert_eq!(wait_for_slot(&limits).await, Duration::ZERO);
}

#[test]
fn profile_names_are_stable() {
    assert_eq!(RateLimitProfile::PausesOnly.as_str(), "pauses_only");
    assert_eq!(RateLimitProfile::PerAcquire.as_str(), "per_acquire");
    assert_eq!(RateLimitProfile::PerAttempt.as_str(), "per_attempt");
}

#[test]
fn a_managed_facade_latches_per_attempt_for_good() {
    let detached = ResourceLimiter::detached();
    assert_eq!(detached.profile(), RateLimitProfile::PausesOnly);
    detached.latch_per_attempt();
    assert_eq!(detached.profile(), RateLimitProfile::PerAttempt);

    let limits = limiter(per_second(1, 1));
    assert_eq!(limits.profile(), RateLimitProfile::PerAcquire);
    limits.latch_per_attempt();
    assert_eq!(limits.profile(), RateLimitProfile::PerAttempt);
    limits.latch_per_attempt();
    assert_eq!(limits.profile(), RateLimitProfile::PerAttempt);
}

/// Once managed attempts book the quota, an acquire books nothing: the
/// permit stays for the first attempt.
#[tokio::test(start_paused = true)]
async fn an_acquire_after_the_per_attempt_latch_books_nothing() {
    let limits = limiter(per_second(1, 1));
    limits.latch_per_attempt();
    let started = Instant::now();
    for _ in 0..3 {
        limits
            .ready_to_acquire(None)
            .await
            .expect("acquire honours pauses only");
    }
    limits
        .ready_weighted(1, None)
        .await
        .expect("the attempt books the one permit");
    assert_eq!(started.elapsed(), Duration::ZERO);
}

/// A weighted booking takes all its permits in one slot.
#[tokio::test(start_paused = true)]
async fn a_weighted_booking_takes_all_its_permits() {
    let limits = limiter(per_second(1, 3));
    let started = Instant::now();
    limits
        .ready_weighted(3, None)
        .await
        .expect("fits the burst");
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(
        wait_for_slot(&limits).await,
        Duration::from_secs(1),
        "three permits drained the burst"
    );

    let light = limiter(per_second(1, 3));
    light.ready_weighted(1, None).await.expect("one permit");
    assert_eq!(
        wait_for_slot(&light).await,
        Duration::ZERO,
        "one permit left the burst"
    );
}

#[tokio::test(start_paused = true)]
async fn a_cost_above_the_burst_is_a_permanent_error() {
    let limits = limiter(per_second(1, 3));
    let error = limits
        .ready_weighted(4, None)
        .await
        .expect_err("4 permits can never be granted at once");
    assert_eq!(*error.kind(), ErrorKind::Permanent);
    assert!(
        error
            .to_string()
            .contains("4 permits exceed the burst of 3"),
        "{error}"
    );
    assert_eq!(
        wait_for_slot(&limits).await,
        Duration::ZERO,
        "nothing was booked"
    );
}

/// A weighted keyed booking takes its permits from both the key and the
/// account, and the key's burst bounds it.
#[tokio::test(start_paused = true)]
async fn a_weighted_keyed_booking_books_the_key_and_the_account() {
    let (limits, _store) = chat_limiter(per_second(1, 3));
    limits
        .ready_for_weighted("chat_id", "7", 1, None)
        .await
        .expect("one permit of the chat and of the account");
    limits
        .ready_weighted(2, None)
        .await
        .expect("two account permits left");
    assert_eq!(
        wait_for_slot(&limits).await,
        Duration::from_secs(1),
        "the keyed call took one account permit"
    );

    let error = limits
        .ready_for_weighted("chat_id", "8", 2, None)
        .await
        .expect_err("the chat's burst is one");
    assert_eq!(*error.kind(), ErrorKind::Permanent);
    assert!(
        error
            .to_string()
            .contains("2 permits exceed the burst of 1"),
        "{error}"
    );
}

/// A quota wait raced under a generation ends when the generation closes
/// or the unit is cancelled, closing first; otherwise the slot comes.
#[tokio::test(start_paused = true)]
async fn a_wait_under_a_generation_ends_when_it_closes_or_is_cancelled() {
    use tokio_util::sync::CancellationToken;

    use crate::runtime::admission::{AdmissionCell, SuspensionFloor};

    let limits = limiter(per_second(1, 1));
    limits.ready(None).await.expect("drains the burst");

    let cell = AdmissionCell::default();
    let generation = cell.current().expect("open");
    let cancel = CancellationToken::new();
    let started = Instant::now();
    limits
        .wait_under(&generation, Some(&cancel), limits.ready_weighted(1, None))
        .await
        .expect("the slot comes while the generation is open");
    assert_eq!(started.elapsed(), Duration::from_secs(1));

    cancel.cancel();
    let error = limits
        .wait_under(&generation, Some(&cancel), limits.ready_weighted(1, None))
        .await
        .expect_err("cancelled");
    assert_eq!(*error.kind(), ErrorKind::Cancelled);

    let _ = cell.suspend(
        "api",
        crate::CredentialUnavailableReason::ReauthRequired,
        SuspensionFloor::default(),
    );
    let error = limits
        .wait_under(&generation, Some(&cancel), std::future::ready(Ok(())))
        .await
        .expect_err("closing wins over a ready slot and a fired cancel");
    assert!(
        matches!(
            error.kind(),
            ErrorKind::CredentialUnavailable {
                reason: crate::CredentialUnavailableReason::ReauthRequired
            }
        ),
        "{error}"
    );

    let retired = AdmissionCell::default();
    let held = retired.current().expect("open");
    retired.retire();
    let error = limits
        .wait_under(&held, None, std::future::ready(Ok(())))
        .await
        .expect_err("a retired row admits nothing");
    assert_eq!(*error.kind(), ErrorKind::Cancelled);
}

#[tokio::test(start_paused = true)]
async fn each_chat_has_its_own_limit_under_the_account_limit() {
    let (limits, _) = chat_limiter(per_second(100, 100));
    limits.ready_for("chat_id", 42, None).await.expect("free");
    let started = Instant::now();
    limits
        .ready_for("chat_id", 7, None)
        .await
        .expect("another chat");
    assert_eq!(started.elapsed(), Duration::ZERO, "chats do not share");
    limits
        .ready_for("chat_id", 42, None)
        .await
        .expect("waits for its chat");
    assert_eq!(started.elapsed(), Duration::from_secs(1));

    let error = limits
        .ready_for("chat_id", 42, Some(std::time::Instant::now()))
        .await
        .expect_err("the chat's next slot is a second away");
    assert!(matches!(error.kind(), ErrorKind::Exhausted { .. }));
}

#[tokio::test(start_paused = true)]
async fn the_account_limit_still_binds_keyed_calls() {
    // The account allows one call per second; chats would allow more.
    let (limits, _) = chat_limiter(per_second(1, 1));
    limits.ready_for("chat_id", 1, None).await.expect("free");
    let error = limits
        .ready_for("chat_id", 2, Some(std::time::Instant::now()))
        .await
        .expect_err("a fresh chat, but the account is spent");
    assert!(matches!(error.kind(), ErrorKind::Exhausted { .. }));
    // The refused call gave its chat slot back: chat 2 is still free once
    // the account allows.
    let started = Instant::now();
    limits
        .ready_for("chat_id", 2, None)
        .await
        .expect("admitted");
    assert_eq!(started.elapsed(), Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn a_key_throttle_pauses_only_that_key() {
    let (limits, _) = chat_limiter(per_second(100, 100));
    limits
        .ready_for("chat_id", 42, None)
        .await
        .expect("the refused call's permit");
    let refused = Verdict::KeyThrottled {
        retry_after: Some(Duration::from_secs(20)),
    };
    report(&limits, refused, Some(("chat_id", "42"))).await;
    let started = Instant::now();
    limits
        .ready_for("chat_id", 7, None)
        .await
        .expect("other chats and the account are not paused");
    assert_eq!(started.elapsed(), Duration::ZERO);
    limits
        .ready_for("chat_id", 42, None)
        .await
        .expect("the paused chat waits it out");
    assert_eq!(started.elapsed(), Duration::from_secs(20));
}

#[tokio::test(start_paused = true)]
async fn an_undeclared_dimension_is_a_programming_error() {
    let (limits, _) = chat_limiter(per_second(100, 100));
    let error = limits
        .ready_for("user_id", 1, None)
        .await
        .expect_err("not declared");
    assert_eq!(error.kind(), &ErrorKind::Permanent);
    let error = limiter(per_second(1, 1))
        .ready_for("chat_id", 1, None)
        .await
        .expect_err("no per-key limits at all");
    assert_eq!(error.kind(), &ErrorKind::Permanent);
}

#[test]
fn key_values_are_hashed_before_they_reach_a_store() {
    let keyed = KeyedLimits::new(
        Arc::new(MemoryLimitStore::new()),
        LimitKey::new("acct:tenant").unwrap(),
        vec![("email", per_second(1, 1))],
    );
    let (key, _) = keyed
        .limit_for("email", "alice@example.com")
        .expect("valid");
    assert!(key.as_str().starts_with("acct:tenant:k:email:"));
    assert!(!key.as_str().contains("alice"), "{key:?}");
    let (again, _) = keyed.limit_for("email", "alice@example.com").unwrap();
    let (other, _) = keyed.limit_for("email", "bob@example.com").unwrap();
    assert_eq!(key, again, "stable across calls and processes");
    assert_ne!(key, other);
}

#[test]
fn keyed_overrides_follow_the_policy_per_dimension() {
    let policy = ResiliencePolicy::new()
        .rate(per_second(30, 30))
        .keyed("chat_id", per_second(1, 1));
    assert_eq!(
        policy.effective_keyed(&[]).unwrap(),
        vec![("chat_id", per_second(1, 1))]
    );
    let slower = Rate::new(nz(1), Duration::from_secs(2)).unwrap();
    assert_eq!(
        policy
            .effective_keyed(&[("chat_id".to_owned(), slower)])
            .unwrap(),
        vec![("chat_id", slower)]
    );
    let error = policy
        .effective_keyed(&[("chat_id".to_owned(), per_second(5, 1))])
        .expect_err("tighten only");
    assert!(error.to_string().contains("resilience_override.keyed:"));
    let error = policy
        .effective_keyed(&[("secret-dimension".to_owned(), slower)])
        .expect_err("undeclared");
    assert!(!error.to_string().contains("secret-dimension"), "{error}");

    // `UpTo` lets a dimension rise to its own declared rate, no further.
    let tiered = policy.overrides(Override::UpTo(per_second(1_000, 1_000)));
    assert!(
        tiered
            .effective_keyed(&[("chat_id".to_owned(), per_second(2, 1))])
            .is_err()
    );
}

#[test]
fn override_documents_carry_keyed_limits() {
    let document = ResilienceOverride::from_value(Some(&serde_json::json!({
        "keyed": [{ "dimension": "chat_id", "rate": { "requests": 1, "period_ms": 2000 } }]
    })))
    .expect("valid");
    let policy = ResiliencePolicy::new().keyed("chat_id", per_second(1, 1));
    assert_eq!(
        document.apply_keyed(&policy).unwrap(),
        vec![("chat_id", Rate::new(nz(1), Duration::from_secs(2)).unwrap())]
    );
    let twice = ResilienceOverride::default()
        .with_keyed("chat_id", RateLimitSettings::new(1, 2_000))
        .with_keyed("chat_id", RateLimitSettings::new(1, 3_000));
    assert!(twice.requested_keyed().is_err(), "a dimension named twice");
}

#[test]
fn retry_after_header_parses_seconds_and_http_dates() {
    assert_eq!(
        retry_after_from_header(" 120 "),
        Some(Duration::from_mins(2))
    );
    assert_eq!(
        retry_after_from_header("Wed, 21 Oct 2015 07:28:00 GMT"),
        Some(Duration::ZERO),
        "a date in the past means now"
    );
    let in_an_hour =
        httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_hours(1));
    let parsed = retry_after_from_header(&in_an_hour).expect("an HTTP date");
    assert!(parsed > Duration::from_mins(59) && parsed <= Duration::from_hours(1));
    assert_eq!(retry_after_from_header("-1"), None);
    assert_eq!(retry_after_from_header("soon"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_callers_never_exceed_the_burst() {
    // One request per hour: within the test only the burst can pass.
    let rate = Rate::new(nz(1), Duration::from_hours(1))
        .unwrap()
        .with_burst(nz(5))
        .unwrap();
    let limiter = Arc::new(limiter(rate));
    let barrier = Arc::new(tokio::sync::Barrier::new(64));
    let mut handles = Vec::new();
    for _ in 0..64 {
        let limiter = Arc::clone(&limiter);
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            // A second of deadline: the slot after the burst is an hour
            // away, and a deadline already passed would refuse even the
            // burst.
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            limiter.ready(Some(deadline)).await.is_ok()
        }));
    }
    let mut admitted = 0;
    for handle in handles {
        if handle.await.expect("task") {
            admitted += 1;
        }
    }
    assert_eq!(
        admitted, 5,
        "exactly the burst is admitted under contention"
    );
}

/// A penalty cap as large as `Duration::MAX` pauses without overflowing
/// the pause deadline, for the account and for a key.
#[tokio::test(start_paused = true)]
async fn an_unbounded_penalty_cap_saturates() {
    let store: Arc<dyn ErasedLimitStore> = Arc::new(MemoryLimitStore::new());
    let base = LimitKey::new("acct:test").unwrap();
    let limits = ResourceLimiter::new(
        Some(Quota::new(
            Arc::clone(&store),
            base.clone(),
            per_second(100, 100),
        )),
        Some(KeyedLimits::new(
            store,
            base,
            vec![("chat_id", per_second(1, 1))],
        )),
        Duration::MAX,
        ResourceKey::new("test.resource").unwrap(),
        Arc::new(EventBus::new(16)),
    );
    limits
        .penalize_for("chat_id", 1, Duration::MAX)
        .await
        .expect("a key pause saturates");
    limits
        .penalize(Duration::MAX)
        .await
        .expect("an account pause saturates");
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let error = limits
        .ready(Some(deadline))
        .await
        .expect_err("paused far past the deadline");
    assert!(
        matches!(error.kind(), ErrorKind::Exhausted { .. }),
        "{error}"
    );
}

/// A wake-up scheduled within the deadline but run after it (a busy
/// executor) does not admit the call.
#[tokio::test(flavor = "current_thread")]
async fn a_late_wake_up_past_the_deadline_is_refused() {
    let limits = limiter(Rate::new(nz(1), Duration::from_millis(20)).unwrap());
    limits.ready(None).await.expect("the burst passes");
    let deadline = std::time::Instant::now() + Duration::from_millis(40);
    let waiter = tokio::spawn(async move { limits.ready(Some(deadline)).await });
    // Let the waiter book its slot and go to sleep, then hold the only
    // executor thread past the deadline.
    tokio::task::yield_now().await;
    std::thread::sleep(Duration::from_millis(80));
    let error = waiter
        .await
        .expect("waiter task")
        .expect_err("woke after the deadline");
    assert!(
        matches!(error.kind(), ErrorKind::Exhausted { .. }),
        "{error}"
    );
}

/// Behind an account backlog, calls for one key still keep that key's
/// spacing: each runs at an instant both limits allow, not at the later
/// of two slots booked apart.
#[tokio::test(start_paused = true)]
async fn an_account_backlog_does_not_bunch_one_keys_calls() {
    let account = Rate::new(nz(10), Duration::from_secs(1))
        .unwrap()
        .with_burst(nz(1))
        .unwrap();
    let (limits, store) = chat_limiter(account);
    nebula_resilience::rate_limiter::gcra::LimitStore::penalize(
        &*store,
        &LimitKey::new("acct:test").unwrap(),
        &account,
        Duration::from_secs(10),
        Duration::from_mins(1),
    )
    .await
    .unwrap();

    let started = Instant::now();
    let call = || {
        let limits = Arc::clone(&limits);
        async move {
            limits
                .ready_for("chat_id", 42, None)
                .await
                .expect("admitted");
            started.elapsed()
        }
    };
    let (first, second) = tokio::join!(call(), call());
    let (first, second) = (first.min(second), first.max(second));
    assert!(first >= Duration::from_secs(10), "{first:?}");
    assert!(
        second.saturating_sub(first) >= Duration::from_secs(1),
        "the chat's calls stay a second apart: {first:?}, {second:?}"
    );
}

/// A key's pause reaches a caller of this limiter already sleeping on that
/// key, however many other keys are paused.
#[tokio::test(start_paused = true)]
async fn a_key_pause_reaches_its_sleeping_caller_past_many_paused_keys() {
    let (limits, _) = chat_limiter(per_second(10_000, 10_000));
    for chat in 0..5_000 {
        limits
            .penalize_for("chat_id", chat, Duration::from_secs(30))
            .await
            .unwrap();
    }
    limits
        .ready_for("chat_id", "target", None)
        .await
        .expect("the chat's first slot");
    let started = Instant::now();
    let sleeper = tokio::spawn({
        let limits = Arc::clone(&limits);
        async move { limits.ready_for("chat_id", "target", None).await }
    });
    // The sleeper books the chat's next slot, one second out.
    tokio::task::yield_now().await;
    limits
        .penalize_for("chat_id", "target", Duration::from_secs(20))
        .await
        .unwrap();
    sleeper.await.unwrap().expect("admitted after the pause");
    assert!(
        started.elapsed() >= Duration::from_secs(20),
        "woke at {:?}",
        started.elapsed()
    );
}

/// The caller that tries a silent service again passes the queue, but waits
/// where the service itself asked for a pause.
#[tokio::test(start_paused = true)]
async fn the_try_of_a_silent_service_waits_for_pauses_only() {
    let (limits, _) = chat_limiter(per_second(1, 1));
    let queue: Vec<_> = (0..5)
        .map(|chat| keyed_caller(&limits, chat, Instant::now()))
        .collect();
    tokio::task::yield_now().await;
    let tried = async |chat: &str, deadline: Option<Duration>| {
        let asked = Instant::now();
        let deadline = deadline.map(|left| (asked + left).into_std());
        let key = Some(("chat_id", chat));
        let outcome = limits.ready_to_try(key, deadline).await;
        outcome.map(|()| asked.elapsed().as_secs())
    };
    assert_eq!(tried("7", None).await.unwrap(), 0, "five are ahead");

    limits
        .penalize_for("chat_id", 7, Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(tried("8", None).await.unwrap(), 0, "another chat");
    let soon = Some(Duration::from_secs(5));
    let refused = tried("7", soon).await.expect_err("ends too late");
    assert!(
        matches!(refused.kind(), ErrorKind::Exhausted { .. }),
        "{refused}"
    );
    assert_eq!(tried("7", None).await.unwrap(), 20, "the chat's pause");

    limits.penalize(Duration::from_secs(30)).await.unwrap();
    assert_eq!(tried("8", None).await.unwrap(), 30, "the account's pause");
    for caller in queue {
        caller.await.unwrap();
    }
}

/// Every key keeps its own run of refusals, however many keys there are.
#[tokio::test(start_paused = true)]
async fn refusal_runs_are_exact_per_key() {
    let (limits, _) = chat_limiter(per_second(10_000, 10_000));
    let values: Vec<String> = (0..200).map(|chat| chat.to_string()).collect();
    for value in &values {
        let refused = Verdict::KeyThrottled { retry_after: None };
        report(&limits, refused, Some(("chat_id", value))).await;
    }
    {
        let runs = limits.key_refusals.lock().unwrap();
        assert_eq!(runs.len(), values.len());
        assert!(
            runs.values().all(|run| run.count == 1),
            "no key shares a run"
        );
    }
    report(&limits, Verdict::Pass, Some(("chat_id", &values[0]))).await;
    let runs = limits.key_refusals.lock().unwrap();
    assert_eq!(
        runs.len(),
        values.len() - 1,
        "a pass ends only that key's run"
    );
}

/// A deadline that has already passed refuses the call even when a slot is
/// free right away.
#[tokio::test(start_paused = true)]
async fn an_expired_deadline_refuses_an_immediate_slot() {
    let limits = limiter(per_second(10, 10));
    let expired = std::time::Instant::now()
        .checked_sub(Duration::from_millis(1))
        .expect("an instant a millisecond ago");
    let error = limits
        .ready(Some(expired))
        .await
        .expect_err("past the deadline");
    assert!(
        matches!(error.kind(), ErrorKind::Exhausted { .. }),
        "{error}"
    );
}

/// Books like the in-memory store but cannot record a penalty.
struct PenaltyFails(MemoryLimitStore);

impl nebula_resilience::rate_limiter::gcra::LimitStore for PenaltyFails {
    async fn reserve(
        &self,
        key: &LimitKey,
        rate: &Rate,
        request: ReserveRequest,
    ) -> Result<Result<Grant, Denied>, LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::reserve(&self.0, key, rate, request)
            .await
    }

    async fn penalize(
        &self,
        _key: &LimitKey,
        _rate: &Rate,
        _retry_after: Duration,
        _max_penalty: Duration,
    ) -> Result<(), LimitStoreError> {
        Err(LimitStoreError::Unavailable("store down".into()))
    }

    async fn cancel(
        &self,
        key: &LimitKey,
        rate: &Rate,
        grant: &Grant,
    ) -> Result<bool, LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::cancel(&self.0, key, rate, grant).await
    }

    async fn penalty(&self, key: &LimitKey) -> Result<Duration, LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::penalty(&self.0, key).await
    }
}

/// The local pause is recorded before the store is asked, so a caller of
/// this process already sleeping honours it even when the store fails.
#[tokio::test(start_paused = true)]
async fn a_pause_holds_locally_when_the_store_cannot_record_it() {
    let limits = Arc::new(ResourceLimiter::new(
        Some(Quota::new(
            Arc::new(PenaltyFails(MemoryLimitStore::new())),
            LimitKey::new("test:row").unwrap(),
            per_second(1, 1),
        )),
        None,
        Duration::from_mins(1),
        ResourceKey::new("test.resource").unwrap(),
        Arc::new(EventBus::new(16)),
    ));
    limits.ready(None).await.expect("the burst passes");
    let started = Instant::now();
    let sleeper = tokio::spawn({
        let limits = Arc::clone(&limits);
        async move { limits.ready(None).await }
    });
    tokio::task::yield_now().await;
    limits
        .penalize(Duration::from_secs(20))
        .await
        .expect_err("the store is down");
    sleeper.await.unwrap().expect("admitted after the pause");
    assert!(
        started.elapsed() >= Duration::from_secs(20),
        "woke at {:?}",
        started.elapsed()
    );
}

/// A penalty another worker records after this caller booked holds the
/// caller back when it wakes: both limiters share one store, as two worker
/// processes share a cluster store.
#[tokio::test(start_paused = true)]
async fn a_penalty_from_another_worker_holds_back_a_booked_caller() {
    let store: Arc<dyn ErasedLimitStore> = Arc::new(MemoryLimitStore::new());
    let worker = || {
        Arc::new(ResourceLimiter::new(
            Some(Quota::new(
                Arc::clone(&store),
                LimitKey::new("acct:shared").unwrap(),
                per_second(1, 1),
            )),
            None,
            Duration::from_mins(5),
            ResourceKey::new("test.resource").unwrap(),
            Arc::new(EventBus::new(16)),
        ))
    };
    let (a, b) = (worker(), worker());
    b.ready(None).await.expect("the burst passes");
    let started = Instant::now();
    let booked = tokio::spawn({
        let b = Arc::clone(&b);
        async move { b.ready(None).await }
    });
    // B books its next slot, a second out, and sleeps.
    tokio::task::yield_now().await;
    a.penalize(Duration::from_mins(1))
        .await
        .expect("recorded in the shared store");
    booked.await.unwrap().expect("admitted after the penalty");
    assert!(
        started.elapsed() >= Duration::from_mins(1),
        "woke at {:?}",
        started.elapsed()
    );
}

/// A key's pause the store could not record is kept in this process until
/// it ends, for callers arriving after the throttled call returned.
#[tokio::test(start_paused = true)]
async fn an_unrecorded_key_pause_holds_for_later_callers() {
    let store: Arc<dyn ErasedLimitStore> = Arc::new(PenaltyFails(MemoryLimitStore::new()));
    let base = LimitKey::new("acct:test").unwrap();
    let limits = ResourceLimiter::new(
        Some(Quota::new(
            Arc::clone(&store),
            base.clone(),
            per_second(100, 100),
        )),
        Some(KeyedLimits::new(
            store,
            base,
            vec![("chat_id", per_second(100, 100))],
        )),
        Duration::from_mins(5),
        ResourceKey::new("test.resource").unwrap(),
        Arc::new(EventBus::new(16)),
    );
    limits
        .penalize_for("chat_id", 7, Duration::from_secs(30))
        .await
        .expect_err("the store is down");
    let started = Instant::now();
    limits
        .ready_for("chat_id", 7, None)
        .await
        .expect("admitted after the pause");
    assert!(
        started.elapsed() >= Duration::from_secs(30),
        "woke at {:?}",
        started.elapsed()
    );
    let other = Instant::now();
    limits
        .ready_for("chat_id", 8, None)
        .await
        .expect("another chat is not paused");
    assert_eq!(other.elapsed(), Duration::ZERO);
}

/// Books like the in-memory store, but takes ten seconds to answer.
struct SlowStore(MemoryLimitStore);

impl nebula_resilience::rate_limiter::gcra::LimitStore for SlowStore {
    async fn reserve(
        &self,
        key: &LimitKey,
        rate: &Rate,
        request: ReserveRequest,
    ) -> Result<Result<Grant, Denied>, LimitStoreError> {
        tokio::time::sleep(Duration::from_secs(10)).await;
        nebula_resilience::rate_limiter::gcra::LimitStore::reserve(&self.0, key, rate, request)
            .await
    }

    async fn penalize(
        &self,
        key: &LimitKey,
        rate: &Rate,
        retry_after: Duration,
        max_penalty: Duration,
    ) -> Result<(), LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::penalize(
            &self.0,
            key,
            rate,
            retry_after,
            max_penalty,
        )
        .await
    }

    async fn cancel(
        &self,
        key: &LimitKey,
        rate: &Rate,
        grant: &Grant,
    ) -> Result<bool, LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::cancel(&self.0, key, rate, grant).await
    }

    async fn penalty(&self, key: &LimitKey) -> Result<Duration, LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::penalty(&self.0, key).await
    }
}

/// A store slow to answer does not keep the caller past its deadline.
#[tokio::test(start_paused = true)]
async fn a_slow_store_does_not_hold_the_caller_past_its_deadline() {
    let limits = ResourceLimiter::new(
        Some(Quota::new(
            Arc::new(SlowStore(MemoryLimitStore::new())),
            LimitKey::new("test:row").unwrap(),
            per_second(10, 10),
        )),
        None,
        Duration::from_mins(1),
        ResourceKey::new("test.resource").unwrap(),
        Arc::new(EventBus::new(16)),
    );
    let started = Instant::now();
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let error = limits
        .ready(Some(deadline))
        .await
        .expect_err("the store answers too late");
    assert!(
        matches!(error.kind(), ErrorKind::Exhausted { .. }),
        "{error}"
    );
    assert!(
        started.elapsed() <= Duration::from_secs(2),
        "gave up at {:?}",
        started.elapsed()
    );
}

/// Books like the in-memory store, but never answers a penalty or a refund.
struct Hangs(MemoryLimitStore);

impl nebula_resilience::rate_limiter::gcra::LimitStore for Hangs {
    async fn reserve(
        &self,
        key: &LimitKey,
        rate: &Rate,
        request: ReserveRequest,
    ) -> Result<Result<Grant, Denied>, LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::reserve(&self.0, key, rate, request)
            .await
    }

    async fn penalize(
        &self,
        _key: &LimitKey,
        _rate: &Rate,
        _retry_after: Duration,
        _max_penalty: Duration,
    ) -> Result<(), LimitStoreError> {
        std::future::pending().await
    }

    async fn cancel(
        &self,
        _key: &LimitKey,
        _rate: &Rate,
        _grant: &Grant,
    ) -> Result<bool, LimitStoreError> {
        std::future::pending().await
    }

    async fn penalty(&self, key: &LimitKey) -> Result<Duration, LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::penalty(&self.0, key).await
    }
}

fn hanging_chat_limiter() -> (ResourceLimiter, Arc<dyn ErasedLimitStore>) {
    chat_limiter_over(Arc::new(Hangs(MemoryLimitStore::new())))
}

fn chat_limiter_over(
    store: Arc<dyn ErasedLimitStore>,
) -> (ResourceLimiter, Arc<dyn ErasedLimitStore>) {
    let base = LimitKey::new("acct:test").unwrap();
    let limits = ResourceLimiter::new(
        Some(Quota::new(
            Arc::clone(&store),
            base.clone(),
            per_second(100, 100),
        )),
        Some(KeyedLimits::new(
            Arc::clone(&store),
            base,
            vec![("chat_id", per_second(100, 100))],
        )),
        Duration::from_mins(5),
        ResourceKey::new("test.resource").unwrap(),
        Arc::new(EventBus::new(16)),
    );
    (limits, store)
}

/// A key's pause is kept when the call recording it is cancelled while the
/// store write is pending: that write may never land.
#[tokio::test(start_paused = true)]
async fn a_key_pause_survives_a_cancelled_recording() {
    let (limits, _) = hanging_chat_limiter();
    let recording = tokio::time::timeout(
        Duration::from_millis(10),
        limits.penalize_for("chat_id", 7, Duration::from_secs(30)),
    )
    .await;
    assert!(recording.is_err(), "the store never answers");
    let started = Instant::now();
    limits
        .ready_for("chat_id", 7, None)
        .await
        .expect("admitted after the pause");
    assert!(
        started.elapsed() >= Duration::from_secs(29),
        "woke at {:?}",
        started.elapsed()
    );
}

/// Background refunds are bounded in number and in time, so a stalled
/// store cannot pile them up.
#[tokio::test(start_paused = true)]
async fn background_refunds_are_bounded() {
    let (limits, store) = hanging_chat_limiter();
    let key = LimitKey::new("acct:test").unwrap();
    let rate = per_second(100, 100);
    let grant = Grant {
        wait: Duration::ZERO,
        permits: 1,
        allow_at: 0,
        end_tat: 0,
        seq: 0,
    };
    for _ in 0..100 {
        limits.release(&store, &key, &rate, grant);
    }
    tokio::task::yield_now().await;
    assert_eq!(
        limits.refunds.load(Ordering::SeqCst),
        MAX_PENDING_REFUNDS,
        "at most the bound run at once; the rest lapse"
    );
    tokio::time::sleep(REFUND_BUDGET + Duration::from_millis(10)).await;
    assert_eq!(
        limits.refunds.load(Ordering::SeqCst),
        0,
        "each is abandoned after its budget"
    );
}

/// Books like the in-memory store, but unwinds out of every refund.
struct RefundPanics(MemoryLimitStore);

impl nebula_resilience::rate_limiter::gcra::LimitStore for RefundPanics {
    async fn reserve(
        &self,
        key: &LimitKey,
        rate: &Rate,
        request: ReserveRequest,
    ) -> Result<Result<Grant, Denied>, LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::reserve(&self.0, key, rate, request)
            .await
    }

    async fn penalize(
        &self,
        key: &LimitKey,
        rate: &Rate,
        retry_after: Duration,
        max_penalty: Duration,
    ) -> Result<(), LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::penalize(
            &self.0,
            key,
            rate,
            retry_after,
            max_penalty,
        )
        .await
    }

    async fn cancel(
        &self,
        _key: &LimitKey,
        _rate: &Rate,
        _grant: &Grant,
    ) -> Result<bool, LimitStoreError> {
        panic!("a careless store unwinds out of a refund");
    }

    async fn penalty(&self, key: &LimitKey) -> Result<Duration, LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::penalty(&self.0, key).await
    }
}

/// A store that panics in a refund gives its background slot back: the
/// bound on pending refunds never shrinks, however many refunds unwind.
#[tokio::test]
async fn a_panicking_refund_gives_its_slot_back() {
    let (limits, store) = chat_limiter_over(Arc::new(RefundPanics(MemoryLimitStore::new())));
    let key = LimitKey::new("acct:test").unwrap();
    let rate = per_second(100, 100);
    let grant = Grant {
        wait: Duration::ZERO,
        permits: 1,
        allow_at: 0,
        end_tat: 0,
        seq: 0,
    };
    // More rounds than the bound: a leaked slot per panic would end with
    // every slot taken and later refunds silently skipped.
    for _ in 0..3 {
        for _ in 0..MAX_PENDING_REFUNDS {
            limits.release(&store, &key, &rate, grant);
        }
        for _ in 0..1_000 {
            if limits.refunds.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            limits.refunds.load(Ordering::SeqCst),
            0,
            "every unwound refund returned its slot"
        );
    }
}

/// The permit an acquire books before the per-attempt latch is never
/// reused: the first attempt after it books its own, however late it comes,
/// so an attempt right after it keeps its spacing.
#[tokio::test(start_paused = true)]
async fn a_late_first_attempt_after_a_pre_latch_acquire_books_its_own_slot() {
    let limits = limiter(per_second(1, 1));
    limits
        .ready_to_acquire(None)
        .await
        .expect("the pre-latch acquire books");
    limits.latch_per_attempt();
    // The unit gets to its first attempt well after the acquire's slot.
    tokio::time::sleep(Duration::from_secs(2)).await;
    limits
        .ready_weighted(1, None)
        .await
        .expect("books its own slot");
    let first_at = Instant::now();
    limits
        .ready_weighted(1, None)
        .await
        .expect("books the next slot");
    assert_eq!(
        first_at.elapsed(),
        Duration::from_secs(1),
        "two attempts never run in one slot"
    );
}

/// Right after a pre-latch acquire its permit is spent and the first
/// attempt waits for its own: the limit errs on sending less.
#[tokio::test(start_paused = true)]
async fn a_pre_latch_acquires_permit_is_not_reused_by_the_first_attempt() {
    let limits = limiter(per_second(1, 1));
    limits
        .ready_to_acquire(None)
        .await
        .expect("the pre-latch acquire books");
    limits.latch_per_attempt();
    let started = Instant::now();
    limits
        .ready_weighted(1, None)
        .await
        .expect("books its own slot");
    assert_eq!(started.elapsed(), Duration::from_secs(1));
}

/// Once latched per attempt, an acquire still never passes its deadline.
#[tokio::test(start_paused = true)]
async fn a_latched_acquire_keeps_its_deadline() {
    let limits = limiter(per_second(1, 1));
    limits.latch_per_attempt();
    let expired = std::time::Instant::now()
        .checked_sub(Duration::from_millis(1))
        .expect("an instant a millisecond ago");
    let error = limits
        .ready_to_acquire(Some(expired))
        .await
        .expect_err("past the deadline");
    assert!(
        matches!(error.kind(), ErrorKind::Exhausted { .. }),
        "{error}"
    );
}

/// Callers that booked before a penalty keep their spacing after it: each
/// books again once the pause is over instead of all running at its end.
#[tokio::test(start_paused = true)]
async fn callers_behind_a_penalty_keep_their_spacing() {
    let limits = Arc::new(limiter(per_second(1, 1)));
    limits.ready(None).await.expect("the burst passes");
    let started = Instant::now();
    let callers: Vec<_> = (0..2)
        .map(|_| {
            let limits = Arc::clone(&limits);
            tokio::spawn(async move {
                limits.ready(None).await.expect("admitted");
                started.elapsed()
            })
        })
        .collect();
    tokio::task::yield_now().await;
    limits
        .penalize(Duration::from_secs(5))
        .await
        .expect("recorded");
    let mut done = Vec::new();
    for caller in callers {
        done.push(caller.await.unwrap());
    }
    done.sort();
    assert!(done[0] >= Duration::from_secs(5), "{done:?}");
    assert!(
        done[1].saturating_sub(done[0]) >= Duration::from_millis(999),
        "still a second apart after the pause: {done:?}"
    );
}

/// Account and key slots align even when both intervals are equal: a
/// replaced slot still in the future is returned before the rebook, so the
/// two meet within a round or two instead of chasing each other until the
/// alignment gives up. (A slot already due cannot be returned, so the
/// meeting point may be one interval later than ideal: never earlier.)
#[tokio::test(start_paused = true)]
async fn equal_account_and_key_intervals_still_align() {
    let (limits, _) = chat_limiter(per_second(1, 1));
    limits.ready(None).await.expect("the account's first slot");
    tokio::time::advance(Duration::from_millis(500)).await;
    let started = Instant::now();
    limits
        .ready_for("chat_id", 42, None)
        .await
        .expect("both limits agree on a slot");
    assert!(
        started.elapsed() >= Duration::from_millis(500)
            && started.elapsed() <= Duration::from_secs(1),
        "admitted at {:?}",
        started.elapsed()
    );
    // And the next call for the chat still keeps both limits' spacing.
    let first = started.elapsed();
    limits
        .ready_for("chat_id", 42, None)
        .await
        .expect("the next slot");
    assert!(
        started.elapsed().saturating_sub(first) >= Duration::from_secs(1),
        "a second apart"
    );
}

/// When a full in-process store puts both the account and the key on its
/// shared overflow limit, alignment cannot meet on one slot; the call still
/// goes through instead of failing every time.
#[tokio::test(start_paused = true)]
async fn alignment_on_a_full_store_still_admits() {
    let store = Arc::new(MemoryLimitStore::with_max_keys(1));
    nebula_resilience::rate_limiter::gcra::LimitStore::reserve(
        &*store,
        &LimitKey::new("occupant").unwrap(),
        &Rate::new(nz(1), Duration::from_hours(1)).unwrap(),
        ReserveRequest::new(1, Duration::ZERO),
    )
    .await
    .unwrap()
    .unwrap();
    let shared: Arc<dyn ErasedLimitStore> = store;
    let base = LimitKey::new("acct:test").unwrap();
    let limits = ResourceLimiter::new(
        Some(Quota::new(
            Arc::clone(&shared),
            base.clone(),
            per_second(1, 1),
        )),
        Some(KeyedLimits::new(
            shared,
            base,
            vec![("chat_id", per_second(1, 1))],
        )),
        Duration::from_mins(1),
        ResourceKey::new("test.resource").unwrap(),
        Arc::new(EventBus::new(16)),
    );
    for _ in 0..3 {
        limits
            .ready_for(
                "chat_id",
                7,
                Some(std::time::Instant::now() + Duration::from_secs(30)),
            )
            .await
            .expect("admitted on the overflow limit");
    }
}

/// With per-key limits but no account rate, callers behind an account
/// pause keep their key's spacing after it instead of all running as it
/// ends.
#[tokio::test(start_paused = true)]
async fn key_calls_behind_an_account_pause_keep_their_spacing() {
    let limits = Arc::new(ResourceLimiter::new(
        None,
        Some(KeyedLimits::new(
            Arc::new(MemoryLimitStore::new()),
            LimitKey::new("acct:test").unwrap(),
            vec![("chat_id", per_second(1, 1))],
        )),
        Duration::from_mins(1),
        ResourceKey::new("test.resource").unwrap(),
        Arc::new(EventBus::new(16)),
    ));
    limits
        .penalize(Duration::from_secs(5))
        .await
        .expect("local pause");
    let started = Instant::now();
    let callers: Vec<_> = (0..2)
        .map(|_| {
            let limits = Arc::clone(&limits);
            tokio::spawn(async move {
                limits
                    .ready_for("chat_id", 7, None)
                    .await
                    .expect("admitted");
                started.elapsed()
            })
        })
        .collect();
    let mut done = Vec::new();
    for caller in callers {
        done.push(caller.await.unwrap());
    }
    done.sort();
    assert!(done[0] >= Duration::from_secs(5), "{done:?}");
    assert!(
        done[1].saturating_sub(done[0]) >= Duration::from_millis(999),
        "the chat's calls stay a second apart after the pause: {done:?}"
    );
}

/// A refusal attributed to one quota ends the other quota's run: the call
/// that quota admitted breaks its streak of consecutive refusals.
#[tokio::test(start_paused = true)]
async fn a_refusal_on_one_quota_ends_the_other_quotas_run() {
    let (limits, _) = chat_limiter(per_second(10_000, 10_000));
    let chat = Some(("chat_id", "1"));
    report(&limits, Verdict::Throttled { retry_after: None }, chat).await;
    report(&limits, Verdict::Throttled { retry_after: None }, chat).await;
    assert_eq!(limits.refusals.lock().unwrap().count, 2);

    report(&limits, Verdict::KeyThrottled { retry_after: None }, chat).await;
    assert_eq!(
        limits.refusals.lock().unwrap().count,
        0,
        "a key-level refusal means the account quota admitted the call"
    );
    assert_eq!(limits.key_refusals.lock().unwrap().len(), 1);

    report(&limits, Verdict::Throttled { retry_after: None }, chat).await;
    assert!(
        limits.key_refusals.lock().unwrap().is_empty(),
        "an account-level refusal means this key's quota admitted the call"
    );
    assert_eq!(limits.refusals.lock().unwrap().count, 1);
}

/// A limit store whose penalty writes never finish.
struct StalledPenalties(MemoryLimitStore);

impl ErasedLimitStore for StalledPenalties {
    fn reserve_boxed<'a>(
        &'a self,
        key: &'a LimitKey,
        rate: &'a Rate,
        request: ReserveRequest,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<Result<Grant, Denied>, LimitStoreError>> + Send + 'a>,
    > {
        self.0.reserve_boxed(key, rate, request)
    }

    fn penalize_boxed<'a>(
        &'a self,
        _key: &'a LimitKey,
        _rate: &'a Rate,
        _retry_after: Duration,
        _max_penalty: Duration,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), LimitStoreError>> + Send + 'a>> {
        Box::pin(std::future::pending())
    }

    fn cancel_boxed<'a>(
        &'a self,
        key: &'a LimitKey,
        rate: &'a Rate,
        grant: &'a Grant,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<bool, LimitStoreError>> + Send + 'a>> {
        self.0.cancel_boxed(key, rate, grant)
    }

    fn penalty_boxed<'a>(
        &'a self,
        key: &'a LimitKey,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Duration, LimitStoreError>> + Send + 'a>>
    {
        self.0.penalty_boxed(key)
    }
}

/// Recording a provider refusal cannot hold the call that reported it past
/// its budget when the shared store stalls; the local pause still holds.
#[tokio::test(start_paused = true)]
async fn a_stalled_store_cannot_hold_a_reported_refusal() {
    let store: Arc<dyn ErasedLimitStore> = Arc::new(StalledPenalties(MemoryLimitStore::new()));
    let limits = Arc::new(ResourceLimiter::new(
        Some(Quota::new(
            store,
            LimitKey::new("test:row").unwrap(),
            per_second(100, 100),
        )),
        None,
        Duration::from_mins(1),
        ResourceKey::new("test.resource").unwrap(),
        Arc::new(EventBus::new(16)),
    ));
    let started = Instant::now();
    limits
        .report(
            Verdict::Throttled {
                retry_after: Some(Duration::from_secs(30)),
            },
            None,
            started,
        )
        .await;
    assert_eq!(started.elapsed(), REPORT_BUDGET);
    let error = limits
        .ready(Some(std::time::Instant::now()))
        .await
        .expect_err("the local pause outlives the abandoned write");
    assert!(matches!(error.kind(), ErrorKind::Exhausted { .. }));
}

/// Spawns a keyed caller that resolves to when it was admitted.
fn keyed_caller(
    limits: &Arc<ResourceLimiter>,
    chat: u64,
    started: Instant,
) -> tokio::task::JoinHandle<Duration> {
    let limits = Arc::clone(limits);
    tokio::spawn(async move {
        limits
            .ready_for("chat_id", chat, None)
            .await
            .expect("admitted");
        started.elapsed()
    })
}

/// A free key on a free account admits its call at once: on a clock that
/// moves, the second of the two bookings always lies a moment after the
/// first, and that moment is no reason to wait a whole interval for the key.
#[tokio::test]
async fn a_free_key_admits_at_once_on_a_moving_clock() {
    let (limits, store) = chat_limiter(per_second(10, 10));
    let started = std::time::Instant::now();
    for chat in 0..3 {
        limits
            .ready_for("chat_id", chat, None)
            .await
            .expect("admitted");
    }
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "three free chats took {:?}",
        started.elapsed()
    );
    // One permit of the account each, and not a second one for alignment.
    let account = per_second(10, 10);
    let left = nebula_resilience::rate_limiter::gcra::LimitStore::reserve(
        &*store,
        &LimitKey::new("acct:test").unwrap(),
        &account,
        ReserveRequest::new(7, Duration::ZERO),
    )
    .await
    .unwrap();
    assert!(left.is_ok(), "seven permits of ten are left: {left:?}");
}

/// A paused key holds back its own callers alone: one already queued behind
/// the pause books nothing on the account until its key is nearly free.
#[tokio::test(start_paused = true)]
async fn a_caller_waiting_for_a_paused_key_does_not_hold_the_account() {
    let (limits, _) = chat_limiter(per_second(100, 1));
    limits
        .ready_for("chat_id", 42, None)
        .await
        .expect("the chat's first call");
    limits
        .penalize_for("chat_id", 42, Duration::from_secs(20))
        .await
        .unwrap();
    let started = Instant::now();
    let paused = keyed_caller(&limits, 42, started);
    tokio::time::advance(Duration::from_secs(1)).await;

    let asked = Instant::now();
    limits
        .ready_for("chat_id", 7, None)
        .await
        .expect("another chat");
    assert_eq!(asked.elapsed(), Duration::ZERO, "another chat's call");
    limits.ready(None).await.expect("a call without a chat");
    assert!(
        asked.elapsed() <= Duration::from_millis(10),
        "a call without a chat waited {:?}",
        asked.elapsed()
    );
    assert_eq!(
        paused.await.unwrap(),
        Duration::from_secs(20),
        "the paused chat resumes as its pause ends"
    );
}

/// The same for a pause this process hears of only from the store: the caller
/// that meets it gives its slot of the account back and books the next one
/// once the pause is nearly over.
#[tokio::test(start_paused = true)]
async fn a_key_paused_by_another_worker_does_not_hold_the_account() {
    let account = Rate::new(nz(1), Duration::from_secs(10))
        .and_then(|rate| rate.with_burst(nz(1)))
        .unwrap();
    let (limits, store) = chat_limiter(account);
    pause_as_another_worker(&limits, &store, Duration::from_secs(15)).await;
    let started = Instant::now();
    limits.ready(None).await.expect("the slot of now");
    let paused = keyed_caller(&limits, 42, started);
    tokio::time::sleep(Duration::from_secs(1)).await;

    limits.ready(None).await.expect("a call without a chat");
    assert_eq!(started.elapsed(), Duration::from_secs(10), "the next slot");
    assert_eq!(
        paused.await.unwrap(),
        Duration::from_secs(20),
        "the paused chat takes the one after its pause"
    );
}

/// Pauses chat 42 in the shared store alone.
async fn pause_as_another_worker(
    limits: &ResourceLimiter,
    store: &MemoryLimitStore,
    pause: Duration,
) {
    let (key, rate) = limits.limit_key(("chat_id", "42")).expect("declared");
    nebula_resilience::rate_limiter::gcra::LimitStore::penalize(
        store,
        &key,
        &rate,
        pause,
        Duration::from_mins(1),
    )
    .await
    .unwrap();
}

/// On a free account that caller goes on as the pause ends, not an interval of
/// the key later: the slot it gave back is free again.
#[tokio::test(start_paused = true)]
async fn a_caller_goes_on_as_another_workers_pause_ends() {
    let (limits, store) = chat_limiter(per_second(100, 100));
    pause_as_another_worker(&limits, &store, Duration::from_secs(5)).await;
    let started = Instant::now();
    limits
        .ready_for("chat_id", 42, None)
        .await
        .expect("admitted");
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(5) && waited <= Duration::from_millis(5_100),
        "resumed after {waited:?}"
    );
}

/// The same for a key that is only busy: the queue of one chat takes its own
/// permits of the account and no more than a moment besides.
#[tokio::test(start_paused = true)]
async fn one_busy_chat_leaves_the_account_to_the_others() {
    let (limits, _) = chat_limiter(per_second(10, 1));
    let started = Instant::now();
    let queue: Vec<_> = (0..5).map(|_| keyed_caller(&limits, 42, started)).collect();
    tokio::task::yield_now().await;
    // Ten a second for three seconds; the busy chat takes one each second.
    let mut others = 0;
    while started.elapsed() < Duration::from_secs(3) {
        limits.ready(None).await.expect("admitted");
        others += 1;
    }
    assert!(others >= 24, "only {others} other calls in three seconds");
    let mut admitted = Vec::new();
    for caller in queue {
        admitted.push(caller.await.unwrap());
    }
    assert!(
        admitted.is_sorted(),
        "callers of a key are served in arrival order: {admitted:?}"
    );
}

/// Callers queued for one key on a crowded account are all admitted, a key's
/// interval apart, in bounded time.
#[tokio::test(start_paused = true)]
async fn a_queue_for_one_key_moves_on_a_crowded_account() {
    // Whether the crowd names keys of its own or none.
    for keyed in [false, true] {
        queue_on_a_crowded_account(keyed).await;
    }
}

async fn queue_on_a_crowded_account(keyed_crowd: bool) {
    let (limits, _) = chat_limiter(per_second(10, 1));
    let started = Instant::now();
    // Three seconds of other calls are booked ahead, and more keep coming at
    // the account's own pace.
    let crowd = tokio::spawn({
        let limits = Arc::clone(&limits);
        async move {
            let mut calls = tokio::task::JoinSet::new();
            for call in 0..200_u32 {
                if call >= 30 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                let limits = Arc::clone(&limits);
                calls.spawn(async move {
                    let admitted = if keyed_crowd {
                        limits.ready_for("chat_id", 1_000 + call, None).await
                    } else {
                        limits.ready(None).await
                    };
                    admitted.expect("admitted");
                });
            }
            calls.join_all().await;
        }
    });
    tokio::task::yield_now().await;
    let queue: Vec<_> = (0..5).map(|_| keyed_caller(&limits, 42, started)).collect();
    let mut admitted = Vec::new();
    for caller in queue {
        admitted.push(caller.await.unwrap());
    }
    for pair in admitted.windows(2) {
        assert!(
            pair[1].saturating_sub(pair[0]) >= Duration::from_secs(1),
            "a second apart: {admitted:?}"
        );
    }
    // Behind the three seconds booked ahead, then one call a second: a caller
    // joins the account's queue while its key is still busy, instead of
    // waiting for the key first and for the whole queue after it.
    assert!(
        admitted[4] <= Duration::from_secs(10),
        "the queue took {admitted:?}, keyed crowd: {keyed_crowd}"
    );
    crowd.abort();
}

/// Books like the in-memory store, counts it, and takes `delay` to answer.
struct Counted {
    store: MemoryLimitStore,
    reserves: AtomicUsize,
    delay: Duration,
}

impl Counted {
    fn answering_after(delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            store: MemoryLimitStore::new(),
            reserves: AtomicUsize::new(0),
            delay,
        })
    }
}

impl nebula_resilience::rate_limiter::gcra::LimitStore for Counted {
    async fn reserve(
        &self,
        key: &LimitKey,
        rate: &Rate,
        request: ReserveRequest,
    ) -> Result<Result<Grant, Denied>, LimitStoreError> {
        self.reserves.fetch_add(1, Ordering::Relaxed);
        tokio::time::sleep(self.delay).await;
        nebula_resilience::rate_limiter::gcra::LimitStore::reserve(&self.store, key, rate, request)
            .await
    }

    async fn penalize(
        &self,
        key: &LimitKey,
        rate: &Rate,
        retry_after: Duration,
        max_penalty: Duration,
    ) -> Result<(), LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::penalize(
            &self.store,
            key,
            rate,
            retry_after,
            max_penalty,
        )
        .await
    }

    async fn cancel(
        &self,
        key: &LimitKey,
        rate: &Rate,
        grant: &Grant,
    ) -> Result<bool, LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::cancel(&self.store, key, rate, grant)
            .await
    }

    async fn penalty(&self, key: &LimitKey) -> Result<Duration, LimitStoreError> {
        nebula_resilience::rate_limiter::gcra::LimitStore::penalty(&self.store, key).await
    }
}

/// Callers of one key book one after the other. Together they would all book
/// the account for the same free slot of the key, and all but one would have
/// to give theirs back.
#[tokio::test(start_paused = true)]
async fn callers_of_one_key_book_in_turn() {
    const CALLERS: usize = 4;
    let store = Counted::answering_after(Duration::from_millis(10));
    let shared: Arc<dyn ErasedLimitStore> = store.clone();
    let base = LimitKey::new("acct:test").unwrap();
    let limits = Arc::new(ResourceLimiter::new(
        Some(Quota::new(
            Arc::clone(&shared),
            base.clone(),
            per_second(100, 100),
        )),
        Some(KeyedLimits::new(
            shared,
            base,
            vec![("chat_id", per_second(1, 1))],
        )),
        Duration::from_mins(1),
        ResourceKey::new("test.resource").unwrap(),
        Arc::new(EventBus::new(16)),
    ));
    let started = Instant::now();
    let queue: Vec<_> = (0..CALLERS)
        .map(|_| keyed_caller(&limits, 42, started))
        .collect();
    for caller in queue {
        caller.await.unwrap();
    }
    assert_eq!(
        store.reserves.load(Ordering::Relaxed),
        CALLERS * 2,
        "one booking of the account and one of the key for each"
    );
}

/// A refusal that names no time, of a call that was already in flight, is the
/// "slow down" the pause in force answers: the pause ends when it did.
#[tokio::test(start_paused = true)]
async fn a_late_refusal_does_not_extend_the_pause_in_force() {
    for key in [None, Some(("chat_id", "42"))] {
        let (limits, _) = chat_limiter(per_second(100, 100));
        let (verdict, left): (_, &dyn Fn() -> Duration) = if key.is_some() {
            (Verdict::KeyThrottled { retry_after: None }, &|| {
                let (key, _) = limits.limit_key(("chat_id", "42")).expect("declared");
                limits.keys.pause_remaining(&key)
            })
        } else {
            (Verdict::Throttled { retry_after: None }, &|| {
                limits.pause_remaining()
            })
        };
        limits
            .ready_for("chat_id", 42, None)
            .await
            .expect("admitted");
        let granted = Instant::now();
        // The calls take longer than the key's own interval.
        tokio::time::advance(Duration::from_secs(5)).await;
        limits.report(verdict, key, granted).await;
        let pause = left();
        assert!(!pause.is_zero(), "{key:?}: a refusal pauses");
        tokio::time::advance(pause / 2).await;
        let rest = left();
        limits.report(verdict, key, granted).await;
        assert_eq!(left(), rest, "{key:?}: the pause ends when it did");
    }
}

/// A caller that its key's queue cannot serve in time is refused at once,
/// with the time to come back at, and takes no place from the others.
#[tokio::test(start_paused = true)]
async fn a_queue_past_the_deadline_refuses_at_once() {
    let (limits, _) = chat_limiter(per_second(100, 100));
    let started = Instant::now();
    let queue: Vec<_> = (0..5).map(|_| keyed_caller(&limits, 42, started)).collect();
    tokio::task::yield_now().await;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let error = limits
        .ready_for("chat_id", 42, Some(deadline))
        .await
        .expect_err("five seconds of calls are ahead");
    assert_eq!(started.elapsed(), Duration::ZERO, "refused at once");
    assert!(
        matches!(
            error.kind(),
            ErrorKind::Exhausted { retry_after: Some(after) }
                if *after >= Duration::from_millis(4_900) && *after <= Duration::from_secs(5)
        ),
        "{error:?}"
    );
    let sixth = keyed_caller(&limits, 42, started);
    for caller in queue {
        caller.await.unwrap();
    }
    let sixth = sixth.await.unwrap();
    assert!(
        sixth <= Duration::from_millis(5_100),
        "the refused caller left no gap: {sixth:?}"
    );
}

/// So is one whose turn would come in time, but only into a pause of the
/// account that outlasts its deadline.
#[tokio::test(start_paused = true)]
async fn a_queue_behind_an_account_pause_refuses_at_once() {
    let (limits, _) = chat_limiter(per_second(100, 100));
    let started = Instant::now();
    limits.ready_for("chat_id", 42, None).await.expect("first");
    let head = keyed_caller(&limits, 42, started);
    tokio::task::yield_now().await;
    limits.penalize(Duration::from_secs(20)).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let error = limits
        .ready_for("chat_id", 42, Some(deadline))
        .await
        .expect_err("the account pauses for twenty seconds");
    assert_eq!(started.elapsed(), Duration::ZERO, "refused at once");
    assert!(
        matches!(error.kind(), ErrorKind::Exhausted { .. }),
        "{error:?}"
    );
    head.abort();
}

/// A caller that gives up in line, or while it holds the turn, lets the next
/// one move up.
#[tokio::test(start_paused = true)]
async fn a_caller_that_gives_up_leaves_the_line() {
    let (limits, _) = chat_limiter(per_second(100, 100));
    limits.ready_for("chat_id", 42, None).await.expect("first");
    let started = Instant::now();
    let head = keyed_caller(&limits, 42, started);
    let second = keyed_caller(&limits, 42, started);
    let third = keyed_caller(&limits, 42, started);
    tokio::task::yield_now().await;
    second.abort();
    head.abort();
    let third = third.await.expect("the last one stays");
    assert!(
        third <= Duration::from_millis(1_100),
        "moved up to the next slot: {third:?}"
    );
}

/// One process of several that share `store`, the account and its chats.
fn worker_sharing(store: &Arc<dyn ErasedLimitStore>) -> Arc<ResourceLimiter> {
    let base = LimitKey::new("acct:shared").unwrap();
    Arc::new(ResourceLimiter::new(
        Some(Quota::new(
            Arc::clone(store),
            base.clone(),
            per_second(10, 1),
        )),
        Some(KeyedLimits::new(
            Arc::clone(store),
            base,
            vec![("chat_id", per_second(1, 1))],
        )),
        Duration::from_mins(1),
        ResourceKey::new("test.resource").unwrap(),
        Arc::new(EventBus::new(16)),
    ))
}

/// Two processes that share a store also share a key: their callers keep its
/// interval between them, and all of them get through.
#[tokio::test(start_paused = true)]
async fn workers_that_share_a_key_take_turns() {
    let store: Arc<dyn ErasedLimitStore> = Arc::new(MemoryLimitStore::new());
    let workers: Vec<_> = (0..3).map(|_| worker_sharing(&store)).collect();
    let started = Instant::now();
    let callers: Vec<_> = (0..12)
        .map(|call| keyed_caller(&workers[call % 3], 42, started))
        .collect();
    let mut admitted = Vec::new();
    for caller in callers {
        admitted.push(caller.await.unwrap());
    }
    admitted.sort();
    for pair in admitted.windows(2) {
        assert!(
            pair[1].saturating_sub(pair[0]) >= Duration::from_millis(999),
            "the chat's calls stay a second apart: {admitted:?}"
        );
    }
    assert!(
        admitted[11] <= Duration::from_secs(30),
        "nobody starves: {admitted:?}"
    );
}

/// A worker that loses the key to another books earlier the next time. On a
/// store slower than the usual lead the one that won would otherwise go on
/// winning until its own queue is empty.
#[tokio::test(start_paused = true)]
async fn workers_on_a_slow_store_take_turns_as_well() {
    const WORKERS: usize = 4;
    const CALLS: usize = 6;
    let store: Arc<dyn ErasedLimitStore> = Counted::answering_after(Duration::from_millis(150));
    let workers: Vec<_> = (0..WORKERS).map(|_| worker_sharing(&store)).collect();
    let started = Instant::now();
    let callers: Vec<_> = (0..WORKERS * CALLS)
        .map(|call| keyed_caller(&workers[call % WORKERS], 42, started))
        .collect();
    let mut done = [Duration::ZERO; WORKERS];
    for (call, caller) in callers.into_iter().enumerate() {
        let worker = &mut done[call % WORKERS];
        *worker = (*worker).max(caller.await.unwrap());
    }
    done.sort();
    assert!(
        done[0] >= done[WORKERS - 1] / 2,
        "one worker was served long before the others: {done:?}"
    );
}

/// What is remembered of keys nobody waits for is bounded, and goes once
/// their schedule has passed.
#[tokio::test(start_paused = true)]
async fn keys_nobody_uses_are_forgotten() {
    let (limits, _) = chat_limiter(per_second(1_000_000, 1_000_000));
    for chat in 0..10_000 {
        limits.ready_for("chat_id", chat, None).await.unwrap();
    }
    assert!(limits.keys.len() <= 8_192, "{} keys", limits.keys.len());
    tokio::time::advance(Duration::from_secs(2)).await;
    for chat in 10_000..20_000 {
        limits.ready_for("chat_id", chat, None).await.unwrap();
    }
    tokio::time::advance(Duration::from_secs(2)).await;
    limits.ready_for("chat_id", 1, None).await.unwrap();
    assert!(limits.keys.len() <= 8_192, "{} keys", limits.keys.len());
}

/// Calls in flight together are refused together, and count as one refusal:
/// the pause stays the first step's.
#[tokio::test(start_paused = true)]
async fn refusals_of_one_moment_count_once() {
    let limits = limiter(per_second(100, 100));
    let unsignalled = Verdict::Throttled { retry_after: None };
    let granted = Instant::now();
    tokio::time::advance(Duration::from_millis(5)).await;
    for _ in 0..10 {
        limits.report(unsignalled, None, granted).await;
    }
    let wait = wait_for_slot(&limits).await;
    assert!(
        wait <= Duration::from_millis(1_010),
        "ten refusals of one moment paused for {wait:?}"
    );

    // One of the same calls answered only now: refused, so it pauses again,
    // but still as part of that first refusal.
    limits.report(unsignalled, None, granted).await;
    assert_eq!(limits.refusals.lock().unwrap().count, 1);
    let wait = wait_for_slot(&limits).await;
    assert!(
        wait >= Duration::from_millis(500) && wait <= Duration::from_millis(1_010),
        "a late answer paused for {wait:?}"
    );

    // And one of them that passed says nothing about the time since.
    limits.report(Verdict::Pass, None, granted).await;
    assert_eq!(limits.refusals.lock().unwrap().count, 1);
    report(&limits, unsignalled, None).await;
    let wait = wait_for_slot(&limits).await;
    assert!(
        wait >= Duration::from_secs(1),
        "the second refusal in a row paused for {wait:?}"
    );
}

/// The same per key.
#[tokio::test(start_paused = true)]
async fn a_keys_refusals_of_one_moment_count_once() {
    let (limits, _) = chat_limiter(per_second(100, 100));
    let chat = Some(("chat_id", "42"));
    let refused = Verdict::KeyThrottled { retry_after: None };
    let granted = Instant::now();
    limits.ready_for("chat_id", 42, None).await.unwrap();
    tokio::time::advance(Duration::from_millis(5)).await;
    for _ in 0..10 {
        limits.report(refused, chat, granted).await;
    }
    limits.report(Verdict::Pass, chat, granted).await;
    let runs: Vec<u32> = limits
        .key_refusals
        .lock()
        .unwrap()
        .values()
        .map(|run| run.count)
        .collect();
    assert_eq!(
        runs,
        [1],
        "one refusal, and an earlier call does not end it"
    );
    let started = Instant::now();
    limits.ready_for("chat_id", 42, None).await.unwrap();
    assert!(
        started.elapsed() <= Duration::from_secs(1),
        "paused for {:?}",
        started.elapsed()
    );
}

/// A refusal that names a time extends the pause, whoever was granted when.
#[tokio::test(start_paused = true)]
async fn a_named_time_extends_a_pause_in_force() {
    let limits = limiter(per_second(100, 100));
    let granted = Instant::now();
    limits
        .report(throttled(Duration::from_secs(2)), None, granted)
        .await;
    limits
        .report(throttled(Duration::from_secs(30)), None, granted)
        .await;
    assert_eq!(wait_for_slot(&limits).await, Duration::from_secs(30));
}

/// `Retry-After: 0`, or a date the local clock has already passed, is a
/// refusal all the same: it backs off instead of trying again at once.
#[tokio::test(start_paused = true)]
async fn a_refusal_that_names_no_wait_backs_off() {
    let limits = limiter(per_second(100, 100));
    report(&limits, throttled(Duration::ZERO), None).await;
    let wait = wait_for_slot(&limits).await;
    assert!(
        wait >= Duration::from_millis(500) && wait <= Duration::from_millis(1_010),
        "waited {wait:?}"
    );
}

/// One pause is one event, however many calls were refused together.
#[tokio::test(start_paused = true)]
async fn one_pause_is_reported_once() {
    let events = Arc::new(EventBus::new(64));
    let mut seen = events.subscribe();
    let store: Arc<dyn ErasedLimitStore> = Arc::new(MemoryLimitStore::new());
    let base = LimitKey::new("acct:test").unwrap();
    let limits = ResourceLimiter::new(
        Some(Quota::new(
            Arc::clone(&store),
            base.clone(),
            per_second(100, 100),
        )),
        Some(KeyedLimits::new(
            store,
            base,
            vec![("chat_id", per_second(1, 1))],
        )),
        Duration::from_mins(5),
        ResourceKey::new("test.resource").unwrap(),
        Arc::clone(&events),
    );
    let mut penalized = move || {
        std::iter::from_fn(|| seen.try_recv())
            .filter(|event| matches!(event, ResourceEvent::RateLimitPenalized { .. }))
            .count()
    };
    limits.ready_for("chat_id", 42, None).await.unwrap();
    for chat in [None, Some(("chat_id", "42"))] {
        for call in 0..20_u64 {
            tokio::time::advance(Duration::from_millis(10)).await;
            let after = Some(Duration::from_secs(30) + Duration::from_millis(call));
            let refused = match chat {
                None => Verdict::Throttled { retry_after: after },
                Some(_) => Verdict::KeyThrottled { retry_after: after },
            };
            limits.report(refused, chat, Instant::now()).await;
        }
        assert_eq!(penalized(), 1, "{chat:?}: one pause");
        let longer = Duration::from_mins(2);
        match chat {
            None => limits.penalize(longer).await.unwrap(),
            Some((dimension, value)) => {
                limits.penalize_for(dimension, value, longer).await.unwrap();
            },
        }
        assert_eq!(penalized(), 1, "{chat:?}: a longer pause is news");
    }
}

/// An acquire that only honours pauses waits out one extended while it
/// slept, and learns at once that an extension does not fit its deadline.
#[tokio::test(start_paused = true)]
async fn a_latched_acquire_waits_out_an_extended_pause() {
    let limits = Arc::new(limiter(per_second(100, 100)));
    limits.latch_per_attempt();
    limits.penalize(Duration::from_secs(1)).await.unwrap();
    let started = Instant::now();
    let patient = tokio::spawn({
        let limits = Arc::clone(&limits);
        async move {
            limits.ready_to_acquire(None).await.expect("admitted");
            started.elapsed()
        }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let hurried = tokio::spawn({
        let limits = Arc::clone(&limits);
        async move {
            let refused = limits
                .ready_to_acquire(Some(deadline))
                .await
                .expect_err("the pause no longer fits");
            (refused, started.elapsed())
        }
    });
    tokio::time::advance(Duration::from_millis(500)).await;
    limits.penalize(Duration::from_mins(1)).await.unwrap();
    let (refused, at) = hurried.await.unwrap();
    assert!(at <= Duration::from_millis(1_001), "refused at {at:?}");
    assert!(
        matches!(
            refused.kind(),
            ErrorKind::Exhausted { retry_after: Some(after) }
                if *after >= Duration::from_secs(59)
        ),
        "{refused:?}"
    );
    assert_eq!(patient.await.unwrap(), Duration::from_millis(60_500));
}
