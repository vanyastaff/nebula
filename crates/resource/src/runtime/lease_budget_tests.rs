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
    let mut held: Vec<_> = (0..2)
        .map(|_| budget.try_acquire().expect("free"))
        .collect();
    budget.resize(1);
    let queue = |budget: &Arc<LeaseBudget>| {
        let budget = Arc::clone(budget);
        Box::pin(async move { budget.acquire().await })
    };
    let (mut first, mut second) = (queue(&budget), queue(&budget));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut second).is_pending());

    while let Some(permit) = held.pop() {
        drop(permit);
        assert!(futures::poll!(&mut second).is_pending());
        assert_eq!(futures::poll!(&mut first).is_ready(), held.is_empty());
    }
}

/// A caller that gives up at the head of the queue lets the next one in.
#[tokio::test]
async fn a_cancelled_wait_passes_its_place_on() {
    let budget = Arc::new(LeaseBudget::new(1));
    let held = budget.try_acquire().expect("free");
    let mut first = Box::pin(budget.acquire());
    let mut second = Box::pin(budget.acquire());
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut second).is_pending());
    drop(first);
    drop(held);
    assert!(futures::poll!(&mut second).is_ready());
}
