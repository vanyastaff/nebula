//! Row retirement isolation between resources of one manager.
//!
//! A removed or replaced row closes its idle instances through one supervisor
//! shared by every row. A row whose backend does not answer must cost itself
//! time, never the teardown of another row or of its own healthy instances.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use nebula_core::{ScopeLevel, WorkspaceId, scope::Scope};
use nebula_resource::{
    AcquireOptions, Component, Error, Manager, ManagerConfig, Metadata, PoolProvider, Pooled,
    Provider, RegistrationSpec, ReleaseOutcome, Resource, ResourceContext, SlotIdentity,
    TeardownCx, kind,
    topology::pooled::{InstanceMetrics, RecycleDecision, config::Config as PoolConfig},
};

/// Inside the default teardown budget, so a stuck teardown waits rather than
/// being cut.
const STUCK_TEARDOWN: Duration = Duration::from_secs(25);

/// Declares a pooled resource that closes its first `stuck` instances slowly
/// and counts the rest.
macro_rules! row {
    ($ty:ident, $key:literal) => {
        #[derive(Resource, Clone)]
        struct $ty {
            stuck: usize,
            created: Arc<AtomicUsize>,
            closed: Arc<AtomicUsize>,
        }

        impl $ty {
            fn new(stuck: usize) -> Self {
                Self {
                    stuck,
                    created: Arc::default(),
                    closed: Arc::default(),
                }
            }
        }

        impl Component for $ty {
            type Kind = kind::Resource;
            type Config = ();

            const KEY: &'static str = $key;

            fn metadata() -> Metadata {
                Metadata::new(nebula_resource::metadata_name!($key), "")
            }
        }

        #[async_trait]
        impl Provider for $ty {
            type Instance = usize;
            type Topology = Pooled<Self>;

            async fn create(&self, _: &(), _: &ResourceContext) -> Result<usize, Error> {
                Ok(self.created.fetch_add(1, Ordering::SeqCst))
            }

            async fn destroy(&self, instance: usize, _: TeardownCx) -> Result<(), Error> {
                if instance < self.stuck {
                    tokio::time::sleep(STUCK_TEARDOWN).await;
                }
                self.closed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        impl PoolProvider for $ty {
            async fn recycle(
                &self,
                _: &usize,
                _: &InstanceMetrics,
            ) -> Result<RecycleDecision, Error> {
                Ok(RecycleDecision::Keep)
            }
        }
    };
}

row!(DeadBackend, "retirement.dead-backend");
row!(Healthy, "retirement.healthy");

fn register<R>(manager: &Manager, resource: R, scope: ScopeLevel)
where
    R: Provider<Config = (), Topology = Pooled<R>> + PoolProvider + Clone,
{
    manager
        .register(RegistrationSpec {
            resource,
            config: (),
            scope,
            slot_identity: SlotIdentity::Unbound,
            topology: Pooled::new(
                PoolConfig {
                    max_size: 16,
                    ..Default::default()
                },
                0,
            ),
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("register");
}

fn context(workspace: Option<WorkspaceId>) -> ResourceContext {
    ResourceContext::minimal(
        Scope {
            workspace_id: workspace,
            ..Default::default()
        },
        tokio_util::sync::CancellationToken::new(),
    )
}

/// Leaves `count` idle instances in the row `ctx` resolves to.
async fn fill<R>(manager: &Manager, ctx: &ResourceContext, count: usize)
where
    R: Provider<Config = (), Topology = Pooled<R>> + PoolProvider + Clone,
{
    let mut leases = Vec::new();
    for _ in 0..count {
        leases.push(
            manager
                .acquire::<R>(ctx, &AcquireOptions::default())
                .await
                .expect("lease"),
        );
    }
    // The first instance created comes back last, so a LIFO row closes it first.
    for lease in leases.into_iter().rev() {
        assert_eq!(
            lease.release().await.expect("release"),
            ReleaseOutcome::Completed
        );
    }
}

async fn wait_until(closed: &AtomicUsize, expected: usize) -> Duration {
    let started = tokio::time::Instant::now();
    while closed.load(Ordering::SeqCst) < expected && started.elapsed() < STUCK_TEARDOWN {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    started.elapsed()
}

/// Rows on a dead backend used to take both of the supervisor's places, and a
/// whole-key removal stopped it from taking any other row until it was done.
#[tokio::test(start_paused = true)]
async fn rows_on_a_dead_backend_do_not_hold_up_another_rows_teardown() {
    for whole_key in [false, true] {
        // One worker per lane: the tightest configuration an operator can pick.
        let manager = Manager::with_config(ManagerConfig::default().with_release_queue_workers(1));
        let mut scopes = Vec::new();
        for _ in 0..3 {
            let workspace = WorkspaceId::new();
            register(
                &manager,
                DeadBackend::new(1),
                ScopeLevel::Workspace(workspace),
            );
            fill::<DeadBackend>(&manager, &context(Some(workspace)), 1).await;
            scopes.push(ScopeLevel::Workspace(workspace));
        }
        let healthy = Healthy::new(0);
        register(&manager, healthy.clone(), ScopeLevel::Global);
        fill::<Healthy>(&manager, &context(None), 2).await;

        let dead = nebula_resource::key_of::<DeadBackend>();
        if whole_key {
            manager.remove(&dead).expect("remove every row");
        } else {
            for scope in &scopes {
                manager
                    .remove_for(&dead, scope, &SlotIdentity::Unbound)
                    .expect("remove one row");
            }
        }
        // Lets the supervisor take the stuck rows first.
        tokio::time::sleep(Duration::from_millis(1)).await;
        manager
            .remove(&nebula_resource::key_of::<Healthy>())
            .expect("remove the healthy row");

        let waited = wait_until(&healthy.closed, 2).await;
        assert!(
            waited < Duration::from_secs(1),
            "whole key {whole_key}: the healthy row waited {waited:?} for another row's backend"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn one_stuck_instance_does_not_hold_up_the_rest_of_its_row() {
    let manager = Manager::new();
    let row = DeadBackend::new(1);
    register(&manager, row.clone(), ScopeLevel::Global);
    fill::<DeadBackend>(&manager, &context(None), 12).await;
    manager
        .remove(&nebula_resource::key_of::<DeadBackend>())
        .expect("remove the row");

    let waited = wait_until(&row.closed, 11).await;
    assert!(
        waited < Duration::from_secs(1),
        "eleven answering instances waited {waited:?} for the stuck one"
    );
}
