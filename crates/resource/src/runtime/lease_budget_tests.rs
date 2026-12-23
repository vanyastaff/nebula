use super::*;

#[test]
fn budget_grows_at_once_and_shrinks_through_debt() {
    let budget = LeaseBudget::new(3);
    let first = budget.try_acquire().expect("first");
    let second = budget.try_acquire().expect("second");
    assert_eq!(budget.in_use(), 2);

    // Shrink to 1 with two leases out: the idle permit goes now, one more is
    // owed and retired when it comes back.
    budget.resize(1);
    assert_eq!(budget.target(), 1);
    assert_eq!(budget.available(), 0);
    assert!(budget.try_acquire().is_err());
    drop(first);
    assert!(
        budget.try_acquire().is_err(),
        "the returned permit pays the debt"
    );
    drop(second);
    let third = budget.try_acquire().expect("the new cap admits one");
    assert!(budget.try_acquire().is_err());

    // Growing adds permits at once.
    budget.resize(3);
    let fourth = budget.try_acquire().expect("grown");
    let fifth = budget.try_acquire().expect("grown");
    assert!(budget.try_acquire().is_err());
    assert_eq!(budget.in_use(), 3);
    drop((third, fourth, fifth));
    assert_eq!(budget.available(), 3);
}

#[test]
fn growing_cancels_debt_before_adding_permits() {
    let budget = LeaseBudget::new(2);
    let first = budget.try_acquire().expect("first");
    let second = budget.try_acquire().expect("second");
    budget.resize(1);
    budget.resize(2);
    assert!(
        budget.try_acquire().is_err(),
        "both leases are still out of a budget of two"
    );
    drop(first);
    let third = budget
        .try_acquire()
        .expect("a returned permit serves again");
    assert!(budget.try_acquire().is_err());
    drop((second, third));
    assert_eq!(budget.available(), 2);
}

#[tokio::test]
async fn a_queued_caller_waits_out_the_debt_of_a_shrink() {
    let budget = Arc::new(LeaseBudget::new(2));
    let first = budget.try_acquire().expect("first");
    let second = budget.try_acquire().expect("second");
    budget.resize(1);
    let waiting = Arc::clone(&budget);
    let mut queued = Box::pin(async move { waiting.acquire().await });
    assert!(futures::poll!(&mut queued).is_pending());

    drop(first);
    assert!(
        futures::poll!(&mut queued).is_pending(),
        "the first permit back pays the debt, it does not serve the queue"
    );
    drop(second);
    let held = queued.await.expect("the budget is never closed");
    assert!(budget.try_acquire().is_err());
    drop(held);
}

/// The caller that waited longest is served first, also when the permits that
/// come back before its own only pay what a shrink owes.
#[tokio::test]
async fn paying_debt_does_not_cost_a_caller_its_place() {
    let budget = Arc::new(LeaseBudget::new(2));
    let earlier = budget.acquire().await.expect("free");
    let later = budget.acquire().await.expect("free");
    budget.resize(1);
    let mut first = Box::pin(budget.acquire());
    let mut second = Box::pin(budget.acquire());
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut second).is_pending());

    drop(earlier);
    assert!(futures::poll!(&mut first).is_pending(), "it paid the debt");
    drop(later);
    assert!(futures::poll!(&mut second).is_pending());
    assert!(futures::poll!(&mut first).is_ready());
}

/// A caller that gives up at the head of the queue lets the next one in.
#[tokio::test]
async fn a_cancelled_wait_passes_its_place_on() {
    let budget = Arc::new(LeaseBudget::new(1));
    let held = budget.acquire().await.expect("free");
    let mut first = Box::pin(budget.acquire());
    let mut second = Box::pin(budget.acquire());
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut second).is_pending());
    drop(first);
    drop(held);
    assert!(futures::poll!(&mut second).is_ready());
}

/// A waiter whose task does something else for a while holds back the permit
/// it was handed, not the queue behind it.
#[tokio::test]
async fn a_waiter_nobody_polls_does_not_stall_the_queue() {
    let budget = Arc::new(LeaseBudget::new(2));
    let held = (
        budget.acquire().await.expect("free"),
        budget.acquire().await.expect("free"),
    );
    let mut idle = Box::pin(budget.acquire());
    let mut busy = Box::pin(budget.acquire());
    assert!(futures::poll!(&mut idle).is_pending());
    assert!(futures::poll!(&mut busy).is_pending());
    drop(held);
    assert!(futures::poll!(&mut busy).is_ready());
}
