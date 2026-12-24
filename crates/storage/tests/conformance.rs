//! Backend conformance matrix (spec-16 §5 / §9).
//!
//! One behavioral suite asserted across every storage backend. Each
//! `#[case]` binds a [`Backend`] implementation; the shared assertions in
//! [`harness`] encode the abstract concurrency + tenancy contract.
//!
//! Skip-clean policy (via `skip_reason`): the Postgres case skips when
//! `DATABASE_URL` is unset or the `postgres` feature is disabled, unless
//! `NEBULA_REQUIRE_POSTGRES` is set, which makes either a hard failure.
//! Invalid configured URLs fail; their values are never printed by the gate.
//! SQLite skips when built without `--features sqlite`. An optional skipped
//! backend prints a WARN and passes; it does not count as runtime verification.
//!
//! Backends whose adapter does not exist yet make `Backend` return the
//! store via `unimplemented!()`, so the suite compiles and that backend's
//! cases are red. That red is the TDD target for the remaining P2 tasks.

#![expect(
    clippy::print_stderr,
    reason = "conformance harness reports skip/diagnostic lines to stderr"
)]

#[path = "conformance/mod.rs"]
mod harness;

use harness::{
    Backend, InMemoryBackend, PostgresBackend, ScopedBackend, SqliteBackend, assert_atomic_triple,
    assert_cancel_request_is_durable_and_scoped, assert_cas_conflict,
    assert_control_queue_outbox_and_fencing,
    assert_control_queue_release_returns_row_for_redelivery,
    assert_control_queue_same_processor_aba_is_fenced, assert_create_get_roundtrip,
    assert_cross_scope_commit_is_rejected, assert_cross_scope_get_is_none,
    assert_deleted_workflow_hides_its_versions, assert_due_timers_page_in_wake_order,
    assert_expired_rollbacks_are_released, assert_get_published_is_highest_numbered,
    assert_history_is_scope_isolated, assert_history_orders_filters_and_pages,
    assert_idempotency_first_writer_wins, assert_journal_visibility_and_scope,
    assert_live_lease_blocks_acquire, assert_non_resume_row_still_exhausts,
    assert_recorded_cancel_makes_a_live_execution_due,
    assert_resume_row_exempt_from_reclaim_budget, assert_resume_target_survives_queue_round_trip,
    assert_save_with_version_is_atomic, assert_stale_fencing_is_fenced_out,
    assert_status_projection_follows_commit,
    assert_terminal_commit_rejects_incompatible_reference_transition,
    assert_terminal_commit_releases_live_reference, assert_terminal_commit_retains_rollback_window,
    assert_versions_are_scope_isolated, assert_webhook_activation_and_scope,
    assert_webhook_system_surface, assert_workflow_store_contract,
    assert_workspace_owned_rows_require_their_workspace, skip_reason,
};
use rstest::rstest;
use std::future::Future;

fn in_memory() -> Box<dyn Backend> {
    Box::new(InMemoryBackend::default())
}

fn sqlite() -> Box<dyn Backend> {
    Box::new(SqliteBackend::default())
}

fn postgres() -> Box<dyn Backend> {
    Box::new(PostgresBackend::default())
}

/// Run `body` against `backend`, skipping cleanly (WARN + pass) when the
/// backend's prerequisites are not met.
async fn run<F, Fut>(backend: Box<dyn Backend>, body: F)
where
    F: FnOnce(Box<dyn Backend>) -> Fut,
    Fut: Future<Output = ()>,
{
    if let Some(reason) = skip_reason(backend.as_ref()) {
        eprintln!("WARN [conformance] {reason}");
        return;
    }
    body(backend).await;
}

macro_rules! matrix {
    ($name:ident, $assertion:path) => {
        #[rstest]
        #[case::in_memory(in_memory())]
        #[case::sqlite(sqlite())]
        #[case::postgres(postgres())]
        #[tokio::test]
        async fn $name(#[case] backend: Box<dyn Backend>) {
            run(backend, |b| async move {
                let _observation = $assertion(b.as_ref()).await;
            })
            .await;
        }
    };
}

/// Invariants the relational schema enforces across aggregates. The
/// in-memory backend keeps every aggregate's own invariants but not
/// references between aggregates (`docs/database-standard.md`, "Backends"),
/// so these run on SQL only.
macro_rules! relational_matrix {
    ($name:ident, $assertion:path) => {
        #[rstest]
        #[case::sqlite(sqlite())]
        #[case::postgres(postgres())]
        #[tokio::test]
        async fn $name(#[case] backend: Box<dyn Backend>) {
            run(backend, |b| async move { $assertion(b.as_ref()).await }).await;
        }
    };
}

relational_matrix!(
    workspace_owned_rows_require_their_workspace,
    assert_workspace_owned_rows_require_their_workspace
);
relational_matrix!(
    queue_rows_require_their_execution,
    harness::assert_queue_rows_require_their_execution
);
relational_matrix!(
    queue_rows_cascade_with_their_execution,
    harness::assert_queue_rows_cascade_with_their_execution
);
relational_matrix!(
    dispatch_writes_require_live_parents,
    harness::assert_dispatch_writes_require_live_parents
);
relational_matrix!(
    triggers_cascade_with_their_workflow,
    harness::assert_triggers_cascade_with_their_workflow
);
relational_matrix!(
    resources_require_a_live_workspace,
    harness::resources::assert_resources_require_a_live_workspace
);
relational_matrix!(
    resource_status_needs_a_live_resource,
    harness::resources::assert_resource_status_needs_a_live_resource
);
relational_matrix!(
    resource_rows_cascade_with_their_owner,
    harness::resources::assert_resource_rows_cascade_with_their_owner
);

matrix!(
    deleted_workflow_hides_its_versions,
    assert_deleted_workflow_hides_its_versions
);
matrix!(create_get_roundtrip, assert_create_get_roundtrip);
matrix!(cas_conflict_returns_actual, assert_cas_conflict);
matrix!(
    stale_fencing_is_fenced_out,
    assert_stale_fencing_is_fenced_out
);
matrix!(live_lease_blocks_acquire, assert_live_lease_blocks_acquire);
matrix!(atomic_triple_all_or_nothing, assert_atomic_triple);
matrix!(
    idempotency_first_writer_wins,
    assert_idempotency_first_writer_wins
);
matrix!(cross_scope_get_is_none, assert_cross_scope_get_is_none);
matrix!(
    cancel_request_is_durable_and_scoped,
    assert_cancel_request_is_durable_and_scoped
);
matrix!(
    cross_scope_commit_is_rejected,
    assert_cross_scope_commit_is_rejected
);
matrix!(
    control_queue_outbox_and_fencing,
    assert_control_queue_outbox_and_fencing
);
matrix!(
    resume_target_survives_queue_round_trip,
    assert_resume_target_survives_queue_round_trip
);
matrix!(
    resume_row_exempt_from_reclaim_budget,
    assert_resume_row_exempt_from_reclaim_budget
);
matrix!(
    non_resume_row_still_exhausts,
    assert_non_resume_row_still_exhausts
);
matrix!(
    journal_visibility_and_scope,
    assert_journal_visibility_and_scope
);
matrix!(
    webhook_activation_and_scope,
    assert_webhook_activation_and_scope
);
matrix!(webhook_system_surface, assert_webhook_system_surface);
matrix!(
    status_projection_follows_commit,
    assert_status_projection_follows_commit
);
matrix!(
    history_orders_filters_and_pages,
    assert_history_orders_filters_and_pages
);
matrix!(history_is_scope_isolated, assert_history_is_scope_isolated);
matrix!(
    retention_deletes_only_old_terminal_executions,
    harness::assert_retention_deletes_only_old_terminal_executions
);
matrix!(
    retention_keeps_unexpired_rollback_windows,
    harness::assert_retention_keeps_unexpired_rollback_windows
);
matrix!(
    question_lands_with_its_commit,
    harness::questions::assert_question_lands_with_its_commit
);
matrix!(
    one_answer_wins_and_wakes_the_node,
    harness::questions::assert_one_answer_wins_and_wakes_the_node
);
matrix!(
    deadline_refuses_the_answer,
    harness::questions::assert_deadline_refuses_the_answer
);
matrix!(
    ending_run_takes_no_answer,
    harness::questions::assert_ending_run_takes_no_answer
);
matrix!(
    answer_races_the_end_of_the_run,
    harness::questions::assert_answer_races_the_end_of_the_run
);
matrix!(
    open_questions_filter_and_page,
    harness::questions::assert_open_questions_filter_and_page
);
matrix!(
    questions_are_scoped_and_purged,
    harness::questions::assert_questions_are_scoped_and_purged
);
matrix!(
    due_timers_page_in_wake_order,
    assert_due_timers_page_in_wake_order
);
matrix!(
    recorded_cancel_makes_a_live_execution_due,
    assert_recorded_cancel_makes_a_live_execution_due
);
matrix!(workflow_store_contract, assert_workflow_store_contract);
matrix!(
    save_with_version_is_atomic,
    assert_save_with_version_is_atomic
);
matrix!(
    get_published_is_highest_numbered,
    assert_get_published_is_highest_numbered
);
matrix!(
    versions_are_scope_isolated,
    assert_versions_are_scope_isolated
);

matrix!(
    terminal_commit_releases_live_reference,
    assert_terminal_commit_releases_live_reference
);
matrix!(
    terminal_commit_retains_rollback_window,
    assert_terminal_commit_retains_rollback_window
);
matrix!(
    terminal_commit_rejects_incompatible_reference_transition,
    assert_terminal_commit_rejects_incompatible_reference_transition
);
matrix!(
    expired_rollbacks_are_released,
    assert_expired_rollbacks_are_released
);
matrix!(
    control_queue_same_processor_aba_is_fenced,
    assert_control_queue_same_processor_aba_is_fenced
);
matrix!(
    control_queue_release_returns_row_for_redelivery,
    assert_control_queue_release_returns_row_for_redelivery
);

#[rstest]
#[case::in_memory(
    in_memory(),
    "in-memory",
    "NEBULA_CLAIM_FENCING_IN_MEMORY_OBSERVATIONS_PATH"
)]
#[case::sqlite(sqlite(), "sqlite", "NEBULA_CLAIM_FENCING_SQLITE_OBSERVATIONS_PATH")]
#[case::postgres(
    postgres(),
    "postgresql",
    "NEBULA_CLAIM_FENCING_POSTGRES_OBSERVATIONS_PATH"
)]
#[tokio::test]
async fn claim_generation_raw_observations(
    #[case] backend: Box<dyn Backend>,
    #[case] backend_name: &str,
    #[case] env: &str,
) {
    if let Some(reason) = skip_reason(backend.as_ref()) {
        eprintln!("WARN [conformance] {reason}");
        return;
    }
    let control = assert_control_queue_same_processor_aba_is_fenced(backend.as_ref()).await;
    let Ok(path) = std::env::var(env) else {
        return;
    };
    let path = std::path::Path::new(&path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .unwrap();
    serde_json::to_writer_pretty(
        std::io::BufWriter::new(file),
        &serde_json::json!({
            "producer_version": 1,
            "contract": "claim-generation-fencing",
            "scenario_inventory_version": 2,
            "backend": backend_name,
            "queues": [control]
        }),
    )
    .unwrap();
}

#[rstest]
#[case::in_memory(
    in_memory(),
    "in-memory",
    "NEBULA_PERSISTENCE_AUTHORITY_IN_MEMORY_OBSERVATIONS_PATH"
)]
#[case::sqlite(
    sqlite(),
    "sqlite",
    "NEBULA_PERSISTENCE_AUTHORITY_SQLITE_OBSERVATIONS_PATH"
)]
#[case::postgres(
    postgres(),
    "postgresql",
    "NEBULA_PERSISTENCE_AUTHORITY_POSTGRES_OBSERVATIONS_PATH"
)]
#[tokio::test]
async fn persistence_authority_raw_observations(
    #[case] backend: Box<dyn Backend>,
    #[case] backend_name: &str,
    #[case] env: &str,
) {
    if let Some(reason) = skip_reason(backend.as_ref()) {
        eprintln!("WARN [conformance] {reason}");
        return;
    }
    let owner_fencing = assert_stale_fencing_is_fenced_out(backend.as_ref()).await;
    let lease_recovery = assert_live_lease_blocks_acquire(backend.as_ref()).await;
    let atomic_transition = assert_atomic_triple(backend.as_ref()).await;
    let publication_atomicity = assert_save_with_version_is_atomic(backend.as_ref()).await;
    let Ok(path) = std::env::var(env) else {
        return;
    };
    let path = std::path::Path::new(&path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .unwrap();
    serde_json::to_writer_pretty(
        std::io::BufWriter::new(file),
        &serde_json::json!({
            "producer_version": 1,
            "contract": "persistence-authority",
            "scenario_inventory_version": 1,
            "backend": backend_name,
            "owner_fencing": owner_fencing,
            "lease_recovery": lease_recovery,
            "atomic_transition": atomic_transition,
            "publication_atomicity": publication_atomicity
        }),
    )
    .unwrap();
}

// ── Scoped variant ────────────────────────────────────────────────────────
// The same contract suite, but every store is wrapped in the
// `nebula-tenancy` decorators (bound to one tenant). This proves the
// decorator is *transparent* for same-tenant operations: an assertion
// that runs purely within `scope_a` must stay green when every call is
// forced through the decorator. Cross-tenant *denial* (the security
// property the decorator adds) is proven in `cross_tenant_denial.rs`.
//
// Only the purely-`scope_a` assertions are included. The `cross_scope_*`
// / journal / webhook assertions pass an explicit foreign scope to probe
// the adapter's raw `WHERE` filtering — the decorator substitutes that
// away, so they are exercised in the dedicated denial suite instead.

fn scoped_in_memory() -> Box<dyn Backend> {
    Box::new(ScopedBackend::<InMemoryBackend>::default())
}

fn scoped_sqlite() -> Box<dyn Backend> {
    Box::new(ScopedBackend::<SqliteBackend>::default())
}

fn scoped_postgres() -> Box<dyn Backend> {
    Box::new(ScopedBackend::<PostgresBackend>::default())
}

macro_rules! scoped_matrix {
    ($name:ident, $assertion:path) => {
        #[rstest]
        #[case::in_memory(scoped_in_memory())]
        #[case::sqlite(scoped_sqlite())]
        #[case::postgres(scoped_postgres())]
        #[tokio::test]
        async fn $name(#[case] backend: Box<dyn Backend>) {
            run(backend, |b| async move {
                let _observation = $assertion(b.as_ref()).await;
            })
            .await;
        }
    };
}

scoped_matrix!(scoped_create_get_roundtrip, assert_create_get_roundtrip);
scoped_matrix!(
    scoped_status_projection_follows_commit,
    assert_status_projection_follows_commit
);
scoped_matrix!(
    scoped_history_orders_filters_and_pages,
    assert_history_orders_filters_and_pages
);
scoped_matrix!(scoped_cas_conflict_returns_actual, assert_cas_conflict);
scoped_matrix!(
    scoped_stale_fencing_is_fenced_out,
    assert_stale_fencing_is_fenced_out
);
scoped_matrix!(
    scoped_live_lease_blocks_acquire,
    assert_live_lease_blocks_acquire
);
scoped_matrix!(scoped_atomic_triple_all_or_nothing, assert_atomic_triple);
scoped_matrix!(
    scoped_idempotency_first_writer_wins,
    assert_idempotency_first_writer_wins
);
scoped_matrix!(
    scoped_control_queue_outbox_and_fencing,
    assert_control_queue_outbox_and_fencing
);
scoped_matrix!(
    scoped_question_lands_with_its_commit,
    harness::questions::assert_question_lands_with_its_commit
);
scoped_matrix!(
    scoped_one_answer_wins_and_wakes_the_node,
    harness::questions::assert_one_answer_wins_and_wakes_the_node
);
scoped_matrix!(
    scoped_deadline_refuses_the_answer,
    harness::questions::assert_deadline_refuses_the_answer
);
scoped_matrix!(
    scoped_ending_run_takes_no_answer,
    harness::questions::assert_ending_run_takes_no_answer
);
scoped_matrix!(
    scoped_answer_races_the_end_of_the_run,
    harness::questions::assert_answer_races_the_end_of_the_run
);
scoped_matrix!(
    scoped_open_questions_filter_and_page,
    harness::questions::assert_open_questions_filter_and_page
);
scoped_matrix!(
    scoped_workflow_store_contract,
    assert_workflow_store_contract
);
scoped_matrix!(
    scoped_save_with_version_is_atomic,
    assert_save_with_version_is_atomic
);
scoped_matrix!(
    scoped_get_published_is_highest_numbered,
    assert_get_published_is_highest_numbered
);
