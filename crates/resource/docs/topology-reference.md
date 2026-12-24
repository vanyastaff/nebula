# Topology Reference for Resource Authors

> **Audience:** authors writing a new `Provider` impl. Maps each built-in
> topology (`Pooled`, `Resident`, `Bounded`) to a minimal Rust skeleton, the
> hook trait you implement, when to pick it, and the friction points.
>
> See [`README.md`](README.md) for the full library overview, and the
> root `examples/` workspace member for runnable end-to-end demonstrations of
> each pattern.

A resource declares its lease behaviour with a `type Topology` associated type
on its `Provider` impl. The **framework** owns the acquire loop and the
credential-revoke fence; a topology supplies only thin, R-aware hooks (it cannot
touch the idle store or the fence — see
[`topology/contract.rs`](../src/topology/contract.rs)). The three built-ins:

---

## Decision matrix

| Topology                    | Instance model                                              | Use when…                                                                      | Don't use for…                                          |
|-----------------------------|------------------------------------------------------------|--------------------------------------------------------------------------------|---------------------------------------------------------|
| **[Pool](#pool)**           | N interchangeable instances, checkout / recycle / destroy  | N stateful instances, expensive to create, reused (DB connections).            | A single shared client (use Resident).                  |
| **[Resident](#resident)**   | One retained instance, shared through owning lease entries | One instance shared widely without requiring `Instance: Clone`.                | Per-caller mutable state (use Pool).                    |
| **[Bounded](#bounded)**     | Concurrency-capped, **no** warm idle pool                  | Cap concurrent leases without pooling: license seats, serial-exclusive device. | N reusable warm instances (use Pool).                   |

`type Topology` is static per resource type; only its *config* (sizes, cap) is a
runtime value. The author constructs the concrete topology and hands it to
`Manager::register` in a `RegistrationSpec`.

---

## Pool

**N interchangeable instances managed by a checkout / recycle / destroy lifecycle.**

`max_size` bounds the row identity, not one registration: a replacement of the
same identity (a new stored version, a second registration) takes over the
budget, so leases the displaced registration still holds keep counting until
their instances are destroyed. A smaller `max_size` on replacement converges as
those leases return.

### Trait set

```rust,ignore
use nebula_resource::{
    Component, Metadata, Provider, ResourceContext, TeardownCx,
    error::Error, kind, resource::ResourceConfig,
    topology::{Pooled, PoolProvider, BrokenCheck, InstanceMetrics, RecycleDecision},
};

impl Component for Postgres {
    type Kind = kind::Resource;
    type Config = PostgresConfig;

    const KEY: &'static str = "demo.postgres";

    fn metadata() -> Metadata { Metadata::new(nebula_resource::metadata_name!("Postgres"), "") }
}

#[async_trait::async_trait]
impl Provider for Postgres {
    type Instance = PgConnection;
    type Topology = Pooled<Self>;          // ← static topology choice

    async fn create(&self, config: &Self::Config, ctx: &ResourceContext)
        -> Result<Self::Instance, Error> { /* … */ }

    async fn destroy(&self, instance: Self::Instance, cx: TeardownCx)
        -> Result<(), Error> { /* flush/close before drop; cx.deadline bounds it */ }
}

impl PoolProvider for Postgres {
    fn is_broken(&self, instance: &Self::Instance) -> BrokenCheck { /* sync, O(1) */ }

    async fn recycle(&self, instance: &Self::Instance, metrics: &InstanceMetrics)
        -> Result<RecycleDecision, Error> { /* wipe per-lease state → Keep / Drop */ }

    // Optional: `prepare(&self, instance, ctx)` for per-checkout session setup.
}
```

### Registration

```rust,ignore
manager.register(RegistrationSpec {
    resource: Postgres,
    config: pg_config.clone(),
    scope: ScopeLevel::Global,
    slot_identity: SlotIdentity::Unbound,
    topology: Pooled::new(PoolConfig { max_size: 8, ..Default::default() }, pg_config.fingerprint()),
    recovery_gate: None,
    rate_limit: None,
})?;
```

### Lifecycle

`create` (lazy on first acquire, eager via warmup) → optional `prepare` (per
checkout) → caller holds `ResourceGuard` → on drop: tainted? destroy. healthy? →
`recycle` returns `Keep` (return to the framework idle store, under the revoke
fence) / `Drop` (destroy).

### Friction points

- **Sync `is_broken`.** Read atomic flags only — no I/O, no async. For a network
  check, do it in `recycle` (async).
- **`fingerprint()` semantics.** Fingerprint only fields that make existing
  instances stale (`application_name`, `statement_timeout`) — not `max_size`.
  Build it with `ConfigFingerprint` (or derive `ResourceConfig`), never
  `std::hash::Hash`/`DefaultHasher`: the effect journal records it, so it must
  be identical in every build.
- **Credentialed pools discard by default.** If the resource declares credential
  slots, the default `recycle` **discards** rather than re-pools a dirty
  connection (cross-lease state bleed prevention, ADR-0093). Override `recycle`
  to wipe per-lease state and return `Keep` to actually pool.

### Runnable example

[`examples/examples/resource_postgres_pool.rs`](../../../examples/examples/resource_postgres_pool.rs)

---

## Resident

**One retained master at a time, shared through owning lease entries.** A
reload or recreate builds a successor; the displaced master lives until its
last lease is released, and at most four masters are alive at once.

### Trait set

```rust,ignore
use nebula_resource::topology::{Resident, ResidentProvider};

impl Component for GoogleSheets {
    type Kind = kind::Resource;
    type Config = GoogleSheetsConfig;

    const KEY: &'static str = "demo.google.sheets";

    fn metadata() -> Metadata { Metadata::new(nebula_resource::metadata_name!("GoogleSheets"), "") }
}

#[async_trait::async_trait]
impl Provider for GoogleSheets {
    type Instance = GoogleSheetsClient;    // no universal Clone bound
    type Topology = Resident<Self>;

    async fn create(&self, config: &Self::Config, ctx: &ResourceContext)
        -> Result<Self::Instance, Error> { /* … */ }

    async fn destroy(&self, instance: Self::Instance, cx: TeardownCx)
        -> Result<(), Error> { Ok(()) }
}

impl ResidentProvider for GoogleSheets {
    fn is_alive_sync(&self, _instance: &Self::Instance) -> bool { true }
}
```

### Registration

```rust,ignore
manager.register(RegistrationSpec {
    resource: GoogleSheets::new(cred),
    config: GoogleSheetsConfig { application: "nebula-demo".into() },
    scope: ScopeLevel::Global,
    slot_identity: SlotIdentity::Unbound,
    topology: Resident::new(ResidentConfig::default()),
    recovery_gate: None,
    rate_limit: None,
})?;
```

### Cross-workflow dedupe

The Manager dedupes by `(key_of::<R>(), ScopeLevel, SlotIdentity)`. 10 concurrent
acquires at the same scope and credential identity produce **one**
`Provider::create`; every lease points at the current retained master through a
topology-owned entry. See
[`examples/examples/resource_telegram_multi_workflow.rs`](../../../examples/examples/resource_telegram_multi_workflow.rs).

### Friction points

- **Retained ownership is framework-visible, guards are not.** Resident publishes
  its master in the non-cloneable retained store and keeps only an opaque
  retained identity; terminal cleanup accounts for roots published into the
  store. Each guard owns an `Arc` alias of the master, so a master displaced by
  a reload or recreate lives outside the store until its last guard drops.
  Resident counts those (`ResourceHealthSnapshot::live_instances`) and builds
  no successor past four: a live master keeps serving its old config, a dead
  one answers `Backpressure`. Trusted custom
  topologies must not clone or forget untracked strong aliases outside it;
  doing so violates the lifecycle contract and escapes this accounting.
- **Shutdown retires roots while leases remain live.** Retained and idle parents
  may own child guards from the same manager; releasing their roots during drain
  lets those dependencies settle without author-managed shutdown ordering.
  `Topology::quiesce` stops policy background work only and must not invalidate or
  await issued guards. `into_owned_instance` yields the final owner for
  `Provider::destroy`; other consumers remain usable until they release.
- **Revoke teardown runs through the credential hook.** The master handle is
  never in the framework idle store, so the store revoke-fence cannot reach it;
  Resident handles its own revoke via `dispatch_credential_hook`
  (`handles_own_revoke() == true`).
- **Token caching inside `Instance`.** Some integrations trade their credential
  for a token of their own and cache it in the handle. Reactive: detect a 401
  and trade again inline. A token that came from a `#[credential]` slot is not
  theirs to renew: return `OperationError::credential_refused`. Proactive: keep the
  expiry in the instance, answer `false` from `is_alive_sync` shortly before it,
  and set `recreate_on_failure: true`; the next acquire builds a successor.
- **A backend failure is shared.** When `create` fails with a transient or
  exhausted error, the acquires that waited for it get that error instead of
  each asking the same backend again. Any other error may be about one caller,
  so the next one asks for itself. An acquire that arrives later always does.

### Runnable examples

- [`examples/examples/resource_resident_http.rs`](../../../examples/examples/resource_resident_http.rs) — OAuth refresh
- [`examples/examples/resource_telegram_multi_workflow.rs`](../../../examples/examples/resource_telegram_multi_workflow.rs) — cross-workflow dedupe

---

## Bounded

**A runtime concurrency cap over a resource that does *not* keep a warm idle pool.**

Fills the gap Pool and Resident leave open: limit how many leases are live at
once, without an idle pool of interchangeable instances. Three modes, chosen by
a runtime value (not a const generic):

| Mode | Cap | Instance lifecycle | Use case |
|------|-----|--------------------|----------|
| `Bounded::capped(n)` | `Semaphore(n)` | fresh per lease, destroyed on release | license seats, connection cap |
| `Bounded::exclusive()` | `Semaphore(1)` | **one** instance reused, reset on release | serial device / single session |
| `Bounded::unbounded()` | none | fresh per lease, destroyed on release | no cap, no reuse |

### Trait set

```rust,ignore
use nebula_resource::topology::{Bounded, BoundedProvider};

impl Component for SerialPort {
    type Kind = kind::Resource;
    type Config = SerialCfg;

    const KEY: &'static str = "demo.serial";

    fn metadata() -> Metadata { Metadata::new(nebula_resource::metadata_name!("SerialPort"), "") }
}

#[async_trait::async_trait]
impl Provider for SerialPort {
    type Instance = PortHandle;
    type Topology = Bounded<Self>;

    async fn create(&self, config: &Self::Config, ctx: &ResourceContext)
        -> Result<Self::Instance, Error> { /* open the port */ }

    async fn destroy(&self, instance: Self::Instance, cx: TeardownCx)
        -> Result<(), Error> { /* close */ }
}

// Only Exclusive reuses its instance and therefore resets; Capped / Unbounded
// destroy on release and use the default no-op reset.
impl BoundedProvider for SerialPort {
    async fn reset(&self, instance: &mut Self::Instance) -> Result<(), Error> {
        /* clear per-lease state before the next acquirer */ Ok(())
    }
}
```

### Registration

```rust,ignore
manager.register(RegistrationSpec {
    resource: SerialPort,
    config: SerialCfg::default(),
    scope: ScopeLevel::Global,
    slot_identity: SlotIdentity::Unbound,
    topology: Bounded::exclusive(),      // or Bounded::capped(seats)? / Bounded::unbounded()
    recovery_gate: None,
    rate_limit: None,
})?;
```

### Friction points

- **`capped(0)` is rejected** at construction with a typed `Error` — a zero cap
  can never admit. `Bounded::capped(n)` returns `Result`; use `?`.
- **A failed `Exclusive` reset destroys the instance** instead of reissuing a
  half-reset one (the S4 invariant) and surfaces the error to an awaited
  `release()`; a fresh instance is built on the next acquire. The single permit
  is held until the reset resolves, so no acquirer observes the in-between state.
- **Bounded is not a pool.** `Capped` / `Unbounded` pay a full `create` per
  lease (no idle reuse). If you want a cap *and* warm reuse, use Pool with
  `max_size = n`.
- **`set_cap(n)`** resizes a `Capped` topology before it is registered (grow
  immediately; shrink as in-flight leases return). A registered row is resized
  by registering a replacement with the same identity: it takes over the
  budget, and leases of the displaced row still count against the new cap. An
  `Unbounded` row counts no leases, so a cap registered over it starts empty.
- **`Exclusive` never overlaps two instances.** After a config reload or a
  replacement the next instance is created only once `destroy` of the previous
  one ended. An acquire waits for an instance that is closing after it was
  idle, up to its deadline. While a released lease is still being closed its
  seat is taken: an acquire is refused `Backpressure`, and a `ResourceHandle`
  unit queues. A row that was removed and registered again does not wait for
  the instance of the removed one. A custom topology gets the same by returning
  `true` from `Topology::single_instance`.

---

## Background health probes (`CheckCost`)

The framework maintenance reaper health-probes idle Pool instances via
`Provider::check`, spaced by `Provider::check_cost()`:

- `CheckCost::Cheap` (default) — probed every maintenance sweep (an in-process
  liveness flag).
- `CheckCost::Moderate` / `CheckCost::Expensive` — probed less often (every 4th /
  16th sweep) so a network-round-trip check does not hammer an idle pool.

A slot whose `check` fails is evicted and destroyed; the next acquire rebuilds a
fresh one. Override `check_cost()` to match the real cost of your `check`.

---

## Cross-cutting checklist for a new Provider impl

Before sending the PR, verify:

- [ ] **`fingerprint`** covers only fields that make existing instances stale,
      through `ConfigFingerprint` (stable across builds), not `DefaultHasher`.
- [ ] **`is_broken` / `is_alive_sync`** are sync, O(1), no I/O.
- [ ] **`check_cost`** reflects the real cost of `check` (default `Cheap`).
- [ ] **`destroy`** consumes the `Instance` and honours `cx.deadline`; the
      sync `Drop` of the `Instance` must release OS resources without `await`.
      If `create` spawns tasks, wrap their `JoinHandle` in an abort-on-drop.
- [ ] **Cancel-safety:** if `create` does anything observable before returning,
      ensure that path is idempotent or cleaned up on cancel.
- [ ] **Errors** classify via `nebula_resource::ClassifyError` (transient /
      permanent / exhausted / backpressure) — action authors retry on this.
- [ ] **Credential slots** are declared as `#[credential(key = "...")]` fields.

---

## See also

- [`README.md`](README.md) — library overview, public API surface
- [`pooling.md`](pooling.md) — Pool topology deep-dive (warmup, metrics, stats)
- [`recovery.md`](recovery.md) — recovery gating and resilience composition
- [`credential-rotation.md`](credential-rotation.md) — the rotate → slot swap → refresh/taint/revoke sequence
- [`events.md`](events.md) — lifecycle event streaming
- [`api-reference.md`](api-reference.md) — full surface API listing
