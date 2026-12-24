# Recovery

What a resource does when its service stops answering.

---

## Overview

A workflow engine turns one dead service into many failures: every run that
needs it calls it, waits for a timeout and tries again. The runs hold their
places while they wait, and the service is hit hardest at the moment it comes
back.

So every row of a resource has a `RecoveryGate` (`crate::recovery`). It hears
how each call ended. After five calls in a row that nobody answered it closes:
callers wait, and one of them at a time tries the service again. The first
answer opens the gate for all.

Nothing has to be set up for it, and an action does not see it: its call waits a
moment, or fails with a retryable error that says when to come back.

---

## State machine

```text
       failures in a row               backoff over
Idle ────────────────────▶ Failed ────────────────────▶ InProgress
 ▲                           ▲                              │
 │                           └──── the attempt failed ──────┤
 └─────────────────── the service answered ─────────────────┘
```

| State | Meaning | What a caller gets |
|-------|---------|--------------------|
| `Idle` | The service answers, as far as anybody knows | goes on |
| `Failed` | It did not, and the next attempt is not due | waits; the first one at the due time makes the attempt |
| `InProgress` | One caller tries it | waits for the outcome |

A caller waits at most 10 seconds (`MAX_GATE_WAIT`), and never past its own
deadline; the attempts of one managed call share that time. It holds no
connection and no quota meanwhile. One that queued for a connection or for the
rate limit when the gate closed waits here too, and then queues again. The
caller that makes the attempt does not queue for the rate limit, since everybody
waits for it; it only waits out a pause the service asked for. When the next
attempt is not due within that time, it is refused at once: `Exhausted` with a
`retry_after`, sent state `NotSent`, so a node that writes is safe to run again.

There is no state for "given up". A gate that waited for an operator to open it
would keep a workflow down long after its service is back.

---

## What closes it

The gate counts silence, not errors. A service that answers with an error is
there, and one broken endpoint must not stop the calls to the others.

| How the call ended | What the gate hears |
|---|---|
| a success, `rejected`, `throttled`, `credential_refused` | an answer: the count starts again |
| `unreachable` | silence |
| `interrupted` | silence; an answer when it is marked `.answered()` |
| the unit's deadline, after at least 5 seconds | silence |
| the deadline or a cancel, earlier than that | nothing: the service may only be slow |
| an unclassified error | nothing |
| a checkout that failed `Transient` (`create`, `prepare`, `check`) | silence |
| any other failed checkout (`Exhausted`, `Permanent`, …) | nothing |
| a full pool, a revoked or suspended credential, a cancelled acquire | nothing: this side's own state |

The HTTP adapter of the SDK counts a failed connection, a lost one, and the
statuses with which a proxy says that nobody is behind it (`502`, `503` without
`Retry-After`, `504`, `521` to `524`) as silence. A `500` is an answer.

An author who makes the calls with a driver of their own decides the same with
the constructor of `OperationError` they return:

```rust
match driver.query(&sql).await {
    Ok(rows) => Ok(rows),
    // Nobody answered.
    Err(error) if error.is_closed() => Err(OperationError::interrupted("connection lost")),
    // The database answered that it is shutting down a transaction.
    Err(_) => Err(OperationError::interrupted("the server ended the query").answered()),
}
```

## The attempt

The caller whose turn it is makes its own call; there is no separate health
check that could succeed while the real calls fail. Every other attempt runs on
a new connection, the ones between on whatever the pool has: some outages leave
the open connections alive and refuse new ones, others are the reverse.

- An answer opens the gate and wakes everybody.
- Silence closes it again, for twice as long.
- A caller that is cancelled, or refused for a reason of its own, hands the
  attempt to the next.

## Backoff

The first attempt comes after `base_backoff`, each further one after twice the
time of the last, up to `max_backoff`. That is by default no longer than a
caller waits, so a call that comes when the service is back goes through,
however long the outage was: the next attempt is made while it waits. A longer
`max_backoff` spares the service attempts and refuses such calls for a while.
The time is then drawn from
`[nominal / 2, nominal]`, so that the workers of a cluster, which all lost the
service at the same instant, do not come back in the same one.

---

## Settings

The author of a resource sets them with the rest of its resilience:

```rust
fn resilience() -> ResiliencePolicy {
    ResiliencePolicy::new().recovery_gate(RecoveryGateConfig {
        failures: NonZeroU32::new(10).unwrap(),
        ..RecoveryGateConfig::DEFAULT
    })
}
```

| Field | Default |
|---|---|
| `failures` | 5 |
| `base_backoff` | 1 s |
| `max_backoff` | 10 s |

`ResiliencePolicy::without_recovery_gate()` turns it off. That is right for a
resource that reaches many services, such as an HTTP client without a base
address: the silence of one says nothing about the next.

A gate belongs to one row in one worker process. A host that registers several
rows of one backend can let them share one, so that all stop together: build an
`Arc<RecoveryGate>` and pass a clone in each `RegistrationSpec::recovery_gate`.
It then replaces the row's own. `RecoveryGateChanged` carries the key of the row
registered first, `RetryAttempt` that of the row that makes the attempt.

`Manager::reload_config` opens the gate: the new configuration may name another
address. A host can do the same with `gate.reset()`, and close a gate with
`gate.try_begin()` and `ticket.fail_transient(…)` when it learns of an outage
elsewhere.

---

## Seeing it

- `ResourceHealthSnapshot::gate_state` and `ManagedResourceView::gate_state()`.
- The status of a stored resource: `failed`, with the reason `temporary` and the
  text "the service did not answer the last calls…", until an answer comes.
- `RecoveryGateChanged` for each state, `RetryAttempt` for each attempt.
- `nebula_resource_circuit_breaker_opened_total` and
  `nebula_resource_circuit_breaker_closed_total`: their difference is the number
  of rows that hold calls back now.
- One WARN when a row stops, one INFO when it goes on.

The gate closes and opens by calls alone. A row nobody calls keeps its last
state, so a `failed` status may be older than the outage.

---

## Background health probes

`nebula-resource` does **not** ship a built-in background health-probe type.
The framework maintenance reaper already probes idle pool entries via
`Provider::check` (see `topology-reference.md`'s "Background health probes"
section for the `CheckCost`-driven cadence); for anything beyond that, drive
`Provider::check()` from an application-owned `tokio::spawn` loop. The
manager does not publish the outcome of a probe: an instance that fails one is
evicted (`MaintenanceEvicted`). While the gate is closed the reaper builds no
connections to keep `min_size`.

---

## See also

- [`pooling.md`](pooling.md) — the pool topology this most commonly guards.
- [`events.md`](events.md) — `RecoveryGateChanged` and the acquire events.
- The crate-root "Tuning" rustdoc section — the config-knob table incl. `RecoveryGateConfig`.
