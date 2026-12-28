---
name: nebula-resource
role: Bulkhead Pool (Release It! ch "Stability Patterns — Bulkhead"; resource lifecycle acquire / health / release)
status: frontier
last-reviewed: 2026-12-23
canon-invariants: [L2-11.4, L2-13.3]
related: [nebula-core, nebula-schema, nebula-error, nebula-resilience, nebula-credential, nebula-action]
---

# nebula-resource

## Purpose

`nebula-resource` lets many workflow runs share one connection to an outside system — a database pool, an HTTP client, a serial port — without any of them owning it.

An action cannot do that by itself. It lives for one node of one run, so a client it opens is opened again by the next run, its connection limit counts only itself, and nobody closes it when the run dies. The crate moves four duties from the action to the engine:

1. **Share.** One registered row holds one pool or client, whatever number of runs use it. Creating, checking, replacing and closing the instances is the row's work.
2. **Limit.** A row admits a fixed number of leases and requests per second. What is over the limit waits its turn or is refused with a typed error, and the time a dead backend costs is paid by its own row.
3. **Keep credentials current.** A refreshed secret goes into the running row without closing it: work in progress goes on, and an instance that still uses the old secret is brought up to date or replaced before anyone gets it. A revoked one stops new acquires before the revoke call returns.
4. **Account for every call.** Each call knows whether it was sent. An interrupted write is reported as unknown instead of being repeated.

The crate defines how a resource lives, not which resources exist. A provider crate implements `Provider` for its client; an operator stores a row with its config and credentials; the workflow puts that row into a slot of an action; the engine activates it for an execution and hands it to the slot. Two kinds ship with the workspace: `http.api` of [`nebula-plugin-http`](../plugin-http/README.md), any HTTP API with its credential, and `postgres.database` of [`nebula-plugin-postgres`](../plugin-postgres/README.md), a database with its connections. Another kind needs a plugin that is linked into the binaries (`apps/deployment`), or a host that embeds the engine and registers its own factories. Lease caps hold per process: two workers with a pool of ten open up to twenty connections. Rate limits hold across workers when the host gives the manager a shared limit store, and per process otherwise.

Actions receive a `ResourceHandle<R>` and submit units on it; each attempt checks out a healthy instance and releases it, and the engine journals the unit's effects. A `ResourceGuard` that derefs to `R::Instance` and releases on drop is the host-side lease (manager, engine, tests) — never an action route.

## Role

**Bulkhead Pool** (Release It! ch "Stability Patterns — Bulkhead"). Isolates resource exhaustion per row, so one depleted pool cannot cascade to unrelated paths. Three built-in topologies provide common policies: `Pooled` (N interchangeable stateful instances), `Resident` (one retained master shared through owning Arc entries), and `Bounded` (a runtime concurrency cap with no warm idle pool — capped / exclusive / unbounded). The `Provider` trait declares three associated types (`Config`, `Instance`, `Topology`) and lifecycle methods; per-topology hook traits (`PoolProvider` / `ResidentProvider` / `BoundedProvider`) add recycle / liveness / reset decisions. The framework owns the acquire loop and the credential-revoke fence; a custom `Topology<R>` impl can register through the same `Manager`. Long-running workers (`Daemon`) and pull-based subscriptions (`EventSource`) live in `nebula_engine::daemon` — canon §3.5 reserves "Resource" for pool/SDK clients.

## Public API (v4 — slot-binding pattern, 2026-04-29)

The v4 surface — singular `type Credential` is dropped in favor of typed credential **slot fields** declared via `#[credential(key = "…")]` field attributes on the resource struct. Each slot field is a lock-free `SlotCell<CredentialGuard<C>>` the framework populates and rotates through `&self`; the derive emits a `<field>_slot()` read accessor. Multi-credential resources are now natural; per-slot rotation lands via `Provider::on_credential_refresh(&self, slot_name, instance)` with a companion `Provider::on_credential_revoke(&self, slot_name, instance)`.

### `Provider` trait — a `Component` with an instance and a topology

A resource is a `nebula_component::Component` of kind `kind::Resource`: the
`Component` impl carries the key, the `Config` type and the catalog metadata,
and `Provider` adds only what a resource does. `Instance`, `Topology` and
`create()` are required; every other method has a default.

```rust
// From nebula-component, re-exported here:
pub trait Component: Sized + Send + Sync + 'static {
    type Kind: ComponentKind;          // kind::Resource for a resource
    type Config: HasSchema + DeserializeOwned + Send + Sync + 'static;
    const KEY: &'static str;
    /// Schema-free author intent. The factory derives and binds `Config`'s
    /// canonical schema exactly once.
    fn metadata() -> Metadata;
}

pub trait Provider:
    Component<Kind = kind::Resource, Config: ResourceConfig> + HasCredentialSlots
{
    type Instance: Send + Sync + 'static;
    // Pooled<Self> | Resident<Self> | Bounded<Self> | custom Topology<R>
    type Topology: Topology<Self>;

    /// Slot cells are populated on `&self` BEFORE create runs; read the
    /// resolved guard via the derive-emitted `<field>_slot()` accessor.
    /// All lifecycle methods return the crate's typed `Error` — author
    /// error enums convert in via `#[derive(ClassifyError)]` + `?`.
    async fn create(&self, config: &Self::Config, ctx: &ResourceContext)
        -> Result<Self::Instance, Error>;

    /// Per-slot refresh: the framework has put the new guard into the slot,
    /// and asks whether this live `Instance` works with it. `Applied`: yes,
    /// it keeps serving. `Replace` (the default): no, it is not handed out
    /// again and the next acquire builds another one. `&self` — re-auth acts
    /// on `instance`'s interior mutability.
    async fn on_credential_refresh(&self, slot_name: &str, instance: &Self::Instance)
        -> Result<CredentialRefresh, Error> { Ok(CredentialRefresh::Replace) }

    /// Per-slot revocation: post-invocation the resource emits no further
    /// authenticated traffic on the revoked credential. Default no-op.
    async fn on_credential_revoke(&self, slot_name: &str, instance: &Self::Instance)
        -> Result<(), Error> { Ok(()) }

    /// Health probe. Default `Ok(())`; `check_cost` sets the maintenance
    /// reaper's probe cadence (`Cheap` / `Moderate` / `Expensive`).
    async fn check(&self, instance: &Self::Instance) -> Result<(), Error> { Ok(()) }
    fn check_cost(&self) -> CheckCost { CheckCost::Cheap }

    /// Single consuming terminal hook: flush, stop, close, and join here.
    /// The default only drops `instance`; async cleanup requires an override.
    async fn destroy(&self, instance: Self::Instance, cx: TeardownCx)
        -> Result<(), Error> { Ok(()) }

    /// Wall-clock budget `TeardownCx` turns into `cx.deadline`.
    fn teardown_budget(&self) -> Duration { Duration::from_secs(30) }

    /// `None` disables the hold-deadline leak watchdog (diagnostic only —
    /// it never force-releases a lease).
    fn max_hold_duration() -> Option<Duration> { None }
}
```

The message of an `Error` is for logs: it may quote the provider or the config,
so whoever runs the workflow never sees it. `Error::with_detail("the server
requires TLS")` adds a static text for them. It is shown on the record of the
node that failed, and in the answer of the API when `ResourceConfig::validate`
refuses a config. An `OperationError` has only that kind of text.

`HasSchema::schema()` and `schema_of::<T>()` admit definitions through
`Result<ValidSchema, ValidationReport>`. `ResourceFactory::definition()` performs
the only resource admission, caches the resulting immutable
`ResourceDefinition`, and returns it by reference. The author's `Metadata`
carries neither a key nor a schema: the factory stamps `Component::KEY` and derives the schema from
`Config`, so an admitted definition cannot name another resource. Schema and
catalog failures propagate as `ResourceAdmissionError`; registry insertion fails
before mutation. Catalog enumeration must not drop a failing entry.
`ResourceFactory::loaders()` returns the loaders of the options that the `Config`
form offers; topology settings cannot name an option source. A source that works
with a credential needs exactly one credential slot of that type.
`ResourceFactory` is sealed: plugins can store and invoke the erased contract but
cannot implement it. They must use a typed `KindActivator`; derive-emitted
`<Name>Factory` wrappers yield that crate-issued capability through
`into_contribution()`. The metadata, `TypeId`, validation, and registration projections
therefore share one concrete `Provider` type instead of being caller attestations.
Metadata names are checked
`MetadataName` values (`metadata_name!("HTTP client")` for static definitions),
and invariant-bearing base fields are read through accessors.
`Component::KEY` is the one declaration of a resource's identity; `key_of::<R>()`
is its typed `ResourceKey`, and
an invalid literal fails the build. `Component::metadata` is required and returns
`Metadata::new(metadata_name!("Display name"), description)` or the checked
`try_new(name, description)`; names are never inferred from keys. Typed
icons use `with_icon`, `with_inline_icon`, or `with_url_icon`; there is no
separate `icon_url` field. Typed categories and links use `with_categories` and
`add_link`; the documentation URL convenience authors the Overview link. Tags
are trimmed, sorted, and deduplicated. Lifecycle uses the shared
`mark_experimental`, `mark_beta`, `mark_stable`, and `with_deprecation` methods.

`ResourceFactory::validate` treats JSON strictly as data, consumes validation
against the admitted schema and `resolve_data()`, then decodes the resulting
`ResolvedValues`. `ResourceFactory::register` accepts a `ResourceConfigInput`
that makes ingress explicit: `data` normalizes persisted or transport JSON and
completes it without executing template-looking strings or `$expr`-shaped
objects, while `authored` accepts a typed `AuthoredValue` whose deliberate
expression nodes are admitted against that same cached schema and evaluated.
Normalization is retained exactly once; expression results never become new
programs. Both paths reject undeclared fields and protected secret leaves,
including nested results. Secrets must enter through credential slots, not
resource config.

Topology capacity is configured separately from the resource config.
`RegisterRequest::topology` carries operator settings as JSON
(`topology::PoolSettings`, `ResidentSettings`, `BoundedSettings`). The format is
flat so it maps to a form: every field is optional (Bounded's `mode` is
required), modes are string selects, durations are `_ms` integers, unknown
fields are rejected, and a mode-specific field (`warmup_interval_ms`,
`max_concurrent`) is rejected when its mode does not use it. Values reach the
topology only through its fallible constructor.

`KindActivator::configurable(|| R::default())` (what the derive emits) builds
the topology from those settings and publishes their schema through
`ResourceFactory::topology_schema` / `ResourceActivatorRegistry::topology_schema`.
A settings-free topology uses `KindActivator::new(res, topology::fixed(|| …))`;
`fixed` rejects settings instead of ignoring them.
`ResourceActivatorRegistry::validate_topology` dry-runs settings without
registering.

```json
{ "max_size": 20, "min_size": 2, "create_timeout_ms": 5000,
  "strategy": "fifo", "warmup": "staggered", "warmup_interval_ms": 250 }
```

```json
{ "mode": "capped", "max_concurrent": 4 }
```

Rate limits are declared by the resource author: `Provider::resilience()`
returns a `rate_limit::ResiliencePolicy` (the provider's `Rate`, where the quota
is counted — `LimitScope::Cluster` by default — how long one `Retry-After` may
block it, and what a stored row may `Override`: tighten only by default). A row
may override the rate within those bounds — `RegistrationSpec::rate_limit`
(`RowLimit`) or `RegisterRequest::resilience_override`, the stored row's
`ResilienceOverride` document (`{"rate": {"requests": 30, "period_ms": 1000,
"burst": 5}}`, checked up front with
`ResourceActivatorRegistry::validate_resilience_override`, whose messages name
the field and the rule, never the values) — and names the quota it draws on with a
`LimitKey`: rows with one key share one limit (the engine keys stored rows by
provider account; without a key a row is limited alone, in this process). The
limit is a GCRA from `nebula-resilience` behind a `LimitStore`: the manager's
in-memory store, or `ManagerConfig::with_shared_limit_store` for cluster-wide
limits.

Every row has a limiter. An acquire waits for it before it is counted as in
flight (so a queued caller never delays revoke or shutdown drains): it books
one permit, or, once a lease of the row became a managed call facade, only
honours pauses, because each provider attempt then books its own cost. Calls
inside a lease are paced through the facade (see "Managed call facade"
below): each provider call is one `OperationCx::call(cost, ..)`, and a call
that returns `OperationError::throttled(retry_after)` passes the provider's
"slow down" on; every caller of the quota then pauses for its `retry_after`
(`retry_after_from_header` reads seconds and HTTP dates), capped at the
policy's `max_penalty`, or backs off exponentially when none is given. Calls
that were in flight together are refused together, so their refusals are one
step of that backoff, not one for each. Only
the call's own classification counts, so a limit hit on another resource
inside the call never pauses this one, and a call that failed without an
answer (`unreachable`, `interrupted`) never resets a backoff in progress. A
resource that declares no rate pays nothing: its limiter paces nothing and
only honours pauses, kept in-process. (The `Limited` closure family that
wrapped a client is removed since 0.26.0; see "Rate-limit profiles".)

The same policy holds what happens when the service stops answering. After five
calls in a row without an answer the row's `RecoveryGate` closes: callers wait,
at most ten seconds, and one of them at a time tries the service again, after
one second at first and never more than ten apart. Past that wait a call is refused
as `Exhausted` with a `retry_after`, unsent. The first answer lets everybody
through. An error of the service itself is an answer, so one broken endpoint
does not stop the calls to the others: `OperationError::unreachable` and
`interrupted` count as silence, and `interrupted(..).answered()` does not.
`ResiliencePolicy::recovery_gate(RecoveryGateConfig { .. })` changes the
numbers, and `without_recovery_gate()` turns it off for a resource that reaches
many services. See [`recovery.md`](docs/recovery.md).

Limits per key — Telegram's one message per second per chat — are declared
with `ResiliencePolicy::keyed("chat_id", rate)` on top of the account rate, and
apply only to calls that name the key: an attempt at `Cost::keyed("chat_id",
chat_id)` (or `ResourceLimiter::ready_for`) waits for both that chat's slot and the
account's, and a call that returns `OperationError::throttled_key` pauses
that chat alone. The calls of one key wait in the order they came, and book
the account only when the key is about to be free: a busy or paused chat does
not hold back the account's other chats. Key values
are SHA-256-hashed under the row's limit key, so a chat id or an e-mail
address never reaches a store and tenants never share a key. A row may
override a declared dimension (`resilience_override.keyed`, `[{dimension,
rate}]`) under the same `Override` rule; it cannot add one. The in-process
store holds at most `DEFAULT_MAX_KEYS` keys: when full, new keys share one
stricter overflow limit (`MemoryLimitStore::overflowed` counts it) rather
than growing without bound; a shared store's rows live only while a key is
busy.

#### Rate-limit profiles

What a row's limit budgets depends on how the resource uses its limiter. The
row reports it as a `RateLimitProfile` (`as_str()` in parentheses):

| Profile | When | A permit is booked per | Calls inside a lease | Support |
|---|---|---|---|---|
| `PausesOnly` (`pauses_only`) | no rate declared or set, not served by the facade | nothing | not paced; a provider pause holds acquires | supported |
| `PerAcquire` (`per_acquire`) | a rate, not served by the facade | acquire | bounded interval: one permit per lease, however many calls it makes | supported |
| `PerAttempt` (`per_attempt`) | the managed call facade served the row (`Manager::handle` and its erased forms) | granted attempt, at its declared cost (`FREE` books nothing) | strict: each provider attempt books its cost; acquires only honour pauses | supported |

The profile is observed, not declared: it latches to `PerAttempt` the first
time the managed call facade serves the row and keeps it for the row's life.
In-process status carries it
— `ResourceHealthSnapshot::rate_limit_profile` and
`ManagedResourceView::rate_limit_profile()`; the cross-process resource status
does not yet. `RateLimitProfile` is a status fact, not authoring surface, so
the SDK does not re-export it.

#### Credential admission profiles

How a row admits new work against its bound credentials is chosen at
registration, latched per attempt when a strict row first serves a managed
call facade, and reported as a `CredentialAdmissionProfile`
(`as_str()` in parentheses), in `ResourceHealthSnapshot::credential_admission`
and `ManagedResourceView::credential_admission_profile()`:

| Profile | When | New work (acquire, create, managed attempt) | Support |
|---|---|---|---|
| `Unbound` (`unbound`) | the resource declares no credential slots | nothing is read | supported |
| `StrictPerAcquire` (`strict_per_acquire`) | the manager was built with `ManagerConfig::with_credential_observer` | reads every bound credential's availability first (join-next coalesced, ≤ 2 s); refused unless each is usable at the installed material | supported — the worker's profile |
| `StrictPerAttempt` (`strict_per_attempt`) | as `StrictPerAcquire`, and a lease of the row became a managed call facade | as `StrictPerAcquire`, and every provider attempt also reads after its quota wait and is refused unless each credential is usable at the material its unit pinned | supported |
| `InterimRowGate` (`interim_row_gate`) | no observer | admitted until activation, the fan-out or a caller suspends the row | **interim** — the default becomes strict before the API freeze |

The strict default is not flipped yet: a manager without an observer stays
`InterimRowGate` (with a one-time warning). The plan is to reject, at
composition time, a manager that has credential-bound rows and no observer
(MIGRATION P8, CONTRACT.md:142), before the API freeze (P10); until then
every first-party composition root (the worker) passes an observer.

**Availability coupling:** on a strict manager, credentialed egress is no more
available than the credential store. While the store or source cannot answer,
new credentialed work is refused as `CredentialUnavailable { reason:
CheckUnavailable }` (retry after 1 s) and nothing is suspended; work already
admitted continues. A strict manager refuses to register a resource whose
declared slot lacks the projection port. See "Strict per-acquire admission" in
[`credential-rotation.md`](docs/credential-rotation.md). Like
`RateLimitProfile`, the profile is not re-exported through the SDK.

A caller waits for its slot but never past its deadline: a slot after the
deadline fails fast with `Exhausted` + `retry_after` and consumes nothing; an
unreachable shared store fails closed as `Backpressure`. Denials never trip the
recovery gate. `ResourceEvent` publishes `RateLimitEngaged` / `Cleared` /
`Penalized` / `StoreUnavailable` / `StoreRecovered` on transitions only, never
per call.

Admitted `ResourceDefinition` has private fields, getters, and `Serialize` only.
Persisted catalog bytes deserialize as `RecordedResourceDefinition`; callers must
explicitly call `readmit_against` with a freshly admitted factory definition.
The catalog record nests shared fields under `base` with required
`metadata_wire_version: 2`. Flat/unversioned legacy records are rejected. Use
bounded `from_slice`/`from_reader` for raw input; direct generic serde validates
structure but does not bound parser allocation. Same-version category, link, or
typed-notice changes require fresh evidence. See
[catalog migration and limits](../../docs/INTEGRATION_MODEL.md#catalog-construction-and-wire-migration).

Root schemas follow the configuration's serde wire shape: `()` and derived unit
structs use scalar `null`, empty-braced records use `{}`, and primitives declare
their scalar kinds. Supplied objects are never converted to `null`. A custom
newtype configuration must expose the schema matching its serialized root.
`#[derive(ResourceConfig)]` supplies `HasSchema` only for unit and empty-braced
configs. Nonempty and tuple configs must declare `#[config(schema = external)]`
and provide a real schema, usually with `#[derive(Schema)]` for named fields.
The external option also permits an intentional custom override for empty configs.

A credential can have a list of hosts it may be sent to. Implement
`ResourceConfig::credential_hosts(&self, slot)` to say where a resource sends the
credential of a slot, or name a function in the derive:
`#[config(credential_hosts = my_hosts)]`. Give every host the credential itself
goes to, as the configuration has it. Without it the resource works as before with
credentials that have no list, and a credential with a list is refused. See "A
credential that may not be sent to the host" in
[`credential-rotation.md`](docs/credential-rotation.md).

The per-resource **credential epoch** (an order-sensitive fold over every
`#[credential]` slot's generation, used by the rotation reconcile) lives on a
separate `HasCredentialSlots` trait, emitted by `#[derive(Resource)]` —
never hand-maintained.

**`type Credential` was dropped.** There is no longer a singular credential associated type; resources declare credentials as slot fields. The opt-out alias `NoCredential` is no longer required — resources without credentials simply have no `#[credential]` fields.

### Slot-binding pattern — `#[derive(Resource)]` + hand-written `impl Provider`

The **two-derive pattern**: `#[derive(Resource)]` emits only the slot
plumbing; you supply a hand-written `impl Provider` with real `create` /
`check` / `destroy` bodies. No container `#[resource(...)]`
attribute is needed or accepted.

```rust
use nebula_credential::CredentialGuard;
use nebula_resource::{Provider, Resource, SlotCell};

#[derive(Resource)]
struct Postgres {
    #[credential(key = "db_auth", purpose = "Main DB auth")]
    db_auth: SlotCell<CredentialGuard<DatabaseCredential>>,

    #[credential(key = "audit", purpose = "Audit log auth")]
    audit: SlotCell<CredentialGuard<AuditCredential>>,
}

impl Component for Postgres {
    type Kind   = kind::Resource;
    type Config = PostgresConfig;

    const KEY: &'static str = "postgres";
    fn metadata() -> Metadata {
        Metadata::new(metadata_name!("Postgres"), "Database pool")
    }
}

impl Provider for Postgres {
    type Instance  = PgPool;
    type Topology  = Pooled<Self>;

    async fn create(&self, config: &PostgresConfig, _ctx: &ResourceContext)
        -> Result<PgPool, Error>
    {
        // read resolved credentials through derive-emitted accessors
        let guard = self.db_auth_slot().expect("db_auth slot must be bound");
        // … build pool …
    }
    // check / destroy …
}
```

`#[derive(Resource)]` emits:
- `impl DeclaresDependencies for Postgres` — enumerates credential slot fields so the engine resolves each before `create` runs.
- A read accessor per slot field: `pub fn <field>_slot(&self) -> Option<Arc<CredentialGuard<C>>>` returning the resolved guard, or `None` until the framework binds it. Implementations read the credential through this accessor — never off the raw cell field. A pure derive cannot add or rewrite struct fields and `ManagedResource` hands out `Arc<R>` (no `&mut R`), so the author declares the `SlotCell` cell and the framework populates / rotates it through `&self` via `SlotCell::store`.
- `impl HasCredentialSlots for Postgres` — order-sensitive epoch fold used by the engine's hot-reload path.

The per-topology hook trait (`PoolProvider` / `ResidentProvider` / `BoundedProvider`) is always hand-written — the derive does not emit it. Every hook has a default, so an empty `impl PoolProvider for Postgres {}` is enough to opt into pool topology.

#### Field-type shape

A `#[credential]` slot field is **exactly** `SlotCell<CredentialGuard<C>>` or its alias `CredentialSlot<C>`; a wrapper such as `Option<…>` or `Lazy<…>` is a compile error, because the cell holds an option already. A slot is required: a stored row that leaves it unbound is refused. `#[credential(key = "proxy", optional)]` lets a row leave it unbound, and its accessor then answers `None`. That `None` never stands for a revoked credential: a row whose credential was revoked refuses its units. When the slots are alternatives, such as a token or a login, `KindActivator::with_one_credential` refuses a row that binds two of them.

### `Manager` registration

Registration goes through **one funnel**: `Manager::register::<R>(spec: RegistrationSpec<R>)`. The per-topology `register_<topo>[_with]` shorthands and the 3-deep delegation chain were removed — `RegistrationSpec<R>` is a plain struct with public fields and no builder:

```rust
manager.register(RegistrationSpec {
    resource,                                  // fully-constructed R, all #[credential] slots resolved
    config,                                    // validated on register
    scope: ScopeLevel::Global,
    slot_identity: SlotIdentity::Unbound,      // structural dedup/resolution key (see below)
    topology: Resident::new(ResidentConfig::default()),
    recovery_gate: None,                       // a gate of the row's own; Some(Arc<RecoveryGate>) shares one
    rate_limit: None,
})?;
```

`slot_identity` is a collision-free structural resolved-credential identity (`SlotIdentity::{Unbound, Structural(Arc<[(String, String)]>)}`). Registrations with different exact `(slot, credential)` bindings occupy distinct rows, but this identity is **not tenant authorization**: equal credentials or unbound registrations do not prove equal tenants. Hosts must admit the correct scope and caller authority. JSON/expression registration enters through `ResourceFactory::register`; its manager helper is crate-private and consumes the factory-admitted schema.

The framework resolves declared `#[credential]` slots **before** invoking `Provider::create` — implementations read each resolved credential through the derive-emitted `self.<field>_slot()` accessor (`Option<Arc<CredentialGuard<C>>>`), handling the `None` (unbound) case explicitly.

### Lifecycle ownership and breaking migration

`Provider::shutdown(&Instance)` has been removed: it was never dispatched by
the framework. This is a source-breaking change for implementations that defined
that method. Move all flush, drain, stop, close, and worker-join work into
`destroy(Instance, TeardownCx)` and remove the old method. There is one consuming
terminal hook, invoked on final ownership release; errors consume the instance
and never trigger terminal retries. The internal crate stays on the workspace's
lockstep version rather than introducing a separate release line.

The default `destroy` only runs synchronous Drop, appropriate for RAII-only
instances. An override must tolerate the manager's cancellation token already
being cancelled. Its future can be dropped at any await, so owned tasks and
handles need a synchronous drop fallback such as abort-on-drop task ownership.
Neither async cleanup nor Drop promises release after a process crash.

Use the supplied `cx.reason` and bound graceful work with
`tokio::time::timeout_at(cx.deadline.into(), …)`. `TeardownCx` has public mutable
fields; the framework separately captures its deadline, so local mutation cannot
extend the timeout. This bound is cooperative and cannot preempt a blocking
future poll or destructor.

`Provider::Instance` need not be `Clone`, including for Resident. Guards own the
actual topology entry and expose shared references; `Sync` is still required.
Exclusive mutable access and `!Sync` instances are not provided by this API.
Aliases intentionally exposed by a provider's instance remain the author's responsibility.

- Replace fabricated `ResourceGuard::owned` / `guarded` / `guarded_with_permit`
  and `detach` with manager acquisition and explicit `release().await`.
- Custom `Topology::create_entry` receives a borrowed `RetainedStore<Entry>`
  after the resource context and returns only the fresh `CreatedEntry<Entry>`.
  A topology that keeps a shared root publishes it into that store and keeps
  only its opaque `RetainedId`; hiding strong entries outside the store violates
  the mandatory lifecycle contract and escapes framework accounting.
- Retained state is manipulated only through the borrowed store. The store is
  not cloneable and exposes no public remove-and-take capability; closing and
  destruction remain framework-owned on the supported path. Idle entries are
  out of a plugin's reach entirely: hooks get a read-only `StoreView` (size,
  capacity, order, revoke epoch, and an in-place `read_idle`), with no
  checkout, return, eviction, drain or fence operation. `Topology::quiesce` may stop
  policy-owned background work, but must not invalidate or await issued guards.
  Physical shutdown belongs to final-owner `Provider::destroy`.
- Retained lease fences are per generation, not global to the resource row.
  Incremental cleanup can therefore extract every ready sibling while another
  generation still has a live lease or fail-closed poisoned accounting;
  terminal close also tears down healthy siblings before reporting poison. A
  newly ready retirement wakes cleanup without waiting for an unrelated lease
  transition.
- `CreatedEntry` exposes `new`, `entry`, and `into_entry`; displaced retained
  owners are retired inside `RetainedStore`, not returned beside a new lease.
  `into_owned_instance` returns `Option<Instance>`: shared ownership yields an
  instance only on final release.
- Drain counters settle after queued cleanup completes or is abandoned.
  `Released` is emitted only after cleanup returns; rejected or abandoned
  cleanup never emits a success event. Await release or graceful shutdown for
  a completion checkpoint.
- Nested release on the same queue uses bounded cooperative execution. A release
  targeting another queue, or exceeding that nested capacity, returns
  `ReleaseOutcome::Deferred` after acceptance instead of creating a wait cycle.
  Cleanup remains queue-owned; never retry that release. Separately spawned
  provider tasks do not inherit the current cleanup context.
- Registration and removal after shutdown admission closes are rejected. Replacement/removal fences the old
  row and schedules owned retirement; normal graceful shutdown awaits idle/master teardown.
- Force with outstanding leases returns an incomplete snapshot and retains cleanup
  workers while the manager lives. Manager Drop closes the queue; later releases
  may be rejected and counted. Dropping an open manager cannot await provider
  teardown: every remaining row emits a `ResourceTeardownFailed` event with
  `RetirementOrigin::ManagerDrop`. Call `graceful_shutdown` for a teardown
  checkpoint. This process-local queue cannot recover work after a crash.
- `ShutdownError::ResourceTeardownFailed` preserves the typed provider error through
  its source chain. Consequently, `ShutdownError` no longer implements `UnwindSafe`
  or `RefUnwindSafe`; callers crossing unwind boundaries must account for that source.

### Lease closing notice

Every acquire is admitted under the row's current **admission generation**, and
the guard keeps that generation for its whole lease. `guard.closing()` returns a
`LeaseClosing` — `is_closing()`, `closed().await`, `into_closed()` — that fires
when the row stops admitting work in that generation. Long-running work (a
stream consumer, a polling loop, a batch) selects on it to stop taking new
units of work at a safe point:

```rust,ignore
let closing = guard.closing();
loop {
    tokio::select! {
        () = closing.closed() => break,
        item = next_unit(&*guard) => handle(item).await,
    }
}
drop(guard); // still released normally
```

| Event | Fires the notice? |
|---|---|
| Credential taint / `revoke_slot` of the row | yes — before the revoke drain starts |
| `Manager::remove` / `remove_for` | yes |
| `graceful_shutdown` | yes — when the drain starts |
| `Manager::shutdown`, dropping the manager | yes |
| Credential suspension (`suspend_credential_row`, the fan-out, activation) | yes — every lease admitted since the previous suspension |
| Reopening a suspended row | no (it publishes a fresh generation; closed leases stay closed) |
| Readmission (a newer credential use revision observed at the same material) | no (it publishes a fresh generation; earlier leases stay open) |
| `reload_config` | no |
| Credential refresh (`install_and_refresh_slot_for_identity`, `refresh_slot`) | no |
| Same-identity replacement of the row | no |

The notice is cooperative: it stops no work, revokes no borrowed instance, and
rolls nothing back remotely; revoke and shutdown drains still wait for the guard.
A lease can only observe it — `LeaseClosing` has no `cancel`. Two consequences
follow from the same generation:

- An acquire whose generation closes while it is in flight (a taint, removal,
  shutdown or credential suspension straddling the create) is refused at
  hand-out with `Revoked` (tainted), `CredentialUnavailable` (suspended) or
  `Cancelled`; the built entry goes back through ordinary release. None of these
  errors trips the recovery gate.
- A managed unit's quota wait (including one parked on a long provider pause)
  ends unsent when its generation closes — `Revoked` for a tainted row,
  `CredentialUnavailable` for a suspension, `Cancelled` otherwise — and a
  reload does not end it. A unit on a `Manager::handle` holds no lease while it
  waits, so it never holds a revoke or shutdown drain. A granted provider call
  is never interrupted.

### Managed call facade

Actions submit units on a `call::ResourceHandle<R>` (a `#[resource]`
field); host code builds one with `Manager::handle` (below). It is the only
managed call facade: a `ResourceGuard` never becomes one (the `Lease`
facade and `guard.into_lease()` were removed in 0.30.0 — holding one
instance across several units belongs to a future, qualified
explicit-session profile). Submitting requires `R: PinSlots`, emitted by
`#[derive(Resource)]` and `no_credential_slots!`. The handle has no
`Deref`: every provider call is an `Operation` submitted as a `Submission`,
and the instance is reached only inside a granted `Attempt`.

```rust,ignore
#[derive(Serialize, Deserialize)]
struct Send { chat: i64, text: String }

impl Operation<Bot> for Send {
    type Output = MessageId; // Serialize + DeserializeOwned
    const KEY: &'static str = "bot.send"; // unique within the resource
    const EFFECT: Effect = Effect::Write; // the default; declare Read / Idempotent

    async fn run(self, cx: &mut OperationCx<'_, Bot>) -> Result<MessageId, OperationError> {
        let Self { chat, text } = self;
        // The closure owns its captures; each attempt borrows them.
        cx.call(Cost::keyed("chat_id", chat), async move |bot, _creds| {
            match bot.send(chat, &text).await {
                Ok(id) => Ok(id),
                Err(BotError::TooManyRequests(after)) => Err(OperationError::throttled_key(after)),
                Err(BotError::Connect) => Err(OperationError::unreachable("bot api unreachable")),
                Err(BotError::Timeout) => Err(OperationError::interrupted("bot api timed out")),
                Err(BotError::BadRequest) => Err(OperationError::rejected("bot api refused")),
            }
        })
        .await
    }
}

// In an action: `#[resource] bot: ResourceHandle<Bot>`.
let id = self.bot.submit(Send { chat, text }).await?;
```

The call's result is classified once, and the runtime derives everything else
from it — the attempt's sent state, what the rate limit is told, how an
execution journal records the call, and whether `call` takes another attempt:

| Result | Sent | Rate limit | Journal | Retried inside `call` |
|---|---|---|---|---|
| `Ok` | `Sent` | pass | applied (output) | — |
| `throttled` / `throttled_key` | `Sent` (`Exhausted`) | throttled: the quota / the cost's key | not crossed | yes |
| `unreachable` / `unreachable_as` | `NotSent` | nothing | not crossed | yes (`unreachable_as`: a retryable kind only) |
| `interrupted` | `MaybeSent` | nothing | ambiguous | only a replay-safe `EFFECT` |
| `rejected` / `rejected_as` | `Sent` | pass | rejected (kind) | no |
| `credential_refused` | `Sent` | pass | rejected, or not crossed when new material is on its way (below) | no |
| unclassified (`OperationError::new`, `?` from an `Error`) | `MaybeSent` | nothing | ambiguous | only replay-safe with a retryable kind |

Re-attempts are bounded by `Operation::max_attempts` (one by default: no
hidden retry) and the unit's deadline; nothing sleeps — a throttle's pause is
waited out by the next attempt's quota booking, and a pause past the
deadline ends the call with the throttle. An interrupted `Write` is never
sent twice. An operation that needs the attempt itself (a stream finished at
its head, several steps on one checkout) takes `cx.attempt(cost)` and
finishes it with `Attempt::finish(&result)`; an attempt cannot be settled by
hand.

An operation declares only what an execution journal needs: `KEY` (1–64
bytes of `[A-Za-z0-9_.-]`, alphanumeric at both ends), `VERSION` (the
interface major, default 1), `EFFECT`, `KEY_WINDOW` (how long an
`Idempotent` provider deduplicates a key, default 24 h), `RECORD_OUTPUT`
(default `true`) and `idempotency_key()` (the developer part, default
`None`). The operation value is its request — hence `Serialize +
DeserializeOwned`, with non-intent fields `#[serde(skip)]` — and its output
is recorded as JSON. A malformed declaration fails the build at `submit`
(post-monomorphization, so `cargo build`, not `cargo check`) and is refused
`Permanent` / `NotSent` at runtime as well. `OperationCx::idempotency_key()`
is the provider idempotency key to send: the journal's on an owned row (see
below), otherwise a local base64url SHA-256 of the resource, key, version and
developer part when there is one.

- **Unit vs attempt.** A unit owns the intent, a deadline (at most 5
  minutes; `Submission::with_deadline` only shortens it), an attempt budget
  (`Operation::max_attempts`, one by default) and one settled outcome.
  `OperationCx::attempt(cost)` is the single linearization point: budget, row
  admission, quota booking at the attempt's `Cost` (`ONE`, `FREE`,
  `units(n)`, `keyed(dimension, value)`), the row gate, the attempt's own
  checkout, final admission, grant (the order is below).
  `OperationCx::call` asks for attempts through it and re-attempts only what
  the classification allows (table above).
- **Lazy and runtime-owned.** The first poll hands the unit to the runtime,
  which runs it on its own task. Dropped before the first poll it never ran;
  dropped later, the runtime still settles it and an attempt's checkout is
  released only after that attempt ends. `Submission::cancel` stops a unit until its first
  grant (it then settles `Cancelled`, `NotSent`); after a grant it is ignored.
- **Settled outcome.** Each attempt is finished `NotSent` / `Sent` /
  `MaybeSent` from its classified result; one dropped unfinished is
  `MaybeSent`. The unit folds the worst attempt, a throttled or rejected
  attempt only when it was the last (the provider applied nothing). A unit with no grant
  is `NotSent` whatever its attempts reported; the deadline or a panic after a
  grant is `MaybeSent`. `OperationError::is_retryable` combines that with the
  operation's `Effect`: a unit that may have been applied is retried only for
  `Read` / `Idempotent`, and as a resource `Error` a retry-unsafe unit becomes
  `ErrorKind::OutcomeUnknown` (never retried) and publishes
  `ResourceEvent::OperationOutcomeUnknown`.
- **Closing.** New attempts are refused once the row generation the unit
  started under closes —
  `Cancelled` (removal, shutdown), `CredentialUnavailable` (suspension),
  `Revoked` (taint), all `NotSent`; a quota wait ends early too. A granted
  attempt is not aborted: select on `OperationCx::closing()` to stop at a safe point.
  Refresh and reload leave the generation open.
- **Credentials.** On a strict manager every attempt on a credential-bound
  row reads each bound credential's availability after its quota wait,
  outside every lock (join-next shared with other attempts and acquires),
  and is registered under the manager's admission lock: a blocked credential
  suspends the row and closes its generation (`ReauthRequired` /
  `OperationBlocked`), an outage refuses `CheckUnavailable` and changes
  nothing, newer material than the row holds is waited for (at most 2 s, with
  a live fan-out) and then refuses `Rebinding` — all unsent. `PinSlots::pin_slots` runs once per unit, at its first grant,
  after that attempt's read (so the first attempt runs on the binding its
  read validated); every attempt reads that snapshot through
  `Attempt::credentials()`, the only way the facade discloses material. The pin is
  bracketed by the slots' generations and retaken when a rotation raced it.
  A rotation reaches the next unit: a later attempt whose pin it superseded
  is refused `Rebinding` (retry after 1 s), unsent, and the unit's settled
  outcome decides the retry — a `Read` / `Idempotent` unit is retryable, a
  `Write` whose earlier attempt was sent is `OutcomeUnknown`. There is no
  re-pin mid-unit. Interim managers and slot-less rows read nothing.
- **A refused credential.** A provider can stop taking a credential before
  its expiry. A call that sees this in the answer (`401` over HTTP) returns
  `OperationError::credential_refused`. A strict manager passes it on to the
  owner of the credentials, and when new material is on its way the unit
  settles as `CredentialUnavailable`: `Refused` (retry after 40 s) while the
  refresh is due, `Rebinding` (1 s) when the row or the store already has
  newer material. The provider did nothing, so that unit may be repeated even
  as a `Write`, unless an earlier attempt of it may have been applied. In
  every other case it stays a `Permanent` rejection. See "A credential the
  provider refuses" in [`credential-rotation.md`](docs/credential-rotation.md).
- **Observability.** A `nebula.resource.unit` span per unit (key, operation,
  attempts, sent, outcome); `ResourceOpsSnapshot::call_attempts`
  (granted / refused by the facade, not a driver's own retries) and
  `call_units` (by sent state).

**Streaming units.** `ResourceHandle::submit_streaming(op, capacity)` runs a
`StreamOperation` — `run(self, cx, sink)` — as one ordinary unit and hands
back `Streaming<Item, Output>`:

```rust,ignore
let mut stream = handle.submit_streaming(Tail { from }, NonZeroUsize::new(8).unwrap());
while let Some(line) = stream.next().await {
    handle(line?); // the unit's error arrives once, after every item it sent
}
```

- The `StreamSink` buffer is bounded (`capacity` items): a slow consumer
  holds the operation at `send`, which is how a streamed body pushes back on
  the provider. Mid-stream failures are never items; the unit's stamped
  `OperationError` follows the items it sent.
- Dropped before its first `next`, the unit never ran. `Streaming::cancel`
  before the first grant settles `Cancelled` / `NotSent`; after it — or when
  the handle is dropped — the sink closes (`send` fails with `ConsumerGone`,
  `StreamSink::closed` resolves) and the operation ends. A checkout still
  held is released after the unit ends.
- The facade never aborts a granted attempt: a stream that should stop on
  removal or shutdown selects on `OperationCx::closing()`. The 5-minute unit cap
  applies to streams too.
- A `StreamOperation` declares `KEY` and `VERSION` like an `Operation` but has
  no serde bounds: a stream is never journaled, so a journaled row refuses an
  `Idempotent` or `Write` stream.

Interim defaults, revisited before the surface is frozen (it is not in any
prelude): the 5-minute unit deadline cap; no
refund of a cost booked for an attempt cancelled or refused before it
reached the provider; `Sent` with
`Exhausted` means the provider refused and applied
nothing, so it stays retryable; the `Read` / `Idempotent` / `Write` effect
vocabulary; `Rebinding` with a one-second hint for a superseded pin, with no
runtime-owned re-preparation of the unit.

### Resource handle and sessions

`Manager::handle::<R>(&ctx)` (or `handle_for_identity`) returns a
`call::ResourceHandle<R>`: the same `Operation` / `Submission` / `Attempt` vocabulary,
but the facade holds no lease. Each attempt checks out an instance of its
own and releases it when the attempt ends, in this order — nothing is held
across a wait, and `Manager.admission` is never held across an await:

1. budget, then a lock-free row pre-check (taint `Revoked`; shutdown,
   removal or replacement `Cancelled`; the unit's generation closed as for an
   acquire's hand-out; suspension `CredentialUnavailable`; a phase that refuses acquires
   `Backpressure`);
2. the recovery gate, then the quota at the attempt's `Cost`, holding nothing
   (`FREE` only waits out a pause). While the service does not answer, one
   attempt at a time tries it; the others wait for a moment and are then
   `Exhausted`;
3. the **row gate**: one permit per checkout, FIFO, sized to the topology's
   lease capacity (`Topology::lease_capacity`) at first use — attempts queue
   here rather than failing on a full pool or a taken seat; full until the
   deadline is `Backpressure`. If the provider asks to slow down or stops
   answering meanwhile, typically in answer to the call that held the permit,
   the attempt gives its permit back and starts over at step 2. A same-identity replacement takes the gate over
   at its own size, so its units queue behind the displaced row's leases; a
   unit still waiting on the displaced row is refused `Backpressure` when its
   turn comes, and its retry finds the successor;
4. the strict read R1 outside every lock (zero reads for a slot-less or
   interim row), the unit's pin on its first attempt;
5. the acquire pipeline's own admission under `Manager.admission` (lock #1),
   the checkout outside every lock (bounded by the unit's deadline), and the
   hand-out check;
6. after a checkout that **created** its instance on a strict row, a
   join-next re-read R2 (an idle hit is served by R1); then, on a strict row,
   lock #2: taint, shutdown, R2 applied, suspension, the checkout's
   generation and the unit's pin (`Rebinding`), and the grant.

Every refusal is `NotSent` (a booked cost is forfeited) and a refused
checkout goes back to the pool untainted. A later attempt of the unit redoes
every step and may land on another instance; its pin is not retaken. The
facade latches the row to `PerAttempt`; a strict row reports
`StrictPerAttempt`. It is bound to one registration: once that is removed or
replaced, a new attempt fails `Cancelled`.

`ResourceHandle::submit_streaming(op, capacity)` runs a `StreamOperation` as a
row unit, with the `Streaming` handle and delivery rules above: each attempt books its quota and passes the row
gate with nothing held, then checks out. Items sent while an `Attempt` is
alive keep its checkout (a slow consumer holds the connection through
backpressure); a consumer that drops or cancels mid-stream ends the
operation at its next send, releasing the checkout and its gate permit.

A pooled provider that implements `call::SessionProvider` runs **sessions**
— several native calls on one connection as one unit:

```rust,ignore
let rows = row
    .session(SessionSpec::write("ledger.insert", &id), |tx, _cx| {
        Box::pin(async move {
            sqlx::query("INSERT INTO ledger (id) VALUES ($1)")
                .bind(id)
                .execute(&mut **tx)
                .await
                .map_err(|_| OperationError::new(ErrorKind::Transient, "insert failed"))?;
            Ok(1)
        })
    })
    .await?;
```

A `SessionSpec` is declared like an operation: `SessionSpec::read(name)`,
`::idempotent(name, &request)` or `::write(name, &request)`, then `.cost(..)`
(default `Cost::ONE`), `.idempotency_key(..)`, `.key_window(..)`,
`.version(..)`. The request is canonicalized when the spec is built; a bad
name or a request that does not canonicalize refuses the session at submit.
The body's output is `Serialize + DeserializeOwned`.

One unit, one attempt, never retried by the runtime: the cost is booked once
before the checkout, the calls inside are not counted. `open` starts the
session on the checked-out instance with the unit's pinned slots, the body
borrows it (it cannot escape), and `close` commits when the body succeeded
and rolls back otherwise:

| Body | Close | Unit | Sent | Instance |
|---|---|---|---|---|
| `Ok(t)` | `Committed` | `Ok(t)` | `Sent` | recycled |
| `Ok` | `RolledBack { refused: Some(e) }` | `Err(e)` | `NotSent` | recycled |
| `Err(e)` | `RolledBack` | `Err(e)` | `NotSent` | recycled |
| any | `Unknown(e)` | `Err(e)` | `MaybeSent` (a `Write` is `OutcomeUnknown`) | destroyed |

A failed `open` is `NotSent` and destroys the instance; the deadline or a
panic mid-session is `MaybeSent` and destroys it. `SessionCx::closing()` is
cooperative: a granted session is never aborted. With
`SessionBinding::Connection` (the default: a database login) a session only
runs on an instance built at the credential slot epoch its unit pinned — an
older idle instance is destroyed and replaced; `SessionBinding::Session`
reuses any healthy instance. A session (or any unit) of the same row awaited
inside a session body is refused `Permanent`: it would wait for the row
gate while the session holds a checkout. Counted by
`nebula_resource_row_checkouts_total{created}` and
`nebula_resource_sessions_total{outcome}`
(`committed | rolled_back | unknown | open_failed | abandoned`).

Interim, and open in the design package: sessions are `Pooled`-only; a pool
saturated by plain leases refuses `Backpressure`; a suspended row is not reopened by a
row attempt (it refuses before reading — the next acquire or activation
reopens it); the unit deadline stays capped at 5 minutes, so long-lived
subscriptions (`LISTEN` / `NOTIFY`, IMAP `IDLE`) are not supported (an
interval profile needs an ADR); refunds, the visibility split by TTL,
ordering across several budgets, nested same-row semantics beyond the typed
refusal, the owner of commit-unknown recovery, sessions on shared
instances. A strict cap holds across a reload and a same-identity
replacement for a topology that declares `Topology::single_instance`
(`Bounded::exclusive`): the next instance is created only after the previous
one is destroyed. An acquire waits for an instance that is closing after it
was idle; while a released lease is still being closed its seat is taken, and
the acquire is refused `Backpressure`. A row that was removed and registered
again is a new one and does not wait for the old one's instance. `Pooled` and `Bounded::capped` bound leases, not instances:
while a displaced instance is still closing, its successor may already be open.

### Resource handles in actions

An action reaches a row through a derived field — the supported route:

```rust,ignore
#[derive(Action)]
#[action(
    key = "example.audit",
    input = u64,
    output = u64,
    read_only
)]
struct Audit {
    #[resource]
    directory: ResourceHandle<Directory>,
    #[resource]
    ledger: Option<ResourceHandle<Ledger>>, // optional slot
}
```

The factory resolves it synchronously through
`ActionContextExt::resource_handle_by_slot`, over the type-erased
`ResourceAccessor::resource_slot_any` seam that the engine's accessor serves
with `Manager::handle_any_read_only`: the row is looked up by key, scope and the
identity of the row that the node binds to that slot, so two slots of one kind
hold two rows. The handle is told its slot (`ResourceHandle::for_slot`), and the
errors and spans of its units name it. Nothing is checked out, and a missing row is
fatal at resolution (`Lazy<ResourceHandle<R>>` is rejected: there is nothing to
defer). Because `read_only` grants generic action dispatch without
effect-owner authority, the engine serves this facade read-only: only
`Effect::Read` units are admitted. `Effect::Idempotent`, `Effect::Write`, and
the default write session are refused `NotSent` before checkout or provider
code. A manager-created row outside action dispatch retains the full operation
surface. The action facade is bound to the execution:

- **Cancellation.** Its units inherit the node's cancellation token. A unit
  whose first attempt was not granted yet — waiting for quota, the row
  gate, a strict read or its checkout, or not polled yet — settles
  `Cancelled` / `NotSent`; the grant re-checks the token, so a cancel never
  lands after it as a refusal. Once an attempt was granted the cancel is
  ignored: dispatched work runs on until the unit's deadline (Design
  DX-API.md:114).
- **Deadline.** The execution's wall-clock budget (`max_duration`, what is
  left of it when the turn started) bounds every unit's deadline below the
  5-minute cap; `Submission::with_deadline` can only shorten it. There is no
  node-level deadline yet.

The typed `Manager::handle(_for_identity)` links the context's
cancellation token the same way. Since 0.27.0 a `ResourceHandle<R>` is the
only resource capability an action can name: `ResourceGuard<R>` slots,
`acquire_resource_by_id` and the erased `ResourceAccessor::acquire_any` are
removed, and the derive refuses a lease slot with a migration hint. A
`ResourceGuard` (from `Manager::acquire*`) stays a host-only capability
of the manager, the engine and tests, and never becomes a managed call
facade (the `Lease` facade was removed in 0.30.0). A derived action without
`read_only` gets the default
`Journaled(JournalProtocol::V1)` effect contract: only effects routed through
resource handles are journaled; raw egress the action opens itself is
outside the journal. A stateless, stateful (per iteration) or agent (per
turn, experimental) journaled action on a
durable engine turn gets handles under its node attempt's effect journal
(below): its `Idempotent`, `Write` and `RecordedRead` units are prepared,
granted and recorded by the engine. Every other journaled action — a run
without execution stores, a control action, a stream action — runs with
read-only handle authority: reads (a `RecordedRead` included, unrecorded) run, and a
`Write` through a handle is refused as `NotSent` before any provider call
(`Manager::handle_any_read_only_because` lets the engine say why, e.g.
"journaled effects need execution stores"). No action reaches a raw lease,
since a lease would bypass the journal. An action declaring `read_only`, and
a `Remote` one, keeps read-only handles. To unit-test an action, register its
rows on a `Manager` and pass it to
`nebula_action::testing::TestContextBuilder::with_resource_manager`, which
serves handles (library effect semantics, no journal). A public ad-hoc
accessor for actions is a follow-up.

#### Execution-owned effects

`Manager::handle_any_journaled` builds a row that carries the execution's
`call::journal::EffectJournal` — the port the engine implements over its
operation ledger (`NodeEffectJournal`, one per node attempt); this crate
never writes effect state.
There is one `submit` and one `session`; the runtime routes each unit by its
effect and the row's authority:

| Row | `Read` | `RecordedRead` | `Idempotent` / `Write` | streamed `RecordedRead` / `Idempotent` / `Write` |
|---|---|---|---|---|
| library (`handle`, `handle_any`) | runs | runs as a read | runs | runs |
| read-only (`handle_any_read_only`, `handle_any_read_only_because`) | runs | runs as a read | refused `Permanent` / `NotSent` | runs as a read / refused |
| journaled (`handle_any_journaled`) | runs, never prepared | through the owner, answer recorded | through the owner | refused ("streaming recorded reads are not journaled in v1" / "streaming effects are not journaled in v1") |

`Effect::RecordedRead` is a read whose answer steers the program — a model's
completion, a retrieval or search whose result decides what runs next — with
**no provider-side effect** (a call that runs hosted tools, stores a response,
appends to a server-side conversation or uploads a file is `Idempotent` or
`Write`). Under a journal its answer is recorded before the unit returns it
and replayed on resume without a provider call (`Recovery::Observation`): it
must keep `RECORD_OUTPUT` true (refused at build and at submit otherwise), an
answer over 1 MiB less 1 KiB or without a JSON form fails `Permanent` before
the caller sees it, a settle the owner does not take withholds the answer
(`Transient` / `MaybeSent`, retryable), every failure without an answer is
recorded whatever was sent, and a spent ceiling fails `Exhausted` — never an
unknown outcome — recorded before the caller sees it, even when the ceiling is
met at prepare. A plain `Read` is never recorded: an answer that changed
and steers a later effect makes a replay diverge.

For a journaled effect the runtime derives the whole journal declaration
from the operation (or the `SessionSpec`): the contract `(KEY, VERSION)`,
the canonical request (the operation's JSON with sorted keys, 1 B–1 MiB),
the recovery (`Idempotent` → a stable key within `KEY_WINDOW`, `Write` →
opaque), whether the output is recorded (`RECORD_OUTPUT`; an output over the
ledger's 1 MiB evidence cap is recorded digest-only, so a resume fails
`Permanent` "recorded without output") and the developer key part
(`idempotency_key()`, 1–256 bytes of visible ASCII, built deterministically
from input or state — never random, never a retry number).

The owner digests the canonical request, and may keep it, encrypted, until the
outcome is known, so that a write left without an answer can be settled from
what was asked. `JournalIntent::keepable_request` says whether it may: never
for a `RecordedRead`, a session (its closure is not in the request), a request
over 64 KiB, or one that carries a secret. A field of a secret type
(`SecretString`) serializes redacted and is recognized by that; an operation
that holds a secret in any other field answers `true` from
`Operation::holds_secret()`.

The unit's occurrence is positional, the label the owner hands out
(`EffectJournal::next_occurrence`): by default `unit/v1/#{ordinal:06}`, the
ordinal counting all of the owner's (the node attempt's) effect units — every
resource, operations and sessions alike — in the order they start
preparing (`#000003`). An owner whose units run in several positional runs
prefixes the run and restarts the ordinal in each (the engine labels a
stateful action's iteration `n` as `it{n}/unit/v1/#{ordinal:06}` and an
agent's turn `n` as `turn{n}/unit/v1/#{ordinal:06}`); an owner
may also refuse a prepare past its cap (`JournalRefusal::SlotCapExceeded`,
`Permanent` / `NotSent`), and refuse a submission while none of its runs is
open (`EffectJournal::admit` → `JournalRefusal::BetweenRuns`, `Permanent` /
`NotSent`). However the first poll ends — prepared, refused,
cancelled, past the deadline before the owner was reached, or dropped — the
runtime releases the position (`EffectJournal::release_occurrence`), so an
owner can tell a position given up from one still being prepared. It is
taken by the unit's first poll, not at submit:
a submission dropped before it is polled takes no position, so a branch
that builds and drops one cannot shift later effects onto unrecorded
positions. The resource key, unit kind, operation key and version belong to
the effect's contract instead: a redeploy that changes the `KEY` or
`VERSION` of the operation at a recorded position fails as an occurrence
mismatch with nothing sent, rather than preparing a fresh effect that would
send it again under a new key. Units polled in another order than an
earlier run — across resources, or a session before an operation — meet
each other's positions the same way: a mismatch unless their intents are
identical. Its first poll asks the owner to prepare
the effect before any quota, checkout or credential read: a recorded success
replays its output with no provider call, a recorded rejection or digest and
an unknown outcome fail without one. Every attempt's call is granted by the
owner after the checkout and credential reads, and each call is settled
(applied / rejected) or explained (not crossed / ambiguous) from its
attempt's classification (the table under "Managed call facade") before the
next attempt or the unit settles; a record that fails after a possible crossing makes the
unit `OutcomeUnknown`. `OperationCx::idempotency_key()` / `SessionCx::idempotency_key()`
give the owner's provider idempotency key — identical for every attempt,
retry and resume. On a library row the same unit runs without an owner and
presents the local key when it declared a developer part. The journal seam
is not SDK-exported.

### Other public API

- `ResourceGuard` — host-only (manager, engine, tests; never an action route, not SDK-exported) manager-owned topology entry; borrows `R::Instance` through `Deref`, queues release on Drop, or awaits that same queued job through `release()`. `closing()` / `is_closing()` expose its lease closing notice (above). No fabricated guards or detachable entries.
- `LeaseClosing` — observe-only closing notice of a lease's admission generation.
- `RegistrationSpec` — the single registration param aggregate (see above).
- `AcquireOptions` — per-call acquire knobs (`deadline`, `acquire_slow_threshold`); every `acquire_*` takes one.
- `SlotIdentity`, `DedupKey` — structural resolved-credential identity (`Unbound` / `Structural`) and the `(key, scope, slot_identity)` registry dedup key; neither is tenant authority.
- `ManagerConfig`, `RegisterOptions` — configuration surface.
- `Registry`, `LookupOutcome`, `ManagedResourceView` — type-erased storage with read-only diagnostic lookup; lifecycle authority remains inside `Manager`.
- `Component`, `kind` — the shared component contract (from `nebula-component`) that `Provider` is built on; `Component::Config`, `Component::KEY` and `Component::metadata` live there.
- `Metadata` — key-free and schema-free author intent returned by `Component::metadata` (`nebula_metadata::Metadata`).
- `key_of::<R>()` — the typed `ResourceKey` derived from `Component::KEY`; an invalid literal fails the build.
- `ResourceDefinition` — immutable factory-admitted descriptor with getter-only key, name, description, schema, version, and tags; serializable but not deserializable.
- `RecordedResourceDefinition` — deserialized catalog evidence requiring explicit readmission against a fresh factory definition.
- `ResourceConfig` — operational config trait (no secrets); supertype `HasSchema`.
- `SlotCell` — lock-free `ArcSwap`-based credential slot cell the framework populates/rotates.
- `TeardownCx`, `TeardownReason` — deadline + cause handed to `Provider::destroy` (ADR-0093 teardown contract).
- `ReleaseQueue` — background worker pool for async cleanup. Drain on crash is best-effort; see §11.4 canon note.
- `DrainTimeoutPolicy`, `ShutdownConfig`, `ShutdownReport`, `ShutdownError` — `Manager::graceful_shutdown` drain policy, outcome, and typed failure.
- `ReloadOutcome` — result of `Manager::reload_config` (`NoChange` / `SwappedImmediately`).
- `Error`, `ErrorKind` — typed error with retry classification.
- `ResourceContext` — execution context with cancellation and capability traits (`HasResources`, `HasCredentials`).
- `ScopeLevel` — re-exported from `nebula_core::ScopeLevel`.
- `ResourcePhase`, `ResourceStatus` — lifecycle phase tracking for observability.
- `ResourceEvent` — lifecycle events (`Registered`, registry-unpublish `Removed`, `AcquireSuccess`, `AcquireFailed`, `Released`, `HealthChanged`, `ConfigReloaded`, `RetryAttempt`, `BackpressureDetected`, `RecoveryGateChanged`, `SlotRefreshed`, `SlotRevoked`, `SlotRefreshFailed`, `SlotRevokeFailed`, `RetiredCleanupFailed`, `ResourceTeardownFailed`, `MaintenanceEvicted`, `HoldDeadlineExceeded`). `ResourceTeardownFailed` reports every failing row-retirement stage with a fixed secret-free message; shutdown still returns only the first typed failure as its aggregate result.
- `ResourceOpsMetrics`, `ResourceOpsSnapshot` — registry-backed operation counters.
- `RecoveryGate`, `RecoveryGateConfig`, `RecoveryTicket`, `GateState` — the gate that holds a row's calls back while its service does not answer; every row has one.
- Open `Topology<R>` trait + framework topology structs `Pooled<R>` / `Resident<R>` / `Bounded<R>` (reached monomorphically through `Provider::Topology`; no dispatch enum — the framework owns the acquire loop).
- Per-topology hook traits: `PoolProvider`, `ResidentProvider`, `BoundedProvider`.
- Topology configs / constructors: `PoolConfig`, `ResidentConfig`, `BoundedMode` (`Bounded::capped`/`exclusive`/`unbounded`).
- `PoolStats` — point-in-time pool snapshot (`idle`, `capacity`, `available_permits`, `in_use`) via `Manager::pool_stats`.
- `TopologyTag` — the runtime topology discriminant (`Pool` / `Resident` / `Bounded` / custom) carried on a `ResourceGuard`; read via `guard.topology_tag()`.
- Custom-topology surface: a read-only `StoreView` (+ `IdleRead`) of the
  framework-owned `InstanceStore` for idle entries and
  non-cloneable `RetainedStore` + opaque `RetainedId` for topology-retained
  roots, plus `Checkout`, `CheckedOut`, `ReturnOutcome`, `Ticket`, `Unavailable`,
  `Load`, `MaintenanceSchedule`, `AdmissionPhase`, `AdmissionStatus`,
  `PoolStrategy`, and `NoTopology`.
- `HasCredentialSlots` — per-resource credential epoch fold; emitted by `#[derive(Resource)]`, or by `no_credential_slots!(R)` for a slot-less resource.
- Sealed `ResourceFactory`, typed `KindActivator`, `ResourceActivatorRegistry`, `ResourceConfigInput`, `RegisterRequest`, `RegistrarError`, `ResourceRegistrationOutcome`, `SlotBinding`, `BoxFut` — the crate-issued erased plugin-registration bridge.
- `CheckCost` — relative `check` probe cost driving the maintenance reaper's health-probe cadence.
- Re-exports so consumers need no direct sibling dep: `Subscriber` (`nebula-eventbus`), `Credential` / `CredentialContext` / `CredentialId` (`nebula-credential`), `HasSchema` / `Schema` / `ValidSchema` / `impl_empty_has_schema!` (`nebula-schema`).
- Feature `rotation`: `ResourceFanoutDriver`, `ResourceFanoutIndex`, `Bind`, `RotationOutcome`.
- `#[derive(Resource)]`, `#[derive(ResourceConfig)]`, `#[derive(ClassifyError)]` — proc-macro derivations.
- `resource_key!` — re-exported from `nebula_core` for declaring resource keys at compile time.
- `prelude` — `use nebula_resource::prelude::*` for internal/direct crate consumers. Integration
  authors use the curated `nebula_sdk::prelude`, which includes the topology hook traits and omits
  engine-owned managers, registries, release queues, and rotation fan-out. If a required authoring
  contract is missing from the SDK, treat it as an SDK gap; there is no supported
  `nebula_sdk::nebula_resource` escape hatch. The SDK re-exports resource derives;
  generated paths resolve through its hidden macro namespace when no leaf dependency
  is declared. External compile contracts cover representative derives and manual
  `Provider` terminal hooks using the curated `TeardownCx` / `TeardownReason` exports
  plus the general-purpose `async-trait` crate.

## Migration recipe (pre-v4 → v4)

The slot-binding break is hard. To migrate an existing `Resource` impl:

1. **Drop `type Credential`.** Move the credential dependency to a `#[credential(key = "…")]` slot field of type `SlotCell<CredentialGuard<C>>` on the struct, constructed with `SlotCell::empty()`. Change `Provider::Credential` references to read through the derive-emitted `self.<field>_slot()` accessor.
2. **Drop the `scheme: &<R::Credential as Credential>::Scheme` parameter** from `create`. The framework populates the slot cells before `create` runs; read the resolved guard via `self.<field>_slot()` (`Option<Arc<CredentialGuard<C>>>`) and handle the `None` (unbound) case explicitly.
3. **Replace `on_credential_refresh(scheme, ctx)` with `on_credential_refresh(&self, slot_name, instance)`** and add an `on_credential_revoke(&self, slot_name, instance)` override where the resource held revoke logic. The engine swaps the rotated guard into the slot cell before the call; `&self` is an immutable descriptor, so re-auth acts on `instance`'s interior mutability. Return `CredentialRefresh::Applied` when the instance works with the new credential, `Replace` when it cannot (the default, right for a connection that logs in once). Multi-credential resources can branch on `slot_name` to refresh only the affected sub-system.
4. **Drop `nebula_credential::NoCredential`.** Resources without credentials simply have no `#[credential]` fields. The `NoCredential` opt-out is no longer needed.
5. **Use the two-derive pattern**: annotate the struct with `#[derive(Resource)]` (emits slot plumbing only); write a hand-written `impl Provider` with real `create` / `check` / `destroy` bodies. No `#[resource(...)]` container attribute. The per-topology hook trait (`PoolProvider` / `ResidentProvider` / `BoundedProvider`) is still hand-written.
6. **Update test code** — register through `Manager::register::<R>(RegistrationSpec { resource, config, scope, slot_identity, topology, recovery_gate, rate_limit })`. Acquire through `acquire::<R>` / `acquire_for_identity::<R>` for built-in and custom topologies, or `acquire_any` when the concrete provider type is erased.
7. **For credential slot identity**, pass `SlotIdentity::Unbound` for the historical single-row dedup, or build a `SlotIdentity::Structural` from the resolved `(slot, credential)` pairs for per-binding row separation. The old `u64` `slot_identity` digest was removed.

The trait-shape changes ship complete; the per-slot rotation fan-out
(`credential_fanout`, gated behind the `rotation` feature) has also landed
in this crate — see [`credential-rotation.md`](docs/credential-rotation.md)
for the full sequence.

## Runnable examples

- `cargo run -p nebula-examples --example resource_pooled_http_prelude` — the smallest end-to-end `Pooled` registration, driven from `nebula_resource::prelude::*` (plus the `PoolProvider` hook trait, which the prelude does not re-export)
- `cargo run -p nebula-examples --example resource_postgres_pool` — `Pooled` topology + `ResourceAction` for per-execution test schema (configure / cleanup ordering)
- `cargo run -p nebula-examples --example resource_resident_http` — `Resident` topology + OAuth-style credential refresh hook
- `cargo run -p nebula-examples --example resource_telegram_multi_workflow` — `Resident` topology + cross-workflow shared-resource dedupe (1 bot, 10 workflows, 1 `Provider::create`)

The headline patterns and topology selection guidance are distilled into
`crates/resource/docs/topology-reference.md`; the credential rotate → slot
swap → refresh/revoke sequence behind the second example is diagrammed in
`crates/resource/docs/credential-rotation.md`.

## Contract

`Manager::graceful_shutdown` rejects acquires and snapshots/fences registered rows
before its first await. One manager-owned publisher submits that snapshot to the
bounded retirement supervisor while guard drain runs. Retirement joins tracked
maintenance and relinquishes idle/master ownership. Rows retire independently: up
to 32 at once, and up to eight instances of one row, so a row whose backend does not
answer spends its own teardown budget and not that of the rows behind it. A retained Resident parent or
idle Pooled parent can therefore release same-manager child guards during normal
graceful shutdown. Shared instances stay usable until their last owning lease
releases; relinquishing a root is not physical destruction. Replaced/removed rows
are also included in cleanup. Once guards drain, shutdown clears the registry index,
settles retirement, closes the release queue and joins its workers.
`Force` with outstanding leases returns an incomplete report and leaves cleanup
workers open while the manager lives; late leases can still release.
An `Abort` drain timeout or cancellation during drain preserves the diagnostic
registry, the single snapshot and its publisher while the manager lives. Retried
calls keep the first caller's policy and start time. Publication is bounded by the
original drain-plus-cleanup envelope; terminal finalization gets at most the cleanup
budget and cannot extend that envelope. A late zero guard count can advance after
the drain deadline. Publication failure returns a terminal error; with outstanding
guards it retains release workers for late cleanup. Immediate `shutdown()` and cancellation of the
manager token also leave cleanup available; dropping the manager closes it.

This is process-local ownership within one manager. Engine wiring of activation-bound
nested resource accessors, tenant authorization and durable lifecycle fan-out remain
separate contracts; the manager does not infer or schedule a runtime dependency graph.

The release worker budget is cooperative: expiry aborts all workers and awaits
termination, including disposal of buffered tasks. Tokio cannot preempt a blocking
future poll or destructor. Cancellation during worker waiting requests abort but
cannot await acknowledgement only when the owning bounded worker-wait future is
dropped. Cancelling a `Manager::graceful_shutdown` caller leaves that future in
the manager-owned terminal task, which still joins or aborts and joins workers.
Standalone `ReleaseQueue::shutdown` retains its best-effort behavior: cancelling
its wait leaves workers running.

`ShutdownReport::release_queue_drained` reports worker completion, and
`dropped_release_tasks` is a cumulative queue-lifetime snapshot of futures that
did not complete, including unstarted batch members. Guards dropped after `Force` may add
losses later. Neither a drained queue nor zero observed losses proves that every
provider teardown succeeded. Framework jobs return typed results; completed
provider errors are observed separately from abandoned jobs. `ResourceGuard::release().await` is
the explicit per-guard error checkpoint.

Queue messages, nested execution slots, and saturation rescue admission are bounded.
Rescue and nested dispatchers belong to the shutdown handle and are aborted/joined
with ordinary workers. A destroy batch occupies one queue message, owns its entries,
and, when built with `panic = "unwind"`, applies a separate panic/timeout boundary to
each member while continuing siblings. With `panic = "abort"`, a trusted in-process
plugin panic terminates the process before framework recovery or settlement can run.
The queue-message bound does not bound the size of a provider instance or an owned
batch, and the queue is not a durable cleanup log.

- **[L2-§11.4]** Resource lifecycle (acquire → use → release) is engine-owned. Async release is best-effort on crash; process-local queued jobs cannot be recovered by the next process. Authors must not assume "release ran" without an explicit checkpoint. External orphan recovery requires a separate durable/TTL strategy.
- **[L2-§13.3]** Acquire → use → release for Resource-backed steps must be attributable in durable journal or an operator-visible trace. Not only ephemeral logs. Seam: `ResourceEvent` variants emitted through the engine observability path.
- **[L1-§11.4]** For long-lived exclusive/external resources (locks, leased cloud instances), deployments need an external TTL / dead-man strategy; Nebula v1 does not provide an external lease arbiter.
- **Bulkhead isolation** — `ErrorKind::Backpressure` signals pool exhaustion; callers decide retry policy. Pool depletion does not cascade across topology boundaries.

## Non-goals

- Not a connection driver — resource implementations supply the actual client (sqlx pool, reqwest client, etc.); this crate owns the lifecycle wrapper.
- Not a retry pipeline — retry composes one layer up (action handler / engine activity / caller-supplied `nebula-resilience` pipeline). The manager-side `AcquireResilience` wrapper was removed; peer Rust pools (sqlx, deadpool, bb8) ship acquire-timeout only, retry above. Retry around outbound calls inside `create`/`check` uses `nebula-resilience` directly at the resource impl.
- Not a secret holder — credentials are populated into slot fields by the framework; secret material is managed by `nebula-credential`.
- Not an expression evaluator — resource `Config` comes from `nebula-schema`-validated parameters; expression resolution is `nebula-expression`'s job. `ResourceFactory::register` orchestrates the resolve→validate→register pipeline through its crate-private manager helper, but the evaluator itself stays out.

## Positioning

`nebula-resource` is `publish = false` — an internal workspace crate, not
published to crates.io. This section frames it honestly for the workspace
audience deciding whether to reach for it over a general-purpose pool crate
inside this repo; publishing it standalone is a separate, unmade owner
decision.

### Why this instead of deadpool / bb8 / sqlx's pool?

The workspace already depends on `tokio` throughout, so runtime-agnosticism
is not a design goal here — what those general-purpose pools don't give a
multi-tenant, credential-rotating workflow engine is:

| Capability | `nebula-resource` | deadpool | bb8 | sqlx (built-in pool) |
|------------|--------------------|----------|-----|------------------------|
| Credential-rotation fan-out + revoke fence (no TOCTOU window) | Yes — built-in, see [`credential-rotation.md`](docs/credential-rotation.md) | No | No | No |
| Hold-deadline leak watchdog (HikariCP `leakDetectionThreshold` lineage) | Yes — `Provider::max_hold_duration` + `HoldDeadlineExceeded` event | No | No | No |
| Calls stop while the backend is silent, and one at a time tries it | Yes — `RecoveryGate`, equal-jitter backoff | No | No | Partial (connection-level retry only) |
| Topology choice (Pooled / Resident / Bounded) + an open `Topology` trait for a fourth | Yes | Pool only | Pool only | Pool only |
| Typed, retryable `ErrorKind` taxonomy | Yes — see the `error` module's caller-action table | Partial (typed but not retry-classified) | Partial | Partial |
| Documented + tested cancel safety on every acquire path | Yes — see "Guarantees" in the crate-root rustdoc | Not documented as a contract | Not documented as a contract | Not documented as a contract |
| Scope-aware registry: create-once dedupe + hot config reload | Yes — `(key, scope, slot_identity)` dedupe, `reload_config` | No (one pool per `Pool` value you manage) | No | No |
| Runtime-agnostic (no forced `tokio` dependency) | No — `tokio`-only | Yes | Yes | Partial |
| Zero background tasks | No — maintenance reaper + release-queue workers | Yes | Yes | Partial |
| Published, versioned crate with an existing adapter ecosystem | No — `publish = false`, in-tree only | Yes | Yes | Yes |

### When NOT to use this crate

- **A standalone binary with no credential rotation and no multi-tenant
  scoping.** `deadpool`/`bb8` are lighter, published, and runtime-agnostic —
  reach for one of those instead of pulling in the engine's registry and
  event-bus machinery for a single always-on connection pool.
- **You need a published, externally-consumable crate today.** This crate is
  `publish = false` and its API still moves between minor releases
  (`frontier` maturity) — publishing it is an unmade decision, not a
  roadmap item you can currently depend on.
- **A pure DB-driver integration with no cross-cutting lifecycle needs.**
  `sqlx`'s built-in pool already handles connection-level retry and
  driver-specific health checks tightly coupled to its own query path;
  wrapping it in another pooling layer buys nothing unless you specifically
  need credential rotation, hold-deadline detection, or scope-aware dedupe.

## Maturity

See the `nebula-resource` row in the workspace [`docs/MATURITY.md`](../../docs/MATURITY.md).

- API stability: `frontier` — slot-binding pattern shipped; 3 topologies (`Pooled` / `Resident` / `Bounded`), `Manager`, `ReleaseQueue`, and `ResourceGuard` are the authoritative lifecycle surface; topology runtime variants are actively evolving.
- `#![forbid(unsafe_code)]` enforced, `#![deny(missing_docs)]` +
  `#![warn(missing_debug_implementations)]` active.
- Integration tests: shared-resource cross-workflow path is verified in `crates/engine/tests/resource_integration.rs::shared_resource::cross_workflow_resource_sharing`.
- Per-slot rotation fan-out: landed in this crate (`credential_fanout`, feature `rotation`) — see [`credential-rotation.md`](docs/credential-rotation.md).
- Credential suspension: a credential that turns `ReauthRequired` or blocks new use without a material change suspends every bound row (acquires fail with `CredentialUnavailable`, admitted leases observe closing, owners are kept) and reopens it when the same material is usable again at a newer use revision; a use revision that advanced unobserved readmits the row under a fresh generation — see "Same-material blocks" and "Use revision" in [`credential-rotation.md`](docs/credential-rotation.md).
- Strict per-acquire credential admission: a manager with a credential observer (the worker's) reads every bound credential's availability before each acquire and create — see "Strict per-acquire admission" in [`credential-rotation.md`](docs/credential-rotation.md).
- Known gaps: on an interim manager (no observer) suspension is cooperative and lands at the next stored-row activation or fan-out scan (30 s, sooner on a `ReauthRequired` event); on a strict one only an interval with no acquire, create, activation or scan at all goes unobserved, and a denial missed that way only affects new work. An acquire that waits for capacity after its read is not read again; the managed call facade reads per attempt. Readmission at the installed material with an advanced use revision admits later attempts on leases admitted before it (nothing closes them). Configurable read timeout/jitter, batched multi-slot reads, an interval profile (needs an ADR revising the per-acquire rule), letting activation skip its own head read on a strict manager, a bound from admission to egress, refunds of refused bookings, an opt-in runtime-owned re-preparation of a unit whose pin was superseded, and the composition-time rejection of an observer-less manager (the strict default) are follow-ups (see "What suspension does not cover" in [`credential-rotation.md`](docs/credential-rotation.md)).

## Related

- Canon: workspace canon doc — resource lifecycle contract (acquire/health/release; orphan drain), lifecycle visibility in journal/trace.
- Integration model: workspace integration-model doc, `nebula-resource` section.
- Siblings: `nebula-core` (`ResourceKey`, `ExecutionId`, `Dependencies`), `nebula-credential` (`CredentialGuard` populated by framework), `nebula-action` (`ResourceAction` trait, `ResourceProduces<R>` marker), `nebula-resilience` (acquire-path and outbound-call retry).

## Appendix

### Drain mechanism types (evicted from PRODUCT_CANON.md §11.4)

Cooperative process-local drain uses:

- `DrainTimeoutPolicy` — policy controlling how long a drain operation waits.
- `ReleaseQueue` (`src/release_queue/mod.rs`) — the queue of releases awaiting drain.

These types are L4 implementation detail — rename/refactor without canon revision.
The queue is not persisted and cannot drain a crashed process's work after restart.
External orphan recovery requires a durable recovery mechanism or a provider TTL.

### Topology reference

| Topology   | Use case                        | Instance model                                    |
|------------|---------------------------------|---------------------------------------------------|
| `Pooled`   | Databases (Postgres, Redis)     | N interchangeable instances with checkout/recycle |
| `Resident` | HTTP clients (`reqwest::Client`) | One retained instance, shared owning lease entries |
| `Bounded`  | License seats, serial device    | Concurrency cap, no warm pool (capped/exclusive/unbounded) |

Long-running workers (`Daemon`) and pull-based event subscriptions (`EventSource`) live in `nebula_engine::daemon`; this crate retains pool/SDK-client topologies only (canon §3.5).

#### Custom topologies (the open `Topology<R>` trait)

`Pooled` / `Resident` are not special — they are two `impl Topology<R>`s. An
author can supply a bespoke topology (a permit pool, an FFmpeg transcoder pool,
a sticky-session pool) by implementing the **entry-centric** `Topology<R>` trait
and pinning `type Topology = MyPool` on the resource. The contract is
**framework-driven, with a mandatory trusted-plugin lifecycle contract**: the framework owns the acquire
loop — the fenced `InstanceStore::checkout`, the stale-entry destroy, the
cancel-safe guard wrap, and the on-release return-or-destroy. The topology
supplies only thin R-aware hooks (`create_entry`, `entry_instance`,
`into_owned_instance`, `quiesce`, `accept`, `prepare`, `on_release`, `pools`,
`store_capacity`, `dispatch_credential_hook`, …). Hooks receive borrowed
framework stores: a read-only `StoreView` of the idle store and the
`RetainedStore` for long-lived roots. A custom topology may publish or retire retained roots only
through the latter and must keep opaque `RetainedId`s rather than hidden strong owners.
Every retained generation has its own lease fence, so a live lease blocks only
that generation; ready retired siblings remain independently drainable.
Only owners published into framework stores are accounted for. Cloning strong
aliases out of `RetainedLease`, or forgetting aliases/leases, violates the
contract; trusted in-process plugins are not isolated by the type system.
Built-in Resident keeps its current master in the store, but each guard owns an
`Arc` alias of it: a master displaced by a reload or recreate lives outside the
store until its last guard is released. Resident counts those generations
(`ResourceHealthSnapshot::live_instances`) and builds no successor past four
live masters. The store itself cannot
be cloned or publicly drained, and the topology writes **zero** terminal
destroy or revoke-fence code — those remain framework-owned for every topology,
built-in and custom alike. The async hooks
are plain `async fn` in trait (RPITIT) — do **not** annotate your
`impl Topology<R>` block with `#[async_trait]` (`Provider` still needs it;
`Topology` does not). A non-pooling
topology that carries credential slots must declare `handles_own_revoke` and
provide the corresponding revoke policy, such as `dispatch_credential_hook`
for a retained shared instance. Typed and resolved registration reject an
unsupported policy with a permanent error, including declared-but-unbound slots.

### Shared resource pattern

When multiple workflows acquire the same `Resource` impl at the same scope,
the manager deduplicates by `(key_of::<R>(), ScopeLevel, SlotIdentity)`. Config
`fingerprint()` participates in freshness/reload policy, not registry row
identity. Within one Resident row, concurrent leases share its current retained
runtime; initial creation is serialized, while recreation may create a successor.

This is the foundation of the "one bot, ten workflows" headline: a single
Telegram bot client serving many concurrent workflow nodes without
re-authenticating, re-warming connections, or contending for rate limits
across duplicate clients.

#### Telegram bot example

`rust,ignore`: `TelegramBot`, `bot_config`, and `build_workflow_resource_ctx`
are illustrative stand-ins, not real types in this crate — for a fully
compiling register→acquire example, see the doctest on `Manager::register`.

```rust,ignore
use std::sync::Arc;

use nebula_resource::{
    AcquireOptions, Manager, RegistrationSpec, Resident, ResidentConfig, ScopeLevel,
    dedup::SlotIdentity,
};

// One bot, registered once at organization scope through the single funnel.
let manager = Arc::new(Manager::new());
let bot = TelegramBot::new(/* construct from credentials */);
manager.register(RegistrationSpec {
    resource: bot,
    config: bot_config,
    scope: ScopeLevel::Organization(org_id),
    slot_identity: SlotIdentity::Unbound,
    topology: Resident::new(ResidentConfig::default()),
    recovery_gate: None,
    rate_limit: None,
})?;

// 10 workflows, each acquiring concurrently, all share the one client.
let mut handles = Vec::new();
for _ in 0..10 {
    let mgr = Arc::clone(&manager);
    handles.push(tokio::spawn(async move {
        let ctx = build_workflow_resource_ctx(org_id);
        mgr.acquire::<TelegramBot>(&ctx, &AcquireOptions::default()).await
    }));
}

// `Provider::create` was invoked exactly once; every acquirer holds a
// lease whose underlying `Arc` is pointer-equal to every other acquirer's.
```

Resident is the natural topology for a shared bot client; the same dedupe
guarantee applies to `Pooled` (one pool with N interchangeable instances).

Verification: see `crates/engine/tests/resource_integration.rs::shared_resource::cross_workflow_resource_sharing`
— 10 simulated workflows × 1 `TelegramBot` resource × Organization scope ⇒
exactly one `create` invocation, all 10 leases share the same `Arc`.

#### Invalidation triggers

- **Fingerprint change in `ResourceConfig`**. Calling `Manager::reload_config::<R>(new_config, &scope)` validates the new config, swaps it in, bumps the resource's `generation`, and emits `ResourceEvent::ConfigReloaded`. For `Pooled` topologies the pool's fingerprint atomic is updated so idle entries with the stale fingerprint are evicted on next acquire or release. `Resident` topologies rebuild the master with the new config on the next acquire; leases on the old master keep it alive until they are released, and while four masters are still leased the current one keeps serving its old config until leases drain. No-op reloads (same fingerprint) short-circuit to `ReloadOutcome::NoChange` without bumping the generation.
- **Different `key_of::<R>()`**. Two distinct `Resource` impls — even configured identically — register under separate registry rows. `acquire::<TelegramBot>` and `acquire::<AlternateBot>` produce independent runtimes and can be replaced or shut down independently.
- **Different `ScopeLevel`**. The same `Resource` impl registered at `Organization(A)` and `Organization(B)` produces two independent instances; the registry's scope-aware `find_by_scope` does an exact match first and falls back to `Global` only when no exact match exists. Per-scope reloads / shutdowns affect only the matching scope.
- **Manager shutdown**. `Manager::shutdown()` cancels the manager token; in-flight acquires drain via `graceful_shutdown` per canon §11.4. Cleanup stays open during handle drain. After shutdown, every acquire returns `ErrorKind::Cancelled`.
