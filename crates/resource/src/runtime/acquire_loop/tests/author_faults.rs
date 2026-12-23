//! Author hooks that hang or panic must cost one instance, not the row.

use std::time::Duration;

use super::*;

/// Seeds the idle queue with `count` fresh instances numbered from zero.
async fn seed_idle(managed: &Arc<ManagedResource<Mock>>, count: usize) {
    for _ in 0..count {
        let entry = managed
            .topology
            .create_entry(&managed.resource, &PoolCfg, &test_ctx(), &managed.retained)
            .await
            .unwrap()
            .into_entry();
        assert!(matches!(
            managed.store.deposit_fresh(entry, 0).await,
            ReturnOutcome::Recycled
        ));
    }
}

/// After a network partition every idle connection is half open. Checking
/// them all would use up the caller's deadline, although a new connection
/// would serve it.
#[tokio::test(start_paused = true)]
async fn an_acquire_stops_checking_idle_instances_once_a_check_hangs() {
    let managed = managed(
        Mock::new(),
        PoolConfig {
            test_on_checkout: true,
            ..PoolConfig::default()
        },
    );
    seed_idle(&managed, 6).await;
    managed.resource.hang_check.store(true, Ordering::SeqCst);

    let started = tokio::time::Instant::now();
    let (ctx, options) = (test_ctx(), AcquireOptions::default());
    let lease = tokio::time::timeout(
        crate::hook_guard::DEFAULT_AUTHOR_HOOK_CEILING,
        managed.run_acquire_loop(&ctx, &options, None),
    )
    .await
    .expect("within the ceiling of a whole acquire")
    .expect("a new instance serves the acquire");
    assert_eq!(*lease, 6, "the lease is a new instance");
    assert!(
        started.elapsed() <= std::time::Duration::from_secs(5),
        "the acquire waited {:?} for idle instances that do not answer",
        started.elapsed()
    );
    assert_eq!(managed.resource.checked.lock().unwrap().len(), 1);
    assert_eq!(
        managed.store.len().await,
        5,
        "instances nobody checked stay for the health probe to judge"
    );
    drop(lease);
    managed.release_queue.close();
}

/// A pool may allow its instances longer to open than the framework allows an
/// ordinary hook. The refill keeps to the pool's own limit.
#[tokio::test(start_paused = true)]
async fn the_refill_waits_as_long_as_the_pool_lets_a_create_take() {
    let managed = managed(
        Mock::new(),
        PoolConfig {
            min_size: 1,
            create_timeout: Duration::from_mins(1),
            ..PoolConfig::default()
        },
    );
    managed.resource.park_create.store(true, Ordering::SeqCst);
    let ctx = test_ctx();
    let (refilled, ()) = tokio::join!(managed.refill_min_idle(&ctx), async {
        tokio::time::sleep(Duration::from_secs(40)).await;
        managed.resource.release_create.notify_one();
    });
    assert_eq!(refilled, 1);
    managed.release_queue.close();
}

/// A provider that panics once while the floor is refilled must not end the
/// task that maintains the row.
#[tokio::test(start_paused = true)]
async fn a_panicking_create_does_not_end_the_refill() {
    let managed = managed(
        Mock::new(),
        PoolConfig {
            min_size: 1,
            ..PoolConfig::default()
        },
    );
    managed.resource.panic_create.store(true, Ordering::SeqCst);
    assert_eq!(managed.refill_min_idle(&test_ctx()).await, 0);
    assert_eq!(managed.refill_min_idle(&test_ctx()).await, 1);
    managed.release_queue.close();
}
