# nebula-storage-port

The **storage port** for Nebula: object-safe repository traits, port-local
DTO rows, the plain-data `Scope` value type, `StorageError`, and the
`TransitionBatch` atomic unit-of-work. It also owns the object-safe,
owner-bound `CredentialPersistence` technical contract and its port-local
owner/selector/row/error values, plus the technical exact plan/worker-flavor
catalog contract.

## What this crate is

A pure contract crate (Core tier). It declares *what* storage must do; it
does **not** implement any backend.

- **No sqlx.** No database driver, no migrations, no connection pool. Those
  live in the adapter crate `nebula-storage`.
- **Object-safe traits.** Every repository trait is `#[async_trait]` and
  `dyn`-compatible, because the engine/api consume storage as
  `Arc<dyn …>`. The per-call boxed-future allocation is noise next to the
  network/disk I/O every port call bottoms out in.
- **Port-local DTOs.** Row/record types are defined here and depend only on
  `serde_json::Value` — never on `ActionResult` or any higher-tier type
  (prevents a Core-tier dependency inversion).
- **Closed tenant-membership writes.** Organization and workspace roles use
  separate closed enums. Organization mutations preserve at least one owner or
  administrator inside the backend's cross-replica critical section, while
  workspace mutations require the exact live parent organization. Authorization
  reads return both roles from one logical snapshot and reject malformed roles.
  Workspace ids are unique across organizations, and every workspace grant
  names its organization and depends on the principal's organization grant.
- **Durable shared-resource fanout.** Exact scoped resource identities resolve
  independently of author-facing rows. Bounded subscription reconciliation,
  source fencing, exact event replay, delivery claims, and delivery-keyed
  execution-start handoff recovery are separate object-safe roles. Event
  acceptance persists backend time and source-generation provenance while
  occurrence deduplication remains independent of lease generation.
- **Exact plan/flavor catalog.** `PlanFlavorCatalog` loads only a caller-pinned
  typed plan/flavor pair. `PlanFlavorCatalogWriter` owns immutable insertion
  only; `PlanFlavorCatalogAdmin` owns drain and guarded deletion. Runtime
  readers and contract installers receive no destructive lifecycle capability.
  The port stores non-empty opaque recorded-form bytes and never decodes
  plugin-owned descriptors.
- **Atomic execution materialization.** `StartAcceptanceStore::materialize_start`
  accepts a complete initial execution, Start command, and bounded contract bundle.
  Optional idempotency reservations replay before new catalog admission. Execution,
  command, bundle, reservation, and live references commit together. An unkeyed retry
  retains its original execution ID and full attempt; commit acknowledgement loss
  is explicitly `OutcomeUnknown`. Stored bundles survive terminal reference release.
  The runtime validates full domain integrity and authorization before this seam.
  Trigger-origin starts use the same transaction and a scoped trigger/event
  key. Their natural-key replay returns the original execution regardless of
  later payload changes, independently of caller keys.
- **Exact control routing.** `ControlQueue::claim_pending_for_flavor` matches the
  retained execution reference and execution scope before applying the batch limit.
  Unpinned and incompatible commands remain pending. An interrupt (`Cancel`, `Terminate`)
  is the exception: a worker of any flavor claims it. Draining catalogs and released
  terminal references remain routable for retained work and duplicate delivery.
- **Atomic Control Start handoff.** `ExecutionTurnHandoff::accept_control_start`
  rechecks the scoped Start claim, exact retained flavor and execution version,
  then completes the command and acquires the execution lease in one transaction.
  A lost commit acknowledgement grants no execution authority. Rejected claims,
  version conflicts and live-owner contention leave both rows unchanged.
- **Accepted-turn recovery.** Both dispatch handoffs retain an execution-owned
  acceptance marker independently of queue retention. Exact-flavor discovery
  advances a bounded cursor past live leases; runtime checks execution eligibility
  and its exact contract before a fresh atomic recovery grant. Marker and lease
  generations advance together. Historical leases and completed queue rows are
  never backfilled into acceptance: guarantees start with marker-writing acceptors.
  Older acceptors must be quiesced or their work reconciled through its runtime owner.
- **Execution-fenced operation ledger.** Prepare and outcome writes validate the
  execution's current live lease atomically, including idempotent recommits.
  Attempt counters record provenance and grant no authority. Natural occurrence
  reads recover a preparation whose slot identity was never acknowledged.
  Privileged adjudication serializes under the same execution owner and retains
  its audit evidence; it remains a separate capability from ordinary effect calls.
- **Fenced, version-bound iteration checkpoints.** `CheckpointStore` loads and
  saves one `IterationCheckpoint` per `IterationCheckpointKey` (tenant, execution,
  node, action key, canonical action version): the next iteration (1..=10 000),
  canonical state bytes (≤ 1 MiB) with their SHA-256, the resume delay, the
  attested ledger-position count and provenance (attempt and fencing generation,
  backend write time). A save runs under the same execution fence as the operation
  ledger: insert, replace a lower iteration, `AlreadyRecorded` for an exact
  recommit (same iteration and digest), `Conflict` for other state at the same
  iteration, `Regressed` for a lower one. Loads take no fence; a row of another
  tenant, action or version is indistinguishable from none. The port does not hash;
  `Debug` prints the state's length and digest only, and every
  `IterationCheckpointError` is payload-free. Credentials never belong in the state:
  it is stored unencrypted.
- **Bounded effect protocol.** `OperationLedger::advance` grants explicit invocation
  and read-only query attempts under persisted policy limits and backend-clock
  deadlines. Only calls that may have crossed the provider boundary spend the
  invocation budget or start the recovery and stable-key windows; calls proven
  `BeforeBoundary` are counted separately (`not_crossed`) and bounded only by
  `OperationProtocolRecord::GRANT_CEILING`. Lost grant acknowledgements never reconstruct egress authority from
  reads. Exact outcome bytes, integrity digest, terminal state and owner journal
  commit atomically. Legacy ledger rows remain readable without invocation authority.
- **Many effects per node.** A node may own many slots, one per occurrence label
  (`node-effect/v1`, `unit/v1/<resource>/<contract>/#3`, ...). Labels are 1..=512
  bytes of visible ASCII; adapters reject any other label with
  `OperationLedgerError::InvalidOccurrence` before durable access.
  `OperationLedger::read_occurrences` lists every slot of one node — label and
  record, ordered by backend preparation time then label bytes — so the node's
  owner can drain slots whose acknowledgement it never saw.
- **Durable provider idempotency key.** `EffectSlotBinding::provider_key` carries an
  optional opaque, secret-free `ProviderIdempotencyKey` (1..=64 base64url bytes,
  typically a SHA-256 digest). It is recorded in the prepare transaction, returned
  on `PreparedOperation`/`OperationRecord` so a resumed owner reads it back instead
  of recomputing it, and is part of the prepare identity: a different key, or a key
  present on one side only, is `OperationMismatch` with no durable change. It is
  never part of the natural key and never contains an attempt number — a retry must
  reuse the key.
- **Described effects.** `EffectSlotBinding::effect` carries an optional
  `DescribedEffect`: operation, version and `EffectPlace` (resource, credential ids,
  configuration fingerprint), with an optional `SealedRequest`. It is recorded by the
  first preparation, never part of the natural key or the prepare identity, and read
  back by `OperationLedger::read_effect`. The write that records a known answer erases
  the request and leaves the description. The port has no plaintext form of a request:
  the owner seals it through `RequestVault` for one `RequestAddress` before `prepare`.
- **Plain-data `Scope`.** `Scope { workspace_id, org_id }` is a value type
  with no policy. Resolving a `Scope` from a principal and enforcing
  cross-tenant denial for general Scope-taking stores is the job of
  `nebula-tenancy`. Credential persistence is the deliberate exception: every
  operation is directly bound to a mandatory `CredentialOwner` /
  `CredentialSelector`, while actor authorization happens above this port.
- **Technical, not branded.** These contracts are used directly by trusted
  workspace crates and first-party composition roots. They are not a supported
  integration surface; downstream authors depend on `nebula-sdk`.

## Layering

```text
engine / credential / api / apps ──depends on──▶ nebula-storage-port
                                                    ▲
nebula-storage (SQLite/Postgres + internal reference) ──implements──┘
nebula-tenancy (general Scope-taking decorators)      ──wraps───────┘
```

First-party deployment composition belongs under `apps/`. `nebula-api` is a
technical HTTP boundary, while tests may assemble reference adapters directly.
Credential persistence is not wrapped by tenancy; its selectors are mandatory
data but do not confer authority.

Revision-reference mutation is deliberately absent from the public catalog
roles. Live execution and rollback-window references belong to runtime
control and must be changed inside the same backend transaction as their
owning execution transition. Exposing standalone retain/release calls here
would make that atomicity optional. A Draining revision remains exactly
loadable by already-retained executions while rejecting new references;
guarded deletion is implemented by storage adapters from authoritative
reference rows, never mutable counters.

Credential writes are explicit `create`, version-fenced `replace`, and
version-fenced `tombstone` intents. The selector owns a typed global
`CredentialId`; terminal state is structural and cannot carry live-only data.
Generic overwrite and physical-delete operations are not part of the port.
Refresh-retry admission is also structural aggregate state: it is never stored
in user metadata or conflated with refresh-claim TTL. Replacements carry an
outer `CredentialMaterialTransition`: `Preserve { refresh_retry }` retains the
backend-owned material epoch while applying one explicit
preserve/clear/permanent/timed gate transition; `Advance` increments the epoch
and unconditionally clears the old gate. Backends initialize creates and
migrated rows at `CredentialMaterialEpoch::MIN`, reject epoch overflow
fail-closed, and evaluate timed gates against their authoritative clock.
`refresh_retry_snapshot` returns credential version, material epoch,
reauthentication state, and admission decision from one backend read; callers
must not reconstruct it from separate reads.
`Never` means “never retry this credential-material epoch”: an explicit
material replacement/reconnect or durable reauthentication decision uses
`Advance`, invalidates stale same-epoch finalizers, and clears the gate.
Reauthentication additionally blocks resolution through its own flag. The ban
is not global to the credential identity.

## Contract pointer

The architectural contract this crate satisfies is recorded in ADR-0072
(storage spec-16 port / adapter / tenancy), kept in the maintainers' private design vault.
