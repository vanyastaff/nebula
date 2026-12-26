---
name: nebula-storage
role: Storage Port (Repository Implementations + CAS + Outbox)
status: partial
last-reviewed: 2026-07-27
canon-invariants: [L2-11.1, L2-11.3, L2-11.5, L2-12.2, L2-12.3]
related: [nebula-execution, nebula-engine, nebula-core, nebula-error]
---

# nebula-storage

## Purpose

A durable workflow engine needs a persistence seam that the engine and API can drive without
coupling to a specific database. More critically, it needs a place where optimistic CAS state
transitions, journal appends, and outbox writes can share the same logical operation — the
"two truths" anti-pattern (canon §14) forbids splitting those writes across separate
transactions. `nebula-storage` is that seam: it implements the spec-16 storage port for
execution state, workflow definitions and versions, the append-only journal, idempotency keys,
checkpoints, leases, identity stores, owner-bound credential persistence, and the durable
control-queue outbox. It provides exact plan/worker-flavor catalogs and reference-state models
for SQLite and PostgreSQL. InMemory implementations remain internal
test/reference/conformance adapters only.

## Role

*Storage Port.* Implements the object-safe `nebula-storage-port` traits with Optimistic
Concurrency Control (DDIA ch 7) on `ExecutionStore::commit` and a Transactional Outbox (EIP
"Guaranteed Delivery", DDIA ch 11) via `TransitionBatch` + `ControlQueue`. Provides the
single persistence layer the knife scenario (canon §13) exercises end-to-end.

## Public API

The contract is the spec-16 storage **port** in `nebula-storage-port`
(`ExecutionStore` + the atomic `TransitionBatch`, `ExecutionJournalReader`,
`NodeResultStore`, `CheckpointStore`, `IdempotencyGuard`,
`WorkflowStore` / `WorkflowVersionStore`,
`ControlQueue`, `WebhookActivationStore`, `RefreshClaimStore`, and the
identity-zoo stores; owner-bound `CredentialPersistence`; `StorageError`;
the plain-data `Scope`). This crate
provides the adapters:

- `inmem::*` — internal test/reference/conformance adapters and the loom probe;
  not a supported deployment backend. `InMemoryIdentityDirectory` is the
  composition root for organization, workspace, and membership projections
  that must share one snapshot lock.
- Tenant-membership adapters expose only guarded organization writes and
  parent-qualified workspace writes. PostgreSQL serializes organization
  lockout checks with an organization-row lock; SQLite uses `BEGIN IMMEDIATE`;
  the in-memory reference uses the directory's shared mutex. All three reject
  unknown persisted roles. Workspace ids are globally unique; grants remain
  qualified by their owning organization.
- `InMemoryPlanFlavorCatalog` — component/reference adapter over the execution
  store's shared lock. Exact immutable load, drain, guarded delete, reference
  mutation, and row-derived blockers mirror the SQLite and PostgreSQL
  deployment adapters and their three-backend conformance suite.
- `sqlite::*` (feature `sqlite`) — single-writer-correct adapters over a
  canonical ordered catalog. `init_schema` performs catalog-only bootstrap and
  admission for file, `:memory:`, and test pools; it does not inspect
  credential semantics.
- `postgres::*` (feature `postgres`) — production multi-process adapters
  (real tx + `FOR UPDATE SKIP LOCKED`) over the same canonical catalog;
  `init_schema` is the catalog-only deployment/bootstrap seam.
- `auth::*` + `auth::{postgres,sqlite}::*` (matching backend feature) — Plane-A account
  persistence outside the port contract (users, sessions, PATs, OAuth state,
  external identities, MFA enrollment): traits and rows in `auth`, deployment
  implementations in `auth::postgres` and `auth::sqlite`.
- `auth::AccountLifecycle` owns atomic password signup, email verification and
  password reset on the deployment database. API policy prepares hashes and
  tokens, then delivers email after commit. `PatRepo::revoke_for_principal`
  binds token ownership and idempotent revocation in one storage operation.
- `auth::AuthPersistence` assembles the account repositories and identity codec
  from one deployment pool. API policy consumes these object-safe roles; it
  neither chooses SQL drivers nor constructs individual repositories. Startup
  admission and identity-secret convergence remain explicit application stages.
- SQLite auth requires `sqlite::DeploymentPool`: the same pool supplies all
  stores, and its release callback restores the ordinary busy timeout even
  after a cancelled OAuth admission. Schema admission is still explicit.
  `auth::sqlite::admit_identity_secrets` authenticates active and pending factors
  and atomically rotates explicitly configured old-key envelopes before auth is
  exposed. It does not adopt plaintext or silently skip unreadable factors.
- `http_idempotency::*` — the API's idempotent-replay response cache
  (`IdempotencyStoreRepo`, `PgHttpIdempotencyStore`); distinct from the
  port's per-attempt `IdempotencyGuard`.
- `auth::postgres::PgOAuthLoginFinalizer` and `auth::sqlite::SqliteOAuthLoginFinalizer` plus the
  `auth::OAuthLoginFinalize*` command/outcome types — the technical,
  storage-owned Plane-A completion seam. Each call receives already-verified
  identity inputs and performs no provider network I/O. An existing
  `(provider, subject)` link is authoritative; same-subject races converge
  internally. For a new subject, an unused verified email may create a new
  OAuth-only user, while an email owned by another account rolls back with
  `AccountLinkRequired` and never auto-links. The finalizer atomically records
  either user/link/session or, for an MFA-enabled linked user, an opaque
  challenge plus MFA-required outcome with no session. Provider codes and
  tokens never enter this contract.
- Plane-A OAuth-state admission has a hard bound of 10,000 live rows per shared
  SQLite or PostgreSQL deployment. Capacity check plus insert is one fail-closed admission
  operation; a full or contended gate returns the capacity outcome used by the
  API's 429 response and writes no state. The Memory backend enforces the same
  numerical bound process-locally in `nebula-api`.
- `auth::MfaEnrollmentRepo` and its SQLite/PostgreSQL adapters own the Plane-A MFA
  replacement boundary. One expiring candidate exists per user, separate from
  the active factor. Start replaces only that candidate; confirmation consumes
  the exact live candidate and installs it atomically, so replay/concurrent
  losers cannot disable or overwrite active MFA. Secret bytes remain an opaque
  envelope at this contract.
- Browser-session repositories accept the one-time presented cookie separately
  from `SessionDraft` and persist only
  `SHA-256("nebula:plane-a:session-cookie:v1\\0" || token)`. The identity baseline
  stores digests rather than bearer cookies.
- `auth::identity_secret::IdentitySecretCodec` stores active and pending TOTP seeds
  as `EncryptedData` v1 AES-256-GCM envelopes. AAD binds the exact 16-byte user
  id plus a distinct active/pending purpose, so promotion must decrypt the
  verified candidate and re-seal it; copying ciphertext between columns cannot
  grant authority. The codec and credential encryption consume one atomic
  `KeyProvider::current()` snapshot (`key_id` + key) so a live KMS rotation
  cannot pair metadata from one generation with bytes from another.
- The same codec seals each Plane-A OAuth PKCE `code_verifier` before it reaches
  `oauth_states.code_verifier_envelope`, with AAD binding the provider and
  state, so a database read alone does not yield a verifier and an envelope
  moved to another row does not open. A row seals under the current key and
  opens under the current or any configured legacy key; it is never re-sealed,
  because it lives only for the state TTL.
- `auth::postgres::PgIdentitySecretMigrator` is a startup data migrator, not a schema
  migrator: identity DDL stays in `0001_identity.sql`. It uses a cancellation-
  safe retired advisory-lock connection, bounded reads, equality-guarded CAS,
  user-version fencing, explicit old-key rotation, and repeated verification;
  the Postgres auth backend is not exposed until convergence succeeds.
- `StorageError` — re-exported from `nebula-storage-port`; `sqlx` failures are
  classified once, value-free, in `sql_error`. The shared resource-runtime policy
  preserves identity conflicts, missing parents and uncertain commit outcomes;
  it delegates driver and row-decoding errors to that common classification.

The paired credential baseline `0006_credentials.sql` makes owner identity,
structural live/tombstoned state, incident identity, the closed refresh-retry
gate and backend-authored epochs database invariants. Creates start at
`CredentialMaterialEpoch::MIN` with a clear gate. Every
replacement carries an outer `CredentialMaterialTransition`:
`Preserve { refresh_retry }` retains the epoch while applying an explicit
preserve/clear/permanent/timed gate transition; `Advance` increments the epoch
and unconditionally clears the old gate. Epoch overflow fails closed.
Tombstones clear the gate. Timed deadlines and admission use the authoritative
backend clock (`clock_timestamp()` after PostgreSQL lock waits; microsecond UTC
samples in SQLite), and remaining delays are rounded up to bounded whole
seconds. Unknown mode, phase, kind, or diagnostic encodings fail closed as
corrupt records. A permanent (`Never`) gate is scoped to the current
credential-material epoch, not the credential identity. Reauthentication
and material replacement/reconnect both use `Advance`; reauthentication also
blocks through its durable flag.
`refresh_retry_snapshot` reads version, material epoch, reauthentication state,
gate, and backend clock in one statement/snapshot so rechecks cannot combine
observations from different aggregate versions. The gate and epoch never enter
user metadata.

Since the material reshape, `Advance` carries a `MaterialUpdate`: only
`Replace(CredentialMaterial)` writes the material columns (`data`,
`state_kind`, `state_version`, `expires_at`); `Advance { Unchanged }` and
`Preserve` leave them byte-identical, and `EncryptionLayer` seals only new
material, so lazy key rotation happens on material writes alone.

The credential admission epoch (the use revision) starts at 1. It advances
in the same transaction as every write that
closes use — replacement under `Advance` or with a `reauth_required` change,
a won revoke claim, `mark_sentinel`, and threshold escalation — and never
moves `version` or `updated_at`. Every status projection reports it in
`CredentialOperationStatus::Open`; overflow fails closed. Inserts supply the
epoch explicitly on both backends.

The execution baseline `0004_executions.sql` defines
SQLite/PostgreSQL tables for immutable worker-flavor and executable-plan
records plus exact per-execution revision references. The database enforces
closed lifecycle/format/reference-state shapes, exact byte lengths, canonical
execution IDs, restrictive foreign keys, and row-derived blocker indexes.
Adapters verify the immutable payload identity; SQL constraints alone do not
prove that an ID hashes its payload or provide exactly-once remote effects.

Credential adapters are constructible only through their ready-store
constructors. Those constructors hold a backend-appropriate serialized setup
guard across read-only schema admission, canonical migration, and postflight;
unsupported or forged migration ledgers fail unchanged. Pool-taking
constructors also perform admission. Stored records are checked by fail-closed
decoders; startup does not scan all credential rows. Runtime authority comes only from the mandatory typed
selector and owner column; metadata never grants access.
`SqliteCredentialPersistence::refresh_claim_repo()` and
`PgCredentialPersistence::refresh_claim_repo()` are the curated composition
seams for durable refresh coordination. Each clones its admitted private pool
without exposing raw SQL authority, so credential rows, claim poison, and
sentinel evidence share one backend-specific schema lifecycle and database.

Execution / workflow persistence goes through the port adapters; the
legacy `ExecutionRepo` / `WorkflowRepo` / `Pg*Repo` surface and the
never-implemented spec-16 trait placeholders were deleted (ADR-0072).

Credential coordination — durable refresh claim (П2 / ADR-0041):

- `credential::refresh_claim::RefreshClaimRepo` — owner-qualified cross-replica claim seam for the engine's
  two-tier `RefreshCoordinator` (L1 in-process coalescer + L2 durable claim). Provides
  CAS-based `try_claim` (one acquirer wins under contention), `heartbeat` (TTL extension
  validated against `ClaimToken` generation), idempotent `release`, and `mark_sentinel`.
- `RefreshClaimReclaimer` is the separate aggregate-writing role. Its `reclaim_stuck` operation
  deletes expired Normal rows. For an expired in-flight row, one transaction records the incident,
  evaluates the configured N-in-window threshold, and, on escalation, advances the live
  credential revision, material epoch, and admission epoch, clears its retry gate, and sets
  `reauth_required`. A won revoke claim and `mark_sentinel` also advance the admission epoch
  in their own transaction.
  The poisoned claim remains until owner-qualified adjudication. Repeated requests and sweeps
  against one claim count once; N is an escalation threshold, never a provider retry budget.
  Incident time and the rolling-window decision use the
  database clock rather than replica wall clocks, per sub-spec
  credential refresh coordination design (design records are maintained in the maintainers' private design vault, not in this public repository)
  §3.4-§3.6.
- `RefreshClaim`, `ClaimAttempt`, `ClaimToken`, `RepoError`, `HeartbeatError`,
  `ExpiredClaim`, `SentinelState`, `ReplicaId` — DTO surface re-exported at
  `nebula_storage::{RefreshClaim, ClaimAttempt, ClaimToken, …}`.
- `InMemoryRefreshClaimRepo` — internal reference implementation for tests and
  conformance; not a supported single-replica deployment backend.
- Feature `sqlite` adds `SqliteRefreshClaimRepo` (default local backend) and feature `postgres`
  adds `PgRefreshClaimRepo` (production multi-replica backend), both over
  `credential_refresh_claims` and `credential_refresh_incidents` of
  `0006_credentials.sql`: a claim and its incidents belong to their credential (keyed by its
  workspace's `org_id`, `workspace_id`) and cascade with it; an incident is keyed by the claim
  UUID. An archived credential can be neither claimed nor carried across the provider boundary.

## Contract

- **[L2-§11.1]** `ExecutionStore::commit` is the **single source of truth** for execution
  state. Applies CAS on `version` and gates every transition with the lease `FencingToken`.
  If persistence is unavailable, the operation fails — it does not silently mutate in-memory
  state. Seam: `crates/storage-port/src/store/execution.rs`.

- **[L2-§11.3]** Idempotency enforcement lives here via the port `IdempotencyGuard`.
  Marks are keyed structurally by organization, workspace, execution, node and attempt;
  the adapter includes scope so callers cannot share marks across
  tenants. This is a local replay/dedup oracle only: it is not atomic with a remote provider,
  cannot tell whether an external effect committed, and does not establish single-effect or
  exactly-once semantics. The effect ledger is a separate runtime-control contract:
  storage mints an `EffectSlotId` per intended occurrence and binds its fingerprint to a stable
  runtime-minted `OperationId`; same-slot mismatch is `OperationMismatch` with no durable delta,
  while distinct slots remain distinct. Only a pinned stable-key destination may make bounded
  effect-call re-invocations of that same `Prepared` operation and `OperationId` while its
  guarantee remains valid; reconciliation is read-only. Only calls that may have crossed the
  provider boundary spend `max_invocations`, and the recovery and stable-key windows bind only
  after the first such call: a call recorded `BeforeBoundary` is counted in `not_crossed`, so a
  slot that never crossed stays grantable at any age, up to `GRANT_CEILING` (10 000) total
  grants, whose refusal is `RecoveryExhausted` with no state change. Exhaustion or expiry
  records `OutcomeUnknown`, after which no effecting call may repeat. `AcknowledgementUnknown` applies to
  prepare and outcome database commits: prepare uncertainty forbids provider invocation until
  database-only reconciliation confirms the exact durable prepared record and ID; outcome
  uncertainty permits only ledger reads and exact frozen-evidence recommit. All three
  adapters persist finite invocation/query budgets, backend-clock deadlines and immutable
  outcome evidence with the execution owner's journal. A legacy ledger row or unexplained
  outstanding invocation cannot grant another effect call. This storage protocol does not
  establish provider-side atomicity; runtime capability enforcement and adapter guarantees
  remain required. Seams: `crates/storage-port/src/store/idempotency.rs` and
  `crates/storage-port/src/store/operation_ledger.rs`.
  One node may prepare many slots under distinct occurrence labels (visible ASCII,
  at most 512 bytes, rejected before durable access otherwise); `read_occurrences`
  lists a node's slots in one snapshot, ordered by backend preparation time then
  label bytes (PostgreSQL pins `COLLATE "C"`). An optional `ProviderIdempotencyKey` is
  stored inside the existing `operation_protocol_records` JSON of the prepare
  transaction — omitted when absent, so keyless records keep their bytes and no
  migration is needed — and participates in the prepare identity check. The shared
  oracle `tests/support/operation_ledger_oracle.rs` proves both for all three adapters.
  A slot can describe its effect (`0019_operation_ledger_effect.sql`): operation, version and
  place, and in `open_request` the sealed canonical request. `write_state` erases the request
  in the update that records success, failure or an adjudication, and a `CHECK` refuses an
  answered row that still holds one; an unknown outcome keeps it. The adapters see only the
  envelope. `request_vault::KeyringRequestVault` makes it: AES-256-GCM under a subkey that
  HKDF-SHA256 derives from the platform key and the whole address of the request (tenant,
  execution, node, occurrence, operation, version, place), with the address authenticated too,
  so an envelope opens at its own slot only. It seals under `NEBULA_CRED_MASTER_KEY` and opens
  under the legacy keys as well.

- **[L2-§11.5]** `TransitionBatch::journal` backs the durable `execution_journal`
  (append-only, replayable) and is committed with the state transition. No production caller
  fills the batch's journal rows yet (#1013). `CheckpointStore` holds the **fenced iteration checkpoints** of journaled
  stateful actions (`0004_executions.sql`, `iteration_checkpoints`): one row per tenant,
  execution, node, action key and action version, saved in one transaction under the
  execution fence the operation ledger shares (`execution_fence`), monotone (a lower
  iteration never replaces a higher one; an equal one must carry the same state digest),
  cascading with its execution. A lost row only costs replaying from iteration 0 — the
  operation ledger stays the authority on effects, and the engine cross-checks every resume
  against it. Adapters: `InMemoryCheckpointStore::new(&InMemoryExecutionStore)`,
  `SqliteCheckpointStore`, `PgCheckpointStore`; oracle
  `tests/support/iteration_checkpoint_oracle.rs`. Seams:
  `crates/storage-port/src/batch.rs` and `crates/storage-port/src/store/checkpoint.rs`.

- **[ADR-0009]** Resume-persistence schema foundation. `NodeResultStore::set_workflow_input` /
  `get_workflow_input` (`crates/storage-port/src/store/node_result.rs`) persist the workflow
  trigger payload alongside the execution row
  (issue #311). `save_node_result` / `load_node_result` / `load_all_results` persist the full
  `ActionResult<Value>` variant per node attempt (issue #299) so resume can replay edge
  decisions through `evaluate_edge` (foundation for #324, #336). `NodeResultRecord` carries a
  `schema_version`; an unknown version is refused on save and surfaces on load as
  `StorageError::UnknownSchemaVersion` rather than a silent fall-back. The deployment
  adapters `SqliteNodeResultStore` / `PgNodeResultStore` keep the three slots in
  `node_outputs`, `node_results` and `workflow_inputs` (`0013_node_results.sql`), children
  of their execution row that cascade with it; a save for an execution the database does
  not hold is `NotFound`. `InMemoryNodeResultStore` is the reference model; oracle
  `tests/support/node_result_oracle.rs`. Engine consumers land in downstream chips
  B2 / B3 / B4.

- **[L2-§12.2]** The `execution_control_queue` outbox is written in the **same logical
  operation** as the state transition it accompanies. Cancel signals must be enqueued atomically
  with the `cancelling` transition. A handler that transitions state without enqueueing, or
  enqueues without transitioning, violates this invariant.

- **[L2-§12.3]** The default local storage path is **SQLite** (file or `sqlite::memory:`).
  In-process tests open `sqlite::memory:` through the same `init_schema` catalog path.
  The `inmem` adapters are the reference/conformance model, not a deployment backend.

- **[ADR-0041 / sub-spec §3]** `RefreshClaimRepo::try_claim` MUST be atomic under
  contention — exactly one of N concurrent acquirers across N replicas wins. Implementations
  achieve this via a CAS-shaped `INSERT … ON CONFLICT DO UPDATE WHERE expires_at < now()
  AND sentinel = Normal` predicate (Postgres + SQLite) or a per-key `parking_lot::Mutex`
  guarded `HashMap` swap (in-memory). An expired `RefreshInFlight` row is a durable
  `OutcomeUnknown`: `try_claim` must never reset it or start provider egress. `heartbeat` and
  `mark_sentinel` MUST validate the unexpired `ClaimToken`. `reclaim_stuck` atomically records
  the poisoned generation's sentinel event exactly once while retaining the row; only expired
  Normal rows are deleted. Event deduplication is keyed by the claim UUID, never by a reusable
  generation, holder, or timestamp. Explicit owner-qualified reconciliation is the sole path that
  may clear poison. Seam: `crates/storage/src/credential/refresh_claim/`.

## Non-goals

- Not the execution state machine — see `nebula-execution` (state types, transition legality).
- Not the engine orchestrator — see `nebula-engine` (drives the port `ExecutionStore`).
- Not an action dispatcher — see `nebula-runtime`.

## Maturity

See `docs/MATURITY.md` row for `nebula-storage`.

- API stability: `stable` — the single architecture is the spec-16
  storage **port** (`nebula-storage-port`), implemented here for
  InMemory + SQLite + Postgres and rewired through `engine` / `api`
  (ADR-0072). The legacy `ExecutionRepo` / `WorkflowRepo` dual layer was
  deleted.
- Exact plan/flavor retention has adapters and transaction conformance for
  InMemory, SQLite, and PostgreSQL. `StartAcceptanceStore::materialize_start`
  atomically admits the exact pair and persists execution state, Start command,
  immutable contract bundle, and live reference, with optional keyed replay.
  Terminal transitions release the live reference while retaining the bundle.
  Storage checks relational identities and the fresh execution envelope;
  runtime owns full bundle integrity and authenticated start admission.
- Lease fencing is **enforced**: `acquire_lease` returns a monotone
  `FencingToken` that gates every committed `TransitionBatch`, so a
  superseded holder is rejected even on a matching CAS version (the
  zombie-runner hole; ADR-0072). Verified by
  `crates/engine/tests/lease_takeover.rs`, the lease-handoff loom probe
  at `crates/storage-loom-probe/src/lease_handoff.rs`, and the
  conformance matrix's lease cases.
- The `auth::*` and `http_idempotency::*` surfaces (Plane-A accounts and
  the API replay cache) keep live consumers (the API auth backend and
  idempotency middleware) and is outside the port contract by design.
- PostgreSQL runtime evidence requires a live disposable database. Use
  `NEBULA_REQUIRE_POSTGRES=1` for strict backend suites and report which cases
  actually ran; a skipped PostgreSQL case is not runtime verification.
- The PostgreSQL OAuth finalizer additionally has a real-Postgres concurrency
  and rollback suite covering same-subject convergence, shared-email
  `AccountLinkRequired`, different-email creation, existing/soft-deleted/
  malformed links, MFA challenge-without-session, and session-insert rollback.
  This verifies the narrow finalizer transaction; it does not merge the earlier
  atomic state consume or provider egress into that transaction and does not
  change the broader adapter verification claim.

## Database migrations

Migrations live in two per-backend trees: `migrations/postgres/` and
`migrations/sqlite/` (logically identical tables; dialect types differ).
There is no flat top-level migration tree.

Every setup path, including `init_schema`, credential readiness, test pools,
and `:memory:` SQLite, embeds and runs the exact ordered migration tree for its
backend. There is no independently maintained schema snapshot. General
`init_schema` admits only catalog facts: a genuinely empty database or an exact,
successful SQLx-checksummed prefix of the embedded catalog. It then applies pending
migrations and verifies the resulting head. Failed, reordered, unknown or modified
ledger rows and non-empty unledgered databases fail closed before migration.
Credential constructors use the same admission; startup does not scan credential
rows or offer ledger adoption.

The baseline contains eight paired files in dependency order: `0001_identity.sql`,
`0002_tenancy.sql`, `0003_workflows.sql`, `0004_executions.sql`, `0005_dispatch.sql`,
`0006_credentials.sql`, `0007_resources.sql`, and `0008_platform.sql`. Runtime control
belongs to execution and dispatch rather than a separate migration. Prior development
catalogs are incompatible: recreate disposable development databases. There is no
automatic conversion or data-preserving upgrade from that discarded history.

The executable head test compares the catalog with `migration_catalog::REVIEWED_HEAD`.
Review admission and aggregate invariants before advancing that value. Future released
migrations append to the catalog; their SQL remains checksum-immutable. Schema naming,
types, ownership and backend exceptions are defined in [database-standard](docs/database-standard.md).

Resource event acceptance snapshots Active
subscriptions into deliveries in one transaction. A Delivered completion creates
the delivery-keyed execution-start handoff in that same transaction; future engine
consumers recover it through the bounded handoff claim port.

Migration `0007_resources.sql` defines the resource aggregate on the database
standard: `resources` (stored definitions) and `shared_resources` belong to their
workspace (`ON DELETE CASCADE`; creating either requires a live workspace);
`resource_status_snapshots` belong to their stored resource (publishing requires it live,
an archived resource has no live status), with why a row failed since migration 0018,
and `resource_status_heartbeats` are the publishing workers' leases; `resource_subscriptions`, `resource_source_leases`,
`resource_events`, `resource_deliveries` and `resource_execution_handoffs` cascade from
their shared resource. An occurrence is unique per resource in the schema; a shared
resource's identity exceeds a B-tree key, so its uniqueness stays the adapter's,
serialized on the identity digest.

PostgreSQL setup holds the established database/schema-scoped advisory lock
through preflight, migration, and postflight on one retired session. SQLite
uses the shared Nebula file lock or process-wide memory guard and verifies
foreign-key enforcement. An empty-path multi-connection SQLite pool is accepted
only when a held second connection proves the same migration head and
foreign-key state (a named shared-cache database); otherwise setup rejects it.
PostgreSQL advisory-lock acquisition and explicit release each have a five-second
deadline. Migration duration is governed by the caller lifecycle and the
operator's PostgreSQL `statement_timeout`; this crate does not impose a hidden
whole-upgrade deadline that could repeatedly roll back a legitimate large
migration.

`task db:migrate` runs the server-owned `nebula-db-migrate` operator. It first
uses catalog admission and returns schema rejection or backend failure without an
alternate upgrade path. Unknown history remains rejected and diagnostics are redacted. The non-destructive task
never invokes raw `sqlx migrate run`.

`task db:reset` **drops and recreates the database** then uses raw SQLx to run
every migration against that proven-fresh database. It is prompt-protected and
destroys all local dev data. Migration history is immutable and forward-only;
there is no advertised revert task.

### Plane-A identity key retention

Identity envelopes and their backups remain coupled to the encryption key.
Key rotation does not erase prior ciphertext from WAL, replicas, snapshots or
backups. Retain decrypt-only keys until all backups that require them have expired,
and test restore before retiring a key. Restoring a snapshot requires running
the same startup convergence before serving authentication traffic.

Live-row convergence must not be described as forensic erasure. The built-in server
accepts up to eight comma-separated decrypt-only keys through
`NEBULA_CRED_LEGACY_MASTER_KEYS` while `NEBULA_CRED_MASTER_KEY` remains the
only write key. Historical credential envelopes with an empty key ID require
the separate `NEBULA_CRED_LEGACY_EMPTY_ID_MASTER_KEY` alias. See the server
master-key rotation runbook for the two-stage rollout, convergence, restore,
and retirement procedure; automatic credential re-encryption is not shipped.

## Related

- Canon: `docs/PRODUCT_CANON.md` §11.1, §11.3, §11.5, §12.2, §12.3.
- ADR-0072 (storage spec-16 port / adapter / tenancy), kept in the maintainers' private design vault
  (port / adapter / tenancy decision, supersession, the three
  correctness bugs, the migration-gap history).
- Siblings: `nebula-storage-port` (the port contract), `nebula-tenancy`
  (decorators for general Scope-taking ports), `nebula-execution` (state types),
  `nebula-engine` (transitions via the port `ExecutionStore` +
  `TransitionBatch`), `nebula-core` (ID types).

## Appendix

### Single storage architecture — the spec-16 port (ADR-0072)

There is one architecture: the spec-16 storage **port**
(`nebula-storage-port`, Core tier — ISP-segregated object-safe traits,
port-local DTO rows, `StorageError`, the atomic `TransitionBatch`, the
plain-data `Scope`). This crate implements the general ports for **InMemory +
SQLite + Postgres**. Credential persistence uses an explicitly test-only
**Reference** adapter plus SQLite/Postgres; Reference is
semantic/conformance-only and never a deployment backend.
`nebula-tenancy` wraps the general Scope-taking ports with scope-enforcing
decorators, while credential persistence is directly owner-bound by
`CredentialOwner` / `CredentialSelector`. `engine` / `credential` / `api` /
first-party apps consume the technical port. The legacy
`ExecutionRepo` / `WorkflowRepo` dual layer and the never-implemented
`repos::{execution,workflow,execution_node,journal}` placeholders were
deleted.

The `auth::*` and `http_idempotency::*` traits (Plane-A accounts and the
API replay cache) are not part of the deleted dual model — they keep
live consumers (the API auth backend and idempotency middleware). The legacy
`ControlQueueRepo` outbox and the unused org/workspace/quota/trigger/audit/
blob/resource repository traits were deleted; the port `ControlQueue` is the
only control-command outbox.

### Persistence durability matrix (reference from §11.5)

| Artifact | Status | Notes |
|---|---|---|
| `executions` row + state JSON | **Durable** (CAS via `ExecutionStore` + `TransitionBatch`) | Source of truth. Kept forever unless the deployment opts into `ExecutionRetention`: a terminal execution whose `finished_at` is past the retention is deleted with every row beneath it, oldest first in bounded batches (index `ix_executions__finished_at__terminal`, migration 0016); live executions and ones in an unexpired rollback window are never deleted. Verified by the `retention_*` conformance cases |
| `execution_journal` (append-only) | **Durable** | Replayable history; appended in the same commit as state. Written by the execution-control owner and the operation ledger; `TransitionBatch::journal` rows have no producer yet (#1013) |
| `execution_control_queue` (outbox) | **Durable** | At-least-once cancel/dispatch; written in the same `TransitionBatch` (§12.2); rows cascade with their execution |
| iteration checkpoints (`iteration_checkpoints`) | **Durable + fenced** (SQLite/PostgreSQL; in-memory reference shares the execution store) | Saved under the live execution lease, monotone per `(tenant, execution, node, action key, action version)`, cascades with its execution. An unavailable save only skips the optimisation (the next attempt replays from an earlier checkpoint or iteration 0); never authority over effects — the operation ledger is. Verified by `iteration_checkpoint_conformance_{inmem,sqlite,postgres}` and the engine `journal_checkpoint` suite |
| node outputs, results and workflow inputs (`node_outputs`, `node_results`, `workflow_inputs`) | **Durable** (SQLite/PostgreSQL; in-memory reference is standalone) | Latest write wins per `(tenant, execution, node)` slot; rows reference and cascade with their execution; a record of an unknown schema version is refused on save and fails closed on load. A technical cache for idempotent replay — the execution state row stays authoritative. Verified by `node_result_conformance_{inmem,sqlite,postgres}` |
| operation ledger slots (`operation_ledger` + `operation_protocol_records`) | **Durable + fenced** | One slot per journaled effect occurrence; prepare, grant, explain and outcome written under the live execution lease. The request of a write is kept encrypted until its answer is known and erased with it; a slot prepared and never answered keeps it until its execution is deleted. Erasure is of the live row, not of WAL, replicas or backups. Verified by `operation_ledger_conformance_{inmem,sqlite,postgres}` and the engine `effect_protocol` suite |
| recorded-read answers (observation slots of the operation ledger) | **Durable + fenced** | A model's or retrieval's answer an agent or action observed (`Effect::RecordedRead`), kept as plaintext JSON evidence (at most 1 MiB) in the slot's protocol record; the prompt is digested, never stored. **May contain user data** (whatever the model was asked about and answered): it is retained and removed with its execution like effect outputs, never logged or put in spans or metric labels, and not encrypted at rest beyond the backend's own storage encryption. The `observation` flag is an optional protocol field (no migration): a build from before 0.32.0 refuses to decode an observation's record |
| agent turn checkpoints (`iteration_checkpoints`, turn number as the iteration) | **Durable + fenced** | The iteration checkpoint row, unchanged, for an agent's turn state (at most 1 MiB of JSON; larger is not saved and the agent replays from turn 0) after every passed `Continue`. An optimisation, as for iterations: recorded answers and effects replay from the ledger without a provider call |
| lease holder / expiry + `fencing_generation` | **Durable + enforced** (ADR-0072) | `acquire_lease` → `FencingToken`; a superseded holder is rejected even on a matching CAS version. Verified by `crates/engine/tests/lease_takeover.rs`, the loom probe at `crates/storage-loom-probe/src/lease_handoff.rs`, and the conformance lease cases |
| cancel request (`executions.cancel_requested_at`) | **Durable**, set once | Recorded by `request_cancel` for every `Cancel`, before the worker looks for the run in its own process; read by the holder's heartbeat, by every later holder when its run is listed, and once more after a turn released the lease. Not lease-gated and never bumps `version`. Verified by the `cancel_request_is_durable_and_scoped` conformance case and `lease_takeover::a_cancel_drained_on_another_worker_reaches_the_lease_holder` |
| local execution idempotency dedup | **Durable** | First-writer-wins via the port `IdempotencyGuard`; scoped marks cascade with their execution. This is not a remote-effect ledger or atomicity guarantee. Covered by execution conformance; the API response cache has separate `pg_idempotency` coverage |
| credential admission epoch (use revision) | **Durable + transactional** on SQLite/PostgreSQL; **replacement-only** in the in-memory pairing | Advanced with every closing write in one transaction (replace, won revoke claim, sentinel, escalation). The in-memory claim repository is a separate object and cannot advance it on claim transitions, so invariant I-A holds only on the SQL backends. Verified by the credential semantic oracle and the claim-side cases in `refresh_claim_conformance_{sqlite,postgres}` |
| In-process `mpsc` / channels | **Ephemeral** | Never authoritative |

### Supported backends

| Backend | Feature flag | Status |
|---|---|---|
| SQLite (file or `sqlite::memory:`) | `sqlite` | `implemented` — local + test default; feature-gated since the wave-2 review (driver footprint not unconditional) |
| PostgreSQL | `postgres` | `implemented` — production path |

### SQLite deployment class

SQLite is the single-host, single-process backend: local development,
evaluation, and small edge or single-node deployments. Anything that needs more
than one process on the database, more than one host, or failover uses
PostgreSQL.

- **One process.** The server opens the file and runs execution in-process
  (`API_EXECUTION_BACKEND=sqlite`); `--execution separate-workers` requires
  PostgreSQL. A second process on the same file is not supported: control-queue
  claims are single-consumer status flips with no `FOR UPDATE SKIP LOCKED`
  equivalent, and leases and sweeps assume one owner.
- **One host, local disk.** WAL needs shared memory between connections, so the
  file must not live on a network filesystem (NFS, SMB).
- **Durability.** The server opens the file in WAL mode with
  `synchronous=NORMAL`. A committed transaction survives a process crash; a
  power loss or OS crash can lose the most recent commits but leaves the
  database consistent.
- **Connections.** `sqlite::DeploymentPool` keeps exactly one writer
  connection: every write serializes on it, and multi-statement writes take
  the lock up front with `BEGIN IMMEDIATE` and wait up to five seconds for it.
  A WAL file also gets four read-only connections (`DeploymentPool::read_pool`)
  that read the last committed snapshot without waiting for the writer. The
  server routes execution reads (`get`, `cancel_requested`, the due-timer scan,
  history and `count`) and the journal reader there. Every other store still
  reads through the writer: workflows, node results, identity and sessions,
  credentials, resources, the control queue and the revision catalog. An
  in-memory database keeps its single connection, because a second one would
  open a different, empty database.

Control-queue claims for a worker flavor require exact worker-flavor revision
equality with the execution's live revision reference. Queue admission never
invents a flavor. An interrupt (`Cancel`, `Terminate`) is the exception: a worker of
any flavor claims it, because ending an execution needs no plan.

`TurnRecovery::list_left_behind` finds the executions of other flavors that something
has been due for longer than their own workers would leave it, with no live lease. A
`TransitionBatch` with a contract (`with_contract`) moves such an execution: the new
state, the contract bundle and the live revision reference change together, under the
version check and the fence of the batch, or not at all. It is refused as `FencedOut`
while a worker holds a claim on a Start, Resume or Restart of the execution. A released
lease ends at the moment of its release, so that the time without a worker is counted
from there.
The dispatch baseline `0005_dispatch.sql` creates a `job_dispatch_queue` table
that `0014_drop_job_dispatch_queue.sql` drops again: the job-dispatch channel was
removed as an unused second control path, and no adapter ever reads it.
