use super::*;

fn default_gate() -> RecoveryGate {
    RecoveryGate::new(RecoveryGateConfig::default())
}

#[test]
fn idle_gate_grants_ticket() {
    let gate = default_gate();
    let ticket = gate.try_begin().expect("should grant ticket");
    assert_eq!(ticket.attempt(), 1);
    ticket.resolve();
}

#[test]
fn second_caller_is_refused_while_the_first_tries() {
    let gate = default_gate();
    let _ticket = gate.try_begin().expect("first caller wins");
    match gate.try_begin() {
        Err(TryBeginError::AlreadyInProgress { attempt: 1 }) => {}, // expected
        other => panic!("expected AlreadyInProgress, got: {other:?}"),
    }
}

#[test]
fn resolve_returns_to_idle() {
    let gate = default_gate();
    let ticket = gate.try_begin().unwrap();
    ticket.resolve();
    assert!(matches!(gate.state(), GateState::Idle));
}

#[test]
fn fail_transient_sets_failed_state() {
    let gate = default_gate();
    let ticket = gate.try_begin().unwrap();
    ticket.fail_transient("connection refused");
    match gate.state() {
        GateState::Failed {
            message, attempt, ..
        } => {
            assert_eq!(message, "connection refused");
            assert_eq!(attempt, 1);
        },
        other => panic!("expected Failed, got: {other:?}"),
    }
}

#[test]
fn drop_without_resolve_auto_fails() {
    let gate = default_gate();
    {
        let _ticket = gate.try_begin().unwrap();
        // Dropped here without resolve/fail.
    }
    assert!(matches!(gate.state(), GateState::Failed { .. }));
}

#[test]
fn reset_opens_a_closed_gate() {
    let gate = default_gate();
    let ticket = gate.try_begin().unwrap();
    ticket.fail_transient("dead");
    assert!(matches!(gate.state(), GateState::Failed { .. }));
    gate.reset();
    assert!(matches!(gate.state(), GateState::Idle));
}

const CAP: Duration = Duration::from_mins(5);

#[test]
fn backoff_escalates_exponentially() {
    let base = Duration::from_millis(100);
    assert_eq!(compute_backoff(base, CAP, 1), Duration::from_millis(100));
    assert_eq!(compute_backoff(base, CAP, 2), Duration::from_millis(200));
    assert_eq!(compute_backoff(base, CAP, 3), Duration::from_millis(400));
    assert_eq!(compute_backoff(base, CAP, 4), Duration::from_millis(800));
}

#[test]
fn backoff_stops_at_its_cap() {
    let base = Duration::from_mins(1);
    // 60 * 2^4 = 960s > 300s cap
    assert_eq!(compute_backoff(base, CAP, 5), CAP);
    // The default: 1, 2, 4, 8 and then 10 seconds for good.
    let nominal = |attempt| RecoveryGateConfig::DEFAULT.nominal_backoff(attempt);
    assert_eq!(nominal(4), Duration::from_secs(8));
    assert_eq!(nominal(5), Duration::from_secs(10));
    assert_eq!(nominal(u32::MAX), Duration::from_secs(10));
}

#[test]
fn backoff_keeps_sub_millisecond_precision() {
    // A millisecond-granular formula truncated this base to a zero delay.
    let base = Duration::from_micros(500);
    assert_eq!(compute_backoff(base, CAP, 1), Duration::from_micros(500));
    assert_eq!(compute_backoff(base, CAP, 3), Duration::from_millis(2));
}

#[test]
fn backoff_saturates_at_cap_instead_of_wrapping() {
    // `as_millis() as u64` wrapped for bases beyond u64 milliseconds.
    assert_eq!(compute_backoff(Duration::MAX, CAP, 1), CAP);
    assert_eq!(compute_backoff(Duration::MAX, CAP, u32::MAX), CAP);
    assert_eq!(compute_backoff(Duration::from_nanos(1), CAP, u32::MAX), CAP);
    // 1ns * 2^32 ≈ 4.29s: a large attempt must not jump straight to the cap.
    assert_eq!(
        compute_backoff(Duration::from_nanos(1), CAP, 33),
        Duration::from_nanos(1 << 32)
    );
}

#[test]
fn zero_base_backoff_stays_zero() {
    assert_eq!(compute_backoff(Duration::ZERO, CAP, 1), Duration::ZERO);
    assert_eq!(
        compute_backoff(Duration::ZERO, CAP, u32::MAX),
        Duration::ZERO
    );
}

#[test]
fn equal_jitter_stays_within_half_to_nominal() {
    let nominal = Duration::from_secs(10);
    for _ in 0..1_000 {
        let jittered = crate::jitter::apply_jitter(nominal, EQUAL_JITTER_SPREAD);
        assert!(
            jittered >= nominal / 2 && jittered <= nominal,
            "equal jitter must spread over [nominal/2, nominal], got {jittered:?}"
        );
    }
}

#[test]
fn equal_jitter_zero_backoff_stays_zero() {
    // Zero-backoff test configs rely on retry_at being immediately
    // expired — jitter must not resurrect a delay from nothing.
    assert_eq!(
        crate::jitter::apply_jitter(Duration::ZERO, EQUAL_JITTER_SPREAD),
        Duration::ZERO
    );
    // Sub-2ns backoff has a zero half; passes through unjittered.
    assert_eq!(
        crate::jitter::apply_jitter(Duration::from_nanos(1), EQUAL_JITTER_SPREAD),
        Duration::from_nanos(1)
    );
}

#[test]
fn failed_retry_at_lands_within_the_jitter_window() {
    let gate = RecoveryGate::new(RecoveryGateConfig {
        base_backoff: Duration::from_secs(8),
        ..RecoveryGateConfig::DEFAULT
    });
    let before = Instant::now();
    let ticket = gate.try_begin().expect("gate starts idle");
    ticket.fail_transient("probe refused");
    match gate.state() {
        GateState::Failed { retry_at, .. } => {
            let delay = retry_at.duration_since(before);
            assert!(
                delay >= Duration::from_secs(4) && delay <= Duration::from_secs(8),
                "attempt 1 delay must land in [nominal/2, nominal] = [4s, 8s], got {delay:?}"
            );
        },
        other => panic!("expected Failed, got: {other:?}"),
    }
}

#[test]
fn retry_after_expired_allows_new_attempt() {
    let config = RecoveryGateConfig {
        base_backoff: Duration::from_millis(0), // zero backoff for test
        ..RecoveryGateConfig::DEFAULT
    };
    let gate = RecoveryGate::new(config);

    let ticket = gate.try_begin().unwrap();
    ticket.fail_transient("timeout");

    // Backoff is 0ms, so retry_at is already in the past.
    let ticket2 = gate.try_begin().expect("should allow retry after expiry");
    assert_eq!(ticket2.attempt(), 2);
    ticket2.resolve();
}

/// Nobody would be there to reset a gate that gave up on its service.
#[test]
fn a_gate_never_gives_up() {
    let gate = RecoveryGate::new(RecoveryGateConfig {
        base_backoff: Duration::ZERO,
        ..RecoveryGateConfig::DEFAULT
    });
    for attempt in 1..=100 {
        let ticket = gate.try_begin().expect("every attempt is due at once");
        assert_eq!(ticket.attempt(), attempt);
        ticket.fail_transient("still down");
    }
    gate.try_begin().expect("and so is the next").resolve();
    assert!(matches!(gate.state(), GateState::Idle));
}

/// The attempt of a gate that was reset meanwhile says nothing about the
/// configuration the gate now stands for.
#[test]
fn a_ticket_from_before_a_reset_changes_nothing() {
    let gate = default_gate();
    let old = gate.try_begin().unwrap();
    gate.reset();
    let current = gate.try_begin().unwrap();
    assert_eq!(current.attempt(), old.attempt());
    old.fail_transient("the old address");
    assert!(matches!(gate.state(), GateState::InProgress { attempt: 1 }));
    current.resolve();
    assert!(matches!(gate.state(), GateState::Idle));
}

#[tokio::test]
async fn concurrent_try_begin_only_one_wins() {
    let gate = default_gate();
    let mut winners = 0u32;
    let mut waiters = 0u32;

    for _ in 0..10 {
        match gate.try_begin() {
            Ok(ticket) => {
                winners += 1;
                ticket.resolve();
            },
            Err(TryBeginError::AlreadyInProgress { .. }) => {
                waiters += 1;
            },
            Err(other) => panic!("unexpected: {other:?}"),
        }
    }

    // All calls are sequential in this test, so each one should win
    // after the previous resolves.
    assert_eq!(winners, 10);
    assert_eq!(waiters, 0);
}

#[test]
fn fail_transient_then_resolve_cycle() {
    let config = RecoveryGateConfig {
        base_backoff: Duration::from_millis(0),
        ..RecoveryGateConfig::DEFAULT
    };
    let gate = RecoveryGate::new(config);

    // Fail twice, then succeed.
    let t = gate.try_begin().unwrap();
    t.fail_transient("fail 1");

    let t = gate.try_begin().unwrap();
    t.fail_transient("fail 2");

    let t = gate.try_begin().unwrap();
    assert_eq!(t.attempt(), 3);
    t.resolve();

    assert!(matches!(gate.state(), GateState::Idle));
}

/// Pins what [`RecoveryGate::pass`] relies on: it creates the `Notified`
/// future before it reads the state, and every transition uses
/// `notify_waiters()`, which reaches a future that exists even if it was
/// never polled. A `notify_one()`, or a state read first, would lose a wakeup.
#[tokio::test]
async fn notify_waiters_between_notified_creation_and_await_is_delivered() {
    let notify = Notify::new();
    let changed = notify.notified();
    notify.notify_waiters();
    tokio::time::timeout(Duration::from_secs(1), changed)
        .await
        .expect("a change between the creation and the first poll must arrive");
}

const FAILURE: Health = Health::Down("no answer");

/// A gate after the last of the failures that close it.
fn closed_gate() -> RecoveryGate {
    let gate = default_gate();
    for _ in 0..RecoveryGateConfig::DEFAULT.failures.get() {
        gate.try_pass()
            .expect("open until the last failure")
            .settle(FAILURE);
    }
    assert!(!gate.is_open());
    gate
}

fn attempt_of(gate: &RecoveryGate) -> u32 {
    match gate.state() {
        GateState::Idle => 0,
        GateState::InProgress { attempt } | GateState::Failed { attempt, .. } => attempt,
    }
}

#[tokio::test(start_paused = true)]
async fn failures_in_a_row_close_the_gate_and_an_answer_starts_the_count_again() {
    let gate = default_gate();
    let end = |health| gate.try_pass().expect("the gate is open").settle(health);
    for _ in 0..4 {
        end(FAILURE);
    }
    end(Health::Answered);
    for _ in 0..4 {
        end(FAILURE);
    }
    // A call that says nothing neither closes the gate nor clears the count.
    end(Health::Unknown);
    assert!(gate.is_open(), "never five in a row");
    end(FAILURE);
    match gate.state() {
        GateState::Failed {
            message, attempt, ..
        } => {
            assert_eq!(message, "no answer");
            assert_eq!(attempt, 1);
        },
        other => panic!("the fifth in a row closes the gate, got {other:?}"),
    }
}

/// Calls from before an outage come back during and after it. None of them
/// moves a gate that has moved on.
#[tokio::test(start_paused = true)]
async fn calls_that_began_before_the_gate_opened_again_do_not_count() {
    let gate = default_gate();
    let mut old: Vec<Pass> = (0..12).map(|_| gate.try_pass().unwrap()).collect();
    for pass in old.drain(..5) {
        pass.settle(FAILURE);
    }
    assert!(!gate.is_open());
    old.pop().unwrap().settle(Health::Answered);
    assert!(!gate.is_open(), "only the attempt opens a closed gate");
    old.pop().unwrap().settle(FAILURE);
    assert_eq!(attempt_of(&gate), 1, "nor does a late failure prolong it");

    gate.pass(None)
        .await
        .expect("a turn within the wait")
        .settle(Health::Answered);
    assert!(gate.is_open());
    for pass in old {
        pass.settle(FAILURE);
    }
    assert!(gate.is_open(), "the outage they saw is over");
}

/// One caller tries, the others wait for how it ends.
#[tokio::test(start_paused = true)]
async fn callers_wait_while_one_of_them_tries() {
    let gate = closed_gate();
    let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let callers: Vec<_> = (0..32)
        .map(|_| {
            let (gate, calls) = (gate.clone(), Arc::clone(&calls));
            tokio::spawn(async move {
                let pass = gate.pass(None).await.expect("the service is back in time");
                let probe = pass.probe().is_some();
                calls.fetch_add(1, Ordering::SeqCst);
                if probe {
                    // Nobody else goes on until the attempt has ended.
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    assert_eq!(calls.load(Ordering::SeqCst), 1);
                }
                pass.settle(Health::Answered);
                probe
            })
        })
        .collect();
    let mut probes = 0;
    for caller in callers {
        probes += u32::from(caller.await.expect("a caller must not panic"));
    }
    assert_eq!(probes, 1, "exactly one caller tries (#322)");
    assert!(gate.is_open());
}

/// The same with callers on several threads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_caller_tries_under_contention() {
    let gate = RecoveryGate::new(RecoveryGateConfig {
        failures: NonZeroU32::MIN,
        base_backoff: Duration::from_millis(20),
        ..RecoveryGateConfig::DEFAULT
    });
    gate.try_pass().unwrap().settle(FAILURE);
    let barrier = Arc::new(tokio::sync::Barrier::new(32));
    let callers: Vec<_> = (0..32)
        .map(|_| {
            let (gate, barrier) = (gate.clone(), Arc::clone(&barrier));
            tokio::spawn(async move {
                barrier.wait().await;
                let pass = gate.pass(None).await.expect("opened within the wait");
                let probe = pass.probe().is_some();
                if probe {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                pass.settle(Health::Answered);
                u32::from(probe)
            })
        })
        .collect();
    let mut probes = 0;
    for caller in callers {
        probes += tokio::time::timeout(Duration::from_secs(5), caller)
            .await
            .expect("no caller misses the reopening")
            .expect("a caller must not panic");
    }
    assert_eq!(probes, 1);
}

#[tokio::test(start_paused = true)]
async fn failed_attempts_wait_longer_each_time_up_to_the_cap() {
    let gate = closed_gate();
    for attempt in 2..=10_u32 {
        let nominal = RecoveryGateConfig::DEFAULT.nominal_backoff(attempt - 1);
        let closed_at = Instant::from(tokio::time::Instant::now());
        let GateState::Failed { retry_at, .. } = gate.state() else {
            panic!("the gate is closed");
        };
        let wait = retry_at - closed_at;
        assert!(
            wait >= nominal / 2 && wait <= nominal,
            "attempt {attempt}: {wait:?} of {nominal:?}"
        );
        tokio::time::sleep(wait).await;
        let pass = gate.try_pass().expect("its turn");
        assert_eq!(pass.probe().map(|(number, ..)| number), Some(attempt));
        pass.settle(FAILURE);
    }
}

/// A caller waits a moment, not for the whole outage, and learns when to come
/// back.
#[tokio::test(start_paused = true)]
async fn a_caller_is_refused_when_the_gate_stays_closed_for_long() {
    let gate = closed_gate();
    let probe = gate
        .pass(None)
        .await
        .expect("the first attempt is due soon");

    let began = tokio::time::Instant::now();
    let refused = gate.pass(None).await.expect_err("the attempt never ends");
    assert_eq!(began.elapsed(), MAX_GATE_WAIT);
    assert_eq!(refused, RecoveryGateConfig::DEFAULT.nominal_backoff(2));

    // Its own deadline comes first.
    let began = tokio::time::Instant::now();
    let deadline = began + Duration::from_millis(300);
    gate.pass(Some(deadline.into_std()))
        .await
        .expect_err("the attempt never ends");
    assert_eq!(began.elapsed(), Duration::from_millis(300));
    drop(probe);

    // The next attempt is due after more than a caller waits: refused at once.
    let gate = worn_out(RecoveryGateConfig {
        max_backoff: Duration::from_mins(1),
        ..RecoveryGateConfig::DEFAULT
    })
    .await;
    let began = tokio::time::Instant::now();
    let retry_after = gate.pass(None).await.expect_err("up to a minute away");
    assert_eq!(began.elapsed(), Duration::ZERO);
    assert!(retry_after >= Duration::from_secs(30) && retry_after <= Duration::from_mins(1));
}

/// A gate whose service has not answered for many attempts.
async fn worn_out(config: RecoveryGateConfig) -> RecoveryGate {
    let gate = RecoveryGate::new(config);
    gate.try_begin().unwrap().fail_transient("silent");
    for _ in 0..8 {
        tokio::time::sleep(config.max_backoff).await;
        gate.try_pass().expect("its turn").settle(FAILURE);
    }
    gate
}

/// However long the outage was, a caller that comes when it is over waits for
/// the attempt that finds out, instead of failing.
#[tokio::test(start_paused = true)]
async fn by_default_an_attempt_is_due_while_a_caller_waits() {
    for _ in 0..100 {
        let gate = worn_out(RecoveryGateConfig::DEFAULT).await;
        let pass = gate.pass(None).await.expect("its turn comes");
        pass.settle(Health::Answered);
        assert!(gate.is_open());
    }
}

/// A backoff beyond what an `Instant` can hold keeps the gate closed, and does
/// not panic.
#[test]
fn an_endless_backoff_is_a_far_one() {
    let gate = RecoveryGate::new(RecoveryGateConfig {
        base_backoff: Duration::MAX,
        max_backoff: Duration::MAX,
        ..RecoveryGateConfig::DEFAULT
    });
    gate.try_begin().unwrap().fail_transient("silent");
    assert!(matches!(
        gate.try_begin(),
        Err(TryBeginError::RetryLater { .. })
    ));
}

/// A caller that never made the call gives the attempt to the next one: no
/// longer backoff, and no opened gate either.
#[tokio::test(start_paused = true)]
async fn an_attempt_not_made_goes_to_the_next_caller() {
    let gate = closed_gate();
    let first = gate.pass(None).await.expect("its turn");
    let second = tokio::spawn({
        let gate = gate.clone();
        async move { gate.pass(None).await }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    drop(first);
    let began = tokio::time::Instant::now();
    let second = second.await.unwrap().expect("the attempt is free again");
    assert_eq!(began.elapsed(), Duration::ZERO);
    assert_eq!(second.probe().map(|(number, ..)| number), Some(2));
    second.settle(Health::Answered);
    assert!(gate.is_open());
}

/// The first attempt gets an instance of its own, the second any, and so on.
#[tokio::test(start_paused = true)]
async fn every_other_attempt_wants_a_new_instance() {
    let gate = default_gate();
    let pass = gate.try_pass().unwrap();
    assert!(!pass.wants_new_instance(), "no attempt, nothing to spare");
    drop(pass);
    let gate = closed_gate();
    let mut wanted = Vec::new();
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let pass = gate.try_pass().expect("its turn");
        wanted.push(pass.wants_new_instance());
        pass.settle(FAILURE);
    }
    assert_eq!(wanted, [true, false, true, false]);
}

/// A resource whose calls never say whether the service answered would
/// otherwise go one call at a time for good.
#[tokio::test(start_paused = true)]
async fn an_attempt_that_says_nothing_opens_the_gate() {
    let gate = closed_gate();
    gate.pass(None)
        .await
        .expect("its turn")
        .settle(Health::Unknown);
    assert!(gate.is_open());
}

/// A pass from before the gate closed no longer holds, an attempt does.
#[tokio::test(start_paused = true)]
async fn a_pass_stops_holding_when_the_gate_closes() {
    let gate = default_gate();
    let waiting = gate.try_pass().unwrap();
    assert!(waiting.holds());
    for _ in 0..5 {
        gate.try_pass().unwrap().settle(FAILURE);
    }
    assert!(!waiting.holds());
    assert!(gate.pass(None).await.unwrap().holds());
    assert!(Pass::ungated().holds());
}
