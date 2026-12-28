---
name: Nebula observability contract
description: SLI / SLO / error budget, structured event schema for execution_journal, core analysis loop for operators.
status: accepted
last-reviewed: 2026-04-17
related: [PRODUCT_CANON.md, MATURITY.md]
---

# Nebula observability contract

## 1. Service level indicators (SLIs)

Nebula's SLIs describe observable, measurable engine behavior that matters to operators. Each SLI has a measurement method (where the number comes from), a rolling window (typically 28 days), and a canonical name used in dashboards and alerts.

| SLI | Measurement | Window |
|---|---|---|
| `execution_terminal_rate` | `SELECT count(*) FILTER (WHERE status IN ('succeeded','failed','cancelled')) / count(*) FROM executions WHERE started_at >= now() - interval '28 days'` | 28d |
| `cancel_honor_latency_p95` | Histogram of `cancelled_at - cancel_requested_at` over the same window | 28d, p95 |
| `checkpoint_write_success_rate` | Ratio of successful checkpoint writes to attempted checkpoint writes (emitted from `nebula-execution` metrics) | 28d |
| `dispatch_lag_p95` | Histogram of `control_queue_drained_at - control_queue_inserted_at` | 28d, p95 |

## 2. Service level objectives (SLOs)

SLOs are operator commitments. Numbers below are targets; actuals live in the maturity dashboard per crate (`docs/MATURITY.md` `SLI ready` column) and in the runtime dashboard outside this repo.

| SLI | SLO target | Rationale |
|---|---|---|
| `execution_terminal_rate` | ≥ 99.0% | 1% budget absorbs legitimate long-running / externally-blocked runs and genuine engine failures. |
| `cancel_honor_latency_p95` | ≤ 5 seconds under default dispatch interval | Operators expect "cancel" to mean "stop within a few seconds"; slower violates §10 knife step 5. |
| `checkpoint_write_success_rate` | ≥ 99.9% | Checkpoint loss degrades recovery fidelity; §11.5 best-effort framing assumes rare failure. |
| `dispatch_lag_p95` | ≤ 1 second | Control-plane signals (cancel, trigger) must feel immediate to operators. |

## 3. Error budgets

Error budget = `1 - SLO`. Budgeting policy:

- Budget burn > 10% in a rolling 7-day window triggers an investigation (not paging).
- Budget burn > 50% in 24 hours pages the on-call.
- Budget reset is rolling, not calendar — no "fresh budget on the 1st" effect.

## 4. Structured event schema (execution_journal)

The journal table is `execution_journal`. Rows are appended through
`nebula_storage_port::dto::JournalEntry` — an opaque `{seq, payload}` pair — in the
same commit as the state transition (`TransitionBatch::journal`).

**Only execution-control decisions and the change of a build are journaled today**
(§4.1, §4.2). `nebula-engine` does not yet fill the batch's journal rows for node and execution lifecycle events.
The schema below is the planned event shape for those (the closed `JournalEntry`
variant set in `crates/execution/src/journal.rs`).

Every durable event appended to `execution_journal` follows this shape. The
sketch below is a planned envelope, not the current variant fields — each
`nebula_execution::journal::JournalEntry` variant today carries `timestamp`
plus a few typed fields (node_key, error, reason, status, output_bytes),
and the persisted wire row is the opaque
`{seq, payload}` pair described above:

```jsonc
{
  "execution_id": "exec_...",
  "node_id": "node_...",
  "attempt": 1,
  "correlation_id": "trace_...",
  "trace_id": "...",       // OpenTelemetry
  "span_id": "...",        // OpenTelemetry
  "event": "execution_started" | "node_scheduled" | "node_started" | "node_completed" | "node_failed" | "node_skipped" | "execution_completed" | "execution_failed" | "cancellation_requested" | ...,
  "payload": { ... },      // event-type specific
  "timestamp": "2026-04-17T..."
}
```

High-cardinality fields (`execution_id`, `node_id`, `correlation_id`, `trace_id`) are required; the event vocabulary is the closed `JournalEntry` variant set in `crates/execution/src/journal.rs` (serde tag `event`, snake_case).

Principle (from Observability Engineering): append rich structured events first, aggregate to metrics second. Never add a metric without the underlying event being available for drill-down.

### 4.1 Execution-control operator outcomes (NS21)

The first of the two production journal writers is the execution owner's control decision.
`JournalEntry::ControlObserved` (`event = "control_observed"`) carries a versioned
`ExecutionControlObservationV1` (`crates/execution/src/control_observation.rs`):
a closed `outcome`, a typed framework `reason` (no provider text), the retained
`source` (control-queue row and queue claim generation, or the accepted-turn
marker; a job-dispatch source survives only in historical observations, since
the job-dispatch channel was removed), the execution lease generation, an
optional node attempt, and for `flavor-mismatch` the expected and actual
worker-flavor revisions.

| `outcome` | Recorded when | `reason` codes |
|---|---|---|
| `accepted` | a control turn commits with its checkpoint, marker and queue completion | `control_accepted` |
| `fenced` | a verified delivery presents a superseded queue claim or execution lease | `claim_superseded`, `lease_fenced`, `lease_expired`, `lease_absent` |
| `deferred` | the live owner must reload a newer execution version | `execution_version_conflict` |
| `throttled` | node admission (rate limit) refuses a leased, accepted turn before provider dispatch | `admission_throttled` |
| `recovered` | recovery acceptance takes over a retained accepted turn that lost its owner (the next turn of a paused execution lost none, and is not recorded) | `accepted_turn_recovered` |
| `flavor-mismatch` | a claimed delivery addresses an execution pinned to another worker flavor | `exact_flavor_mismatch` |

Refusals are written by the backend inside the owner transaction that verified the
delivery, deduplicated by `port_execution_control_observation_receipts` (migration
0063): a redelivered refusal acknowledges the existing receipt and appends nothing.
A refused actor never receives journal write authority of its own. A Start or job
handoff refused before any owner takes the execution (another live lease, a stale
version, a superseded claim) rolls back and is redelivered; it is not journaled,
and the vocabulary carries no reason that nothing produces.

The observation never replaces, masks or delays the decision it observes. A
control-turn refusal (fenced, deferred, flavor-mismatch) returns its definite
outcome even when writing the observation fails (`observation_acknowledgement =
unrecorded`, rolled back) or its commit acknowledgement is lost (`unknown`): the
refusal changed nothing, so no acceptance is in doubt. A failed flavor-mismatch
observation leaves the exact-load rejection in charge. A redelivered flavor
mismatch reports the existing receipt's immutable expected/actual snapshot, or
no snapshot if it cannot be read, never the retrying runtime's values. An
admission refusal attributed to its owner is settled the same way. An admission refusal is
gated only by the live lease, never by the aggregate version, and one the owner
cannot attribute (no accepted-turn marker, stale lease, backend failure) never
replaces the node's rate-limit error. Every such missing observation is counted
on `nebula_execution_control_observations_unrecorded_total` (same `outcome` ×
`backend` labels) and logged as a warning, so a journal that under-reports is
visible.

Known limitation: a `throttled` observation takes its source from the
execution's single accepted-turn marker for the live lease generation. That
marker holds only the latest acceptance: a Resume or Restart committed under the
same lease replaces the Start or job delivery it records. A throttle is therefore
attributed to the most recent accepted delivery of the owning lease, which may
not be the delivery that scheduled the refused node.

Telemetry is an observation of the persisted decision, never its source of truth:
`nebula_execution_control_outcomes_total` counts newly recorded decisions with
exactly two labels, `outcome` (the six values above) and `backend`
(`in_memory`, `sqlite`, `postgres`) — 18 series at most. Execution, tenant,
node, generation and revision identities are span fields only. The deciding spans
(`commit_claimed_control`, `prepare_resume_lease`, `record_admission_refusal`,
`record_claimed_flavor_refusal`) carry `execution_id`, `org_id`, `workspace_id`,
`backend`, `outcome` and `observation_acknowledgement`.

The execution logs handler (`get_execution_logs`) is not routed yet. The versioned
API contract exists; lifecycle journal production and its bounded typed read
projection remain separate work. Node inspection instead reads the committed
execution snapshot through the mounted detail route.

### 4.2 Change of the build

`JournalEntry::BuildChanged` (`event = "build_changed"`) records that an execution
goes on under another build of the server. It names the plan and the worker flavor
before and after, and is written in the commit that replaces them
(`crates/engine/src/execution_carry_over.rs`). The span `carry_over` carries the
`outcome` (`moved`, `not_needed`, `not_due`, `error`) and for an error a stable `error_code`
(`EXECUTION_CARRY_OVER:*`). An execution that has to wait for its own build is not
journaled: nothing about it changed. The worker logs a warning with the codes and
places, and again every quarter of an hour while it waits (it remembers up to 100,000
such executions; beyond that they are checked and logged at every pass).

## 5. Core analysis loop

Operator procedure for any failed or stuck run:

0. **Which run?** `GET /api/v1/orgs/{org}/workspaces/{ws}/executions?status=failed,timed_out`
   lists the workspace's execution history newest first (add `workflow_id`,
   `created_after`, `created_before`; page with `cursor`). The status filter reads the
   listing projection the execution owner writes with every state snapshot
   (`TransitionBatch::new`, execution baseline), so it is never staler than the
   last commit.
1. **What failed?** `GET /api/v1/orgs/{org}/workspaces/{ws}/executions/{exec}`
   returns `nodes`, with statuses, attempts, framework failure codes and recorded
   outputs from one committed snapshot. `snapshot_version` identifies that read.
   Internal replay/claim identities and external blob storage keys are excluded.
2. **When?** Compare RFC3339 `started_at` / `finished_at` on the execution and node.
   An absent start time means it has not run; creation is reported separately.
   Attempts expose `recorded_at` and `finished_at`: the owner currently records
   them after dispatch resolves, so these are not per-attempt duration evidence.
   Cross-reference spans for in-flight activity newer than the snapshot.
3. **What changed?** Check recent deploys, config changes, dependency upgrades — `MATURITY.md` `frontier` crates are likely culprits if the run touched them.
4. **What to try?** Use the failure identity and recorded attempt history to diagnose
   the run. `retryable` describes the failure, not permission to repeat a remote
   effect. Preserve unknown outcomes for reconciliation; terminal execution retry
   is not yet supplied by the HTTP restart stub.

This loop is the operational half of PRODUCT_CANON §2 success sentence: *you can explain what happened in a run without reading Rust source.*

## 6. Credential-level observability

`CredentialMetrics` (`nebula-credential::metrics`) defines well-known counter names for credential lifecycle operations. All counters use the `nebula.credential.` prefix and are emitted through a `MetricsEmitter` injected via context (not a global/static registry).

| Metric name | Meaning |
|---|---|
| `nebula.credential.resolve_total` | Total credential resolutions attempted |
| `nebula.credential.refresh_total` | Total credential refreshes attempted |
| `nebula.credential.refresh_failed_total` | Total credential refresh failures |
| `nebula.credential.test_total` | Total credential connectivity tests |
| `nebula.credential.rotations_total` | Total credential rotations completed |
| `nebula.credential.tamper_detection_total` | Total tamper detection events |
| `nebula.credential.refresh.err_uri_rejected_total` | Total IdP `error_uri` values rejected by `sanitize_error_uri` (SEC-02 hardening 2026-04-27) — labels: `reason ∈ {scheme, controlchars, parse_failed}` |
| `nebula.credential.refresh.body_truncated_total` | Total non-2xx token responses rejected by the bounded reader (SEC-01 hardening 2026-04-27) — labels: `reason ∈ {content_length_too_large, body_too_large, read_chunk}` |

Standard labels: `credential_key` (e.g. `"github_token"`), `outcome` (`"success"` / `"failure"`), `reason` (refresh failure reason).

> **SEC-01/02 metric emission status (2026-04-27).** Per credential security hardening (archived sub-spec; see the maintainers' private design vault) §6, the metric *names* are reserved here as part of the doc-sync stage (`docs/PRODUCT_CANON.md` §3.5 and §4.5 operational honesty: a new error path must register its observability surface alongside the code that emits it). Emission wiring is deferred to the metric-bus integration cascade — the security-hardening fix surfaces the rejection paths via typed `TokenHttpError` (bounded reader) and the `[*_redacted]` placeholder (sanitizer). When the credential-metrics emitter is wired through `parse_token_response`, both counters get bumped at the existing `Err(...)` returns; no new error semantics are introduced in this stage.

**Analysis loop integration:** when investigating credential-related failures, include credential metrics alongside `execution_journal` events (only execution-control decisions and the change of a build are journaled today, §4.1 and §4.2). A spike in `refresh_failed_total` or `tamper_detection_total` is an early signal before execution failures surface.

## 7. Credential refresh coordinator (two-tier L1+L2)

The two-tier refresh coordinator (design archived; see the maintainers' private design vault — refresh coordination sub-spec) coordinates rotation across replicas via an in-process L1 coalescer plus a durable L2 claim repo. Three observability surfaces let operators audit cross-replica behavior without reading Rust source:

### 7.1 Metrics

All five series live in `nebula_metrics::naming::NEBULA_CREDENTIAL_REFRESH_COORD_*` and are emitted through pre-bound `RefreshCoordMetrics` handles attached to the `RefreshCoordinator` at composition time. Cardinality is closed by construction — every label set is enumerated in the `refresh_coord_*` submodules.

| Metric | Type | Labels | Cardinality | Meaning |
|---|---|---|---|---|
| `nebula_credential_refresh_coord_claims_total` | counter | `outcome={acquired,contended,outcome_unknown,exhausted}` | 4 series | L2 claim acquisition outcomes. `exhausted` means ordinary contention consumed the retry budget; `outcome_unknown` means an expired `RefreshInFlight` row denied provider replay and remains durable poison until explicit reconciliation. |
| `nebula_credential_refresh_coord_coalesced_total` | counter | `tier={l1,l2}` | 2 series | Refresh calls coalesced rather than running an IdP POST. `l1` = same-process oneshot waiter; `l2` = post-backoff state recheck found another replica refreshed first (`CoalescedByOtherReplica`). |
| `nebula_credential_refresh_coord_sentinel_events_total` | counter | `action={recorded,reauth_triggered}` | 2 series | Sentinel accounting by the reclaim sweep. `recorded` ticks once per distinct poisoned claim UUID; repeated requests/sweeps do not spend the threshold budget. `reauth_triggered` ticks after the owner-qualified storage transaction commits the database-clock threshold and durable `ReauthRequired` aggregate transition. Event publication remains a lossy post-commit observation. |
| `nebula_credential_refresh_coord_reclaim_sweeps_total` | counter | `outcome={reclaimed,outcome_unknown_accounted,no_work}` | 3 series | Reclaim-sweep outcomes. `reclaimed` means only pre-provider normal rows were deleted. `outcome_unknown_accounted` takes precedence for a mixed sweep: evidence was recorded while an expired `RefreshInFlight` row remained fail-closed poison. |
| `nebula_credential_refresh_coord_hold_duration_seconds` | histogram | (none) | 1 series | Time from L2 acquisition until coordinator finalization/drop. The cancel-safe critical section may outlive `refresh_timeout`, and heartbeat renews `claim_ttl`; a rising tail is a slow/stuck-integration signal, not proof of lease expiry. |

### 7.2 Tracing spans

Three spans wrap the coordinator and reclaim sweep paths.

| Span | Site | Attributes |
|---|---|---|
| `credential.refresh.coordinate` | `RefreshCoordinator::refresh_coalesced` | `credential_id`, `replica_id`, `tier` (closed set `{l1, l1_no_progress, l1_outcome_unknown, l2_acquired, l2_coalesced, l2_outcome_unknown}` — see note below) |
| `credential.refresh.claim.acquire` | per L2 `try_claim` attempt inside the backoff loop | `credential_id`, `replica_id`, `attempt` (0-indexed) |
| `credential.refresh.sentinel.detected` | per stuck `RefreshInFlight` row in `run_one_sweep` | `credential_id`, `crashed_holder`, `generation` |

**`tier` value semantics (closed set of six).** The span field is recorded at the actual outcome site, never speculatively, so an operator reading the span knows precisely which path the call took:

- `l1` — same-process L1 oneshot resolved; the caller was a waiter and was woken without running the closure. Pairs with `coalesced_total{tier="l1"}`.
- `l1_no_progress` — the L1 winner reached an exact, replay-safe outcome without advancing authoritative state. The waiter surfaces `PriorAttemptNoProgress`; it does not automatically replay the operation and does not increment the coalesced metric.
- `l1_outcome_unknown` — same-process waiter reached `refresh_timeout` or its sender closed abnormally before exact completion. It surfaces `CriticalOutcomePending`, never increments the coalesced metric, and emits `credential.refresh.l1.wait.outcome_unknown`.
- `l2_acquired` — won L1, acquired the L2 claim, and ran the user's refresh closure. Pairs with `claims_total{outcome="acquired"}`.
- `l2_coalesced` — won L1, contended L2, slept on backoff, then the post-backoff state recheck found another replica had already refreshed. Surfaces as `RefreshError::CoalescedByOtherReplica`. Pairs with `coalesced_total{tier="l2"}`.
- `l2_outcome_unknown` — won L1 but found an expired `RefreshInFlight` row. Provider dispatch was denied, the call surfaced `CriticalOutcomePending`, and the row remains durable poison. Pairs with `claims_total{outcome="outcome_unknown"}` and the structured `credential.refresh.claim.outcome_unknown` event.

The distinction between `l2_acquired` and `l2_coalesced` is load-bearing: a span tagged `l2_acquired` in production logs is a true claim acquisition, whereas `l2_coalesced` is a near-miss that fired the n8n #13088 protection path. Treating them as a single `l2` value (as an earlier draft did) would conflate "acquired the row" with "another replica beat us to it" — operationally distinct outcomes.

The metric labels `coalesced_total{tier=l1|l2}` keep the original two-value vocabulary because the metric only counts exact coalesce events. `l1_no_progress` and `l1_outcome_unknown` are deliberately excluded. The L2 non-coalesce span values map to `claims_total`: `l2_acquired` to `outcome="acquired"` and `l2_outcome_unknown` to `outcome="outcome_unknown"`.

### 7.3 Audit events

The coordinator emits three events through the same `AuditSink` used by `AuditLayer` for
owner-bound `CredentialPersistence` operations. Audit value types live in `nebula-credential` and
the storage decorator lives in `nebula-storage`; the operation enum is `#[non_exhaustive]`.

| Variant | Fields | When |
|---|---|---|
| `RefreshCoordClaimAcquired` | `credential_id`, `holder`, `ttl_secs` | once per L2 claim acquired |
| `RefreshCoordSentinelTriggered` | `credential_id`, `recent_count` | once per newly-accounted poisoned claim UUID |
| `RefreshCoordReauthThresholdReached` | `credential_id`, `reason` (`"sentinel_repeated"` for sub-spec §3.4 escalations) | once per newly-accounted incident whose rolling-window count is at or above the threshold; observational, not proof of a durable credential mutation |

Sink failures are logged at `warn!` but do not propagate to callers. The
store-side `AuditLayer` emits mutation observations only after an acknowledged
commit and is likewise best-effort: it never turns an audit-sink outage into a
false mutation failure or retries an ambiguous write. The decorator is not a
transaction boundary; durable mutation-plus-audit delivery belongs to the K3
transactional outbox.

### 7.4 Sample PromQL queries

```promql
# L2 claim contention rate (per minute) by replica.
rate(nebula_credential_refresh_coord_claims_total{outcome="contended"}[1m])

# L1 coalesce hit rate — fraction of refresh calls saved by the
# in-process L1 oneshot. High values are the *normal* case for hot
# credentials inside one replica (many concurrent callers, one IdP POST).
sum(rate(nebula_credential_refresh_coord_coalesced_total{tier="l1"}[5m]))
  /
(sum(rate(nebula_credential_refresh_coord_coalesced_total{tier="l1"}[5m]))
  + sum(rate(nebula_credential_refresh_coord_claims_total{outcome="acquired"}[5m])))

# L2 coalesce hit rate — fraction of refresh calls saved by the
# cross-replica post-backoff recheck. This is the n8n #13088 "near miss"
# signal: low/zero is normal; SUSTAINED elevation means two or more
# replicas are racing on the same credential and the recheck is the only
# thing preventing a double-POST. Alert when this trends up.
sum(rate(nebula_credential_refresh_coord_coalesced_total{tier="l2"}[5m]))
  /
(sum(rate(nebula_credential_refresh_coord_coalesced_total{tier="l2"}[5m]))
  + sum(rate(nebula_credential_refresh_coord_claims_total{outcome="acquired"}[5m])))

# Crashed-runner storm signal — pair these to triage.
sum(rate(nebula_credential_refresh_coord_reclaim_sweeps_total{outcome="reclaimed"}[5m]))
sum(increase(nebula_credential_refresh_coord_reclaim_sweeps_total{outcome="outcome_unknown_accounted"}[5m])) > 0
sum(rate(nebula_credential_refresh_coord_sentinel_events_total{action="recorded"}[5m]))

# Reauth-required observations crossing zero in the last hour — alert level.
increase(nebula_credential_refresh_coord_sentinel_events_total{action="reauth_triggered"}[1h]) > 0

# Hold duration P99 — compare with refresh_timeout to detect detached slow work.
# Values above the original claim_ttl are allowed while heartbeat renews the lease.
histogram_quantile(0.99, sum(rate(nebula_credential_refresh_coord_hold_duration_seconds_bucket[5m])) by (le))
```

**Analysis loop integration:** an `outcome="exhausted"` crossing zero or a `reauth_triggered` increment is a paging-class event. Cross-reference the `credential.refresh.coordinate` span's `trace_id` with the `execution_journal` (no journal rows exist yet — #1013) to find which actions were waiting on the failed refresh. The sentinel event bus is deliberately non-authoritative; `reauth_triggered` is emitted only after the owner-qualified transaction commits, while an authoritative consumer still reads the credential aggregate rather than relying on event delivery.

## 8. Resource credential-hook settlement

Resource credential hooks separate terminal execution from caller observation.
`nebula_resource_credential_{rotation,revoke}_attempts_total` has four terminal
`outcome` values: `success`, `failed`, `timed_out`, and `abandoned`. Exactly one
terminal series increments per dispatch. Accepted hooks that remain in flight
when a caller's post-admission observation budget expires increment the separate
`nebula_resource_credential_{rotation,revoke}_observations_total{outcome="deferred"}`
series; their eventual terminal result still increments the attempts counter.

This amendment adds exactly one bounded observation series per direction. The
closed vocabulary has five values across the two metric families; `deferred` is
never terminal loss and `abandoned` is never an in-flight alias. No resource key,
credential id, tenant id, or slot name is a metric label. Correlation remains in
the credential-free structured resource event and tracing fields.
