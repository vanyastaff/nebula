# Events

Lifecycle event system for observability and diagnostics.

---

## Overview

The `Manager` emits `ResourceEvent`s on every significant lifecycle
transition. Events are published through a `nebula_eventbus::EventBus<ResourceEvent>`
— see `Manager::subscribe_events()` for the subscriber type.

Subscribe with `Manager::subscribe_events()`:

```rust,ignore
use nebula_resource::Subscriber;

let mut rx: Subscriber<ResourceEvent> = manager.subscribe_events();
tokio::spawn(async move {
    while let Some(event) = rx.recv().await {
        tracing::info!(?event, "resource lifecycle event");
    }
});
```

Lag handling is automatic: when a subscriber falls behind, the
`EventBus` skips to the latest event internally — subscribers never
need to handle a lag error explicitly.

---

## Event Catalog

`#[non_exhaustive]` variants; new variants may be added in minor
releases without a major bump. Every variant carries a `ResourceKey` — this
crate reports strictly per-resource (the per-slot rotation fan-out lives **in
this crate**, co-located with `Manager` and relocated from `nebula-engine` per
ADR-0092; it reports per-resource, so there is no aggregate `CredentialRefreshed` /
`CredentialRevoked` event and no `CredentialId` in any payload).

### Generic lifecycle variants

| Variant | Emitted when | Key fields |
|---------|-------------|------------|
| `Registered` | A resource is registered | `key` |
| `Removed` | A row is unpublished from the registry; physical teardown may still be running | `key` |
| `AcquireSuccess` | A handle is acquired | `key`, `duration: Duration` |
| `AcquireFailed` | A checkout fails: no free lease, `create` or `prepare` failed, a topology hook panicked or timed out, or the row stopped serving meanwhile (credential suspension, revoke, removal, shutdown); `kind` tells which. An acquire that found its row but was refused before the checkout (suspension, phase, recovery gate, rate limit) only counts in `nebula_resource_acquire_error_total`. One refused at the lookup (not registered, manager already shutting down, row already revoked) counts nowhere; `acquire_any` finds a revoked row and counts its refusal. A `ResourceHandle` unit refused before its checkout counts as a call attempt with outcome `refused` | `key`, `kind: ErrorKind`, `error: String` |
| `Released` | Queue-owned cleanup for a released handle completes; rejected or abandoned cleanup emits no success event | `key`, `held: Duration`, `tainted: bool` |
| `HealthChanged` | A shutdown gave up on its drain (`DrainTimeoutPolicy::Abort`) and marked the row failed. Always `healthy: false`; it is not a feed of backend health | `key`, `healthy: bool` |
| `ConfigReloaded` | Config is hot-reloaded | `key` |
| `RetryAttempt` | An acquire or a `ResourceHandle` attempt goes ahead to try a service that did not answer the last calls. `backoff` is how long the recovery gate stays closed if it fails too, `error` the previous failure | `key`, `attempt: u32`, `backoff: Duration`, `error: String` |
| `BackpressureDetected` | An acquire found no free lease or its hooks did not finish within its deadline, or a `ResourceHandle` unit waited for a lease until its deadline | `key` |
| `RecoveryGateChanged` | A recovery gate transitioned. A gate shared by several resources reports under the key registered first | `key`, `state: String` |
| `MaintenanceEvicted` | A background pool-maintenance sweep evicted idle-timed-out, max-lifetime-exceeded, stale-fingerprint, or revoked idle instances, or ones that failed the background health check. Emitted only when at least one instance was evicted | `key`, `evicted: usize` |
| `HoldDeadlineExceeded` | A lease was still held past `Provider::max_hold_duration` (leak/hang detection, warn-only) | `key`, `held: Duration`, `deadline: Duration`, `execution_id: Option<ExecutionId>`, `workflow_id: Option<WorkflowId>`, `span_id: Option<SpanId>` |
| `ResourceTeardownFailed` | A manager-owned row retirement stage fails after replacement, removal, shutdown, or manager drop | `key`, `origin: RetirementOrigin`, `stage: RetirementFailureStage`, `kind: ErrorKind`, `message: SecretFreeMessage` |

### Slot-rotation variants

Emitted per `(resource, slot)` by the resource-layer rotation fan-out
(`credential_fanout`, relocated from `nebula-engine` to this crate per ADR-0092)
through the `Manager::{refresh_slot, revoke_slot}` port, after the rotated guard
has been swapped into the slot and the resource's `on_credential_refresh` /
`on_credential_revoke` hook invoked. Failure events expose a typed
classification plus a fixed framework-selected message; provider error text
never enters an event payload.

| Variant | Emitted when | Key fields |
|---------|-------------|------------|
| `SlotRefreshed` | A `#[credential]` slot was refreshed (hook returned `Ok`) | `key`, `slot: String` |
| `SlotRevoked` | A slot's credential was revoked (hook returned `Ok`) | `key`, `slot: String` |
| `SlotRefreshFailed` | The per-resource refresh hook failed or timed out | `key`, `slot: String`, `kind: ErrorKind`, `message: SecretFreeMessage` |
| `SlotRevokeFailed` | The per-resource revoke hook failed | `key`, `slot: String`, `kind: ErrorKind`, `message: SecretFreeMessage` |
| `RetiredCleanupFailed` | Framework-owned retained-generation cleanup failed after the slot hook settled | `key`, `slot: String`, `kind: ErrorKind` |

`ResourceTeardownFailed.message` is selected from fixed framework strings;
provider error text is never copied into the event. A
`RetirementFailureStage::LeaseAccounting` event means ownership accounting
failed closed: the affected owner stays fenced because destroying it could
invalidate a live lease, and process restart is required. Healthy sibling
owners are still transferred to teardown before that failure is reported.
`RetirementOrigin::ManagerDrop` is an explicit abandonment signal: `Drop`
cannot await provider cleanup, so applications that require a teardown
checkpoint must call `Manager::graceful_shutdown` before releasing the manager.

A failed revocation is signalled by `SlotRevokeFailed` alone; the row stays
tainted and refuses acquires until it is replaced.

---

## Reading the resource key

Every variant carries a `key: ResourceKey` — including the four
slot-rotation variants. The convenience accessor therefore always returns
`Some`:

```rust,ignore
fn key(&self) -> Option<&ResourceKey>
```

(It is `Option`-typed for forward compatibility with any future
non-resource-scoped variant, but every variant shipped today returns
`Some(&key)`.)

---

## Usage Patterns

### Metrics collection

```rust,ignore
while let Some(event) = rx.recv().await {
    match &event {
        ResourceEvent::AcquireSuccess { duration, .. } => {
            histogram.record(duration.as_millis() as f64);
        }
        ResourceEvent::AcquireFailed { error, .. } => {
            counter.increment(1);
            tracing::warn!(%error, "acquire failed");
        }
        ResourceEvent::RetryAttempt { attempt, backoff, .. } => {
            tracing::info!(attempt, ?backoff, "retrying acquire");
        }
        _ => {}
    }
}
```

### Slow consumers

The `EventBus` handles buffer overflow internally: when a subscriber
falls behind, the bus skips to the latest event automatically.
Subscribers do **not** need to handle `RecvError::Lagged` explicitly —
the lag recovery is transparent.

```rust,ignore
// Simple consumption loop — no lag error handling needed.
while let Some(event) = rx.recv().await {
    handle(event);
}
```

There is no back-pressure or retry mechanism inside the Manager; the
EventBus drops oldest events on overflow and advances slow subscribers
to the latest position.

### Auditing slot rotation

```rust,ignore
match &event {
    ResourceEvent::SlotRefreshed { key, slot }
    | ResourceEvent::SlotRevoked { key, slot } => {
        rotation_counter.increment(1);
        tracing::info!(%key, %slot, "credential slot rotated");
    }
    ResourceEvent::SlotRefreshFailed { key, slot, kind, message }
    | ResourceEvent::SlotRevokeFailed { key, slot, kind, message } => {
        tracing::warn!(%key, %slot, ?kind, %message, "slot rotation hook failed");
    }
    _ => {}
}
```

For a fleet-wide rotation roll-up, aggregate these per-resource events on
the consumer side, or read the engine's rotation telemetry — this crate
deliberately emits one event per `(resource, slot)` and no cycle-level
aggregate.

---

## Differences from v1

- **Uses `nebula_eventbus::EventBus`** — events are published through the
  shared EventBus crate; `Manager::subscribe_events()` returns a
  `Subscriber<ResourceEvent>` (re-exported from `nebula_resource`).
- **No `HookRegistry`** — pre/post hooks were removed. Use events for observation.
- **No filtered subscriptions** — filter in your consumer logic.
- **Automatic lag handling** — the EventBus drops oldest on overflow and
  skips slow subscribers to the latest event; no explicit `RecvError::Lagged`
  handling required.
