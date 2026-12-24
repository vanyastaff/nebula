# nebula-credential — design

| Field | Value |
|---|---|
| Status | Current implementation boundary; pre-1.0 |
| Reviewed | 2026-09-23 |
| Layer | Core/shared infrastructure |

## Bounded contexts

The crate contains three tightly coupled contexts that share the typed credential contract:

1. **Type system** — `Credential`, typed properties/state/scheme, capability traits, registry.
2. **Runtime** — resolve/project, refresh, pending-state.
3. **Management** — semantic service plus the authority-bound command controller.

The read-only worker runtime and shared slot projection live in `src/runtime/projection/`.
`src/service/slot.rs` owns service-specific adapters and binding validation. Shared tenant
identity lives in `src/scope.rs`, and material-source selection in `src/runtime/state_source.rs`.
Crate-root re-exports remain the canonical imports across these internal boundaries.

SQL backends and persistence decorators are not a fourth context here. The object-safe contract is
`nebula_storage_port::CredentialPersistence`; implementations are owned exclusively by
`nebula-storage`.

## Command authority

Durable provider operations retain their own operation kind. Refresh and revoke still compete
for the same aggregate-scoped claim, so they cannot run side effects concurrently. Revoke pins
the observed material epoch and uses an operation-specific reconciliation decision: confirmed
revocation commits a tombstone, evidence, and claim removal together. Clearing a claim alone
is not a successful revoke recovery. New material use consults the same persisted operation
state independently of refresh capability or local material expiry.

The public availability projection contains an operation category and in-flight/reconciliation
state; claim authority stays in the runtime/storage seam. The SQL operational-head read joins
aggregate and claim state in one snapshot. Historical untyped incidents remain explicitly
unclassified, and cannot be interpreted as refresh by a default value.

This boundary advances credential aggregate durability in canon §12.2 and §13.2. It does not
implement acquisition command receipts, provider idempotency, cross-replica resource-pool
invalidation, or the supported embedded composition root.

```mermaid
sequenceDiagram
    participant H as API handler
    participant G as API command gateway
    participant C as CredentialController
    participant A as CredentialTenantAuthority
    participant S as CredentialService
    participant P as CredentialPersistence

    H->>G: authenticated principal + resolved Scope + public intent
    G->>C: CredentialActor + Scope + CredentialCommand
    C->>A: decide(actor, scope, operation)
    A-->>C: one Allow/Deny decision
    alt Allow
        C->>C: derive TenantScope and mint private one-use command
        C->>S: consume authorized command
        S->>P: owner-bound selector/list owner
    else Deny/error
        C-->>G: closed authorization error; no service call
    end
```

`AuthorizedCredentialCommand` is private, non-cloneable, and non-serializable. Public controller
commands contain intent only and accept no storage selector, owner key, tenant proof, raw writer, or
optional system actor. Service management methods (`create`, `update`, `delete`, `test`, `refresh`,
`revoke`, `resolve`, `continue_resolve`) are crate-private, so external service callers must submit
`CredentialCommand` through the controller. Public technical reads, binding validation, and slot
projection remain available. The `compile_fail_service_mutations_private` suite checks this
visibility boundary; controller tests separately exercise authorization and command dispatch.
Lower-level runtime and persistence contracts remain technical composition seams. Closing service
visibility does not add operation-ledger idempotency, transactional audit/outbox, or the global
sole-semantic-writer guarantee; those remain K3 work.

The first-party trust bridge lives in `apps/server`: it converts the API's private-field
`AuthenticatedPrincipal` into typed credential actor claims, re-reads one consistent role snapshot
from the same membership source used by HTTP RBAC, applies the operation's credential permission,
and asks the tenancy resolver to reproduce the exact org/workspace scope. An unwired or failed
membership source returns unavailable; a valid snapshot with no organization membership denies.
Workflow/system actors fail closed until durable provenance policy is implemented. The route's
Access Kernel guard remains responsible for the separate token-grant check.

### Reconciliation seam

`CredentialCommand::Reconcile` resolves one *poisoned* provider-operation claim (an expired `sentinel=1` row
that `try_claim` answers as outcome-unknown) with the provider outcome an operator has established
off-platform. It carries the credential, the incident it resolves (`CredentialIncidentRef`, as
published in the `ReconciliationRequired` lifecycle state), a typed `CredentialOperationDecision`,
and an operator note. The incident is the anchor for retries: a credential poisons again after its
first incident is resolved, and a decision resent after a lost acknowledgement must reach the
incident it was made for. The adjudicator answers a resolved incident from its own record first,
resolves the named incident only when it is the current poisoned claim, and refuses any other
poisoned claim as `StaleIncident`. The incident identity is the expired claim's UUID; its fencing
generation is never exposed.

The controller holds the seam as a constructor dependency, `Arc<dyn RefreshClaimAdjudicator>`
(`nebula-storage-port`), beside its optional `Arc<dyn AuditSink>`. Neither is a service method:
reconciliation owns the incident transaction. For `ProviderRevoked`, that transaction also
tombstones the aggregate after checking the material epoch captured by the revoke. The caller
cannot clear the claim separately from that terminal transition.

Authority is layered, and the layers have different standing:

- the **adjudicator's incident row** is the authoritative, transactional record — clearing the
  poison, writing the resolution, and any confirmed-revoke tombstone commit together;
- the **`AuditOperation::Reconcile` event** is a non-authoritative observation emitted after that
  commit: its failure is logged and never converts a recorded decision into an error the caller
  could retry against different evidence. The `nebula.credential.reconcile_total` counter
  (labelled `outcome`) is never emitted, because no metrics emitter is wired at the composition
  root and the seam's only implementor discards every sample, so it has no failure to log;
- the **tenant gate** is the controller's own `CredentialTenantAuthority` decision, reached through
  `CredentialOperation::Reconcile` → `Permission::CredentialReconcile` → `credentials:reconcile`.
  The adjudication port takes no `Scope` operand, so it cannot be scope-keyed and no decorator can
  stand in for this gate.

Reconciliation is deliberately **not** guarded by `CredentialWrite`: that permission would hand the
privileged seam to every credential writer. It sits at the administrator tier with the other
privileged operations: `CredentialReconcile` maps to `WorkspaceRole::WorkspaceAdmin`, and
`TenantContext::require` checks the workspace role before the org branch, so this permission never
reaches an org gate. An org admin passes the workspace gate by implication, since `OrgAdmin` and
`OrgOwner` imply `WorkspaceAdmin` in every workspace.

Repeating an identical `(evidence digest, decision)` pair for the same incident is a success with
`changed: false`, not a conflict: it is the idempotent recommit of a lost acknowledgement. Different
evidence or a different decision for an already-resolved incident is `EvidenceConflict` — reconciliation resolves an
unknown outcome, it does not overrule a recorded one.

### Use admission

Slot projection and the availability observer decide a new use through one
credential-owned classification (`runtime::availability::classify_use`), so
they cannot disagree on what a durable operation means:

| Operation status | New use |
|---|---|
| open | admitted |
| open, reauthorization required | denied (`ReauthRequired`) |
| refresh crossing the provider boundary | joined for up to five seconds, then busy (`RefreshInFlight { retry_after }` on the slot surface) |
| revoke, or a legacy unclassified operation, in flight | denied (`OperationBlocked`) |
| an operation awaiting reconciliation | denied (`OperationBlocked`) until adjudicated |

Uses already admitted keep the material they were handed. A refresh in flight
is transient: resource activation keeps the registration that serves the
credential instead of retiring it.

## Persistence boundary

`CredentialSelector` is `(CredentialOwner, CredentialId)` with private fields and accessors.
`CredentialOwner` is mandatory. All persistence methods are object-safe and owner-bound:

- physical `get`, live-only `get_head`/`get_operational_head`/`operation_status`/`exists`, and explicit `create`/`replace`/`tombstone` take
  a selector;
- `list`/`list_heads`/`list_operational_heads` take an owner and expose live rows only;
- replace and tombstone compare owner, typed credential ID, live state, and expected
  `CredentialVersion`;
- create cannot smuggle identity/owner/version/timestamps, replacement cannot change immutable
  identity/type/creation fields, and tombstone carries only its expected version;
- owner is never updated; wrong-owner access has the same observable result as absence; and
- generic overwrite and physical delete are unnameable.

`StoredCredential` is structural `Live | Tombstoned`, redacted, and has no serde contract. The
tombstone payload cannot represent data, name, expiry, reauthentication, or metadata. Its id
remains permanently reserved while its owner-local name is released. Owner metadata is ordinary
compatibility/audit data only; the selector plus physical owner column are the sole persistence
authority.

SQLite/PostgreSQL ready-store constructors hold backend-specific startup serialization across
read-only schema admission, the full ordered migration catalog (currently through paired `0057`),
and postflight. PostgreSQL lock acquisition/release and SQLite file-lock waiting are bounded;
migration duration follows the caller lifecycle and the operator's database timeout. Raw pools
cannot construct a ready credential store. Confirmed mutations return a secret-free
`CredentialCommit` from statement `RETURNING` only after commit; a lost commit acknowledgement is
the non-retryable `OutcomeUnknown`.

Coordinated refresh has an explicit irreversible boundary: the L2 claim is marked
`RefreshInFlight` before provider dispatch, then the provider call, state encoding, and credential
replacement run in an owned task. Caller cancellation, caller-wait timeout, and heartbeat loss do
not cancel that task or release L1/L2 early. A lost commit acknowledgement, or a definite
post-provider encoding/persistence failure, stops heartbeat but retains the sentinel claim.

A refresh without a proven outcome is repeated. Provider transport/read failure, a server error, a
malformed successful response, and an opaque integration error do not say whether the grant was
used, and nothing was stored, so asking again is the only way to find out. Before the claim is
released, a pause is committed with the credential row (`RefreshRetryGate::OutcomeUnknown`): 1
minute, doubled by every attempt in a row that ends this way, 15 minutes at most, and never less
than `RefreshPolicy::min_retry_backoff`. The gate binds every replica and survives a restart; any
new material, refusal, or reauthentication decision ends the count. When the lost answer had
rotated the grant, the provider rejects the repeat with `invalid_grant` and the credential asks for
a new login, which it would have needed anyway. The caller gets the retryable `RefreshUnconfirmed`
with the pause, and the stored token serves until it expires. If the pause cannot be stored, the
claim is retained and the result is `OutcomeUnknown`.

The credential implementation receives one move-only `RefreshAttempt`: consuming it through
`dispatch` destroys the pre-dispatch witness, a failed dispatch yields only outcome-unknown
evidence, and only a complete-response proof can classify a provider rejection or prove no effect.
Providerless local completion is explicit, and a local result that cannot be encoded or stored
releases the claim: there is no provider effect to reconcile. Coalescing, persistence, and claim
disposition are framework-owned and cannot be synthesized by an integration.
After TTL, storage keeps an expired `RefreshInFlight` row as durable fail-closed poison: `try_claim`
returns `OutcomeUnknown`, provider dispatch remains forbidden, and the reclaim sweep atomically
records evidence without deleting the row. The owner-qualified reclaimer evaluates the sentinel
window in that same transaction; crossing the threshold advances revision and material epoch, clears
stale retry evidence, and commits `reauth_required`. Metrics, audit, and EventBus notifications
consume the committed result and are never the source of truth. Exact `invalid_grant` is persisted
as `reauth_required`; missing local refresh material is classified separately and performs no
transport dispatch. Outcomes that retain the claim are non-retryable to the originating caller. This
is storm containment, not provider-side exactly-once: explicit, authorized reconciliation of
poisoned operations now ships as the owner-qualified credential reconcile command, and elapsed time
alone never grants replay authority. A live critical task with no exact disposition deliberately
keeps heartbeating fail-closed; cancelling it cannot prove the provider did not consume the grant.

The authenticated management `refresh` and `revoke` commands use the same owned L1/L2 boundary.
Their erased integration closures are invoked at most once per command: an opaque error after entry
is `OutcomeUnknown` for a revoke and pauses a refresh as described above, while a definite local
encode/CAS/tombstone failure after provider success is operation-specific
`RefreshPostProviderPersistence` or `RevokePostProviderPersistence` at the service boundary (the
integration-facing `CredentialError::PostProviderPersistence` remains operation-generic). Concurrent
callers coalesce, re-check the observed refresh-authority epoch or revoke CAS version as
appropriate, and never repeat provider work merely because the first caller disconnected. The
payload-free L1 signal preserves exactness: a definite retry-unsafe winner yields an
operation-specific reconciliation error to waiters, while only a genuinely unknown or abnormal
completion yields `OutcomeUnknown`. Durable reauthentication advances the material epoch and clears
old retry evidence, so a stale gate finalizer cannot reattach to a rejected grant. Refresh fallback
to still-valid material is permitted only for coordination failures proven to occur before provider
dispatch.

Encryption binds the
owner partition and the credential ID as AAD (envelope `aad: 2`), so ciphertext moved to another
owner's row fails to decrypt, on top of the database predicate. Rows sealed
before owner binding carry no `aad` field, are opened with the credential-ID AAD, and are re-sealed
as version 2 by the next write that installs material. A write that keeps material copies the
ciphertext as is, so such a row stays bound to its ID alone until its material changes. The AEAD tag
covers the AAD used, so removing or changing `aad` on a version-2 row cannot downgrade it.

The hosts a credential may be sent to lie beside the state in the encrypted payload, not in a column
or in the metadata. So whoever can write to the database cannot widen the list, a reader gets the
material and the list from one read, and every consumer that has to have the new list learns of it as
it learns of new material. Four rules keep it there:

- A write that installs material copies the list of the row it replaces. A row whose list cannot be
  read is refused by that write rather than written without it.
- A change of the list is `CredentialMaterialTransition::Rewrite`: the same state in a new payload. It
  advances the material epoch and leaves the expiry, the retry gate and an outstanding login alone.
- A refresh that a change of the list overtakes is not lost. The write-back sees that the state it
  renewed is still the stored one, takes over the new list and stores the renewed state with it.
- The payload of a limited credential carries a changed schema fingerprint, so a build from before the
  list refuses the row. It would have ignored the list and sent the secret anywhere.

The open part of the submitted properties lies there too, since a name or an address of a system says
enough about it to be encrypted. It follows the first rule and has no mark: no use of a credential
depends on it. A build from before it reads the row, and its next refresh drops the properties. For the
same reason a row whose properties cannot be read is no refused row, and properties that would push the
payload over the size a reader accepts are left out.

An interactive acquisition carries them from the form to the end of the login in its encrypted pending
state.

## Validation boundary

Runtime registration admits the schema-free `Credential::metadata()` value with the
fallible schema derived from `C::Config` before it installs the credential's
operation closures. `Properties` describes authored data; it is not a runtime proof.
Untyped mocks may use `serde_json::Value`, while concrete credentials declare the
actual schema-bearing properties type.

The authorized service operation owns property preparation and proof construction:
schema-directed `values_from_wire` decodes literal `AuthoredValue`, consuming
`validate` canonicalizes aliases, applies transforms once, and promotes secrets,
then `resolve_data` produces schema-bound values after full checks.
It never creates an expression engine. Template-looking property strings remain
literal data; executable expression nodes cannot pass the data-only transition.

The operation consumes that value once with
`into_typed_exposing_secrets::<C::Config>()` at a trusted disclosure boundary
and dispatches `&C::Config`; it does not reconstruct proof from raw JSON or a
different schema. Built-in secret fields are zeroizing `SecretString` values by
the time provider code runs.
Ordinary `into_typed` rejects secret-bearing input, and typed-decoding diagnostics
hide input material throughout the public error source chain.

Required-field, type, and typed-property failures occur before provider dispatch.
Protocol-specific constraints not expressed by the schema remain provider checks,
such as OAuth's grant-dependent redirect URI requirement. Tests must exercise the
actual credential properties schema and preserve rejections at the boundary that
owns them, rather than manufacture a proof or weaken a required declaration.

The API schema port is catalog/form-read-only and its absence never blocks a
mutation. A rejected report is converted to a non-empty
`CredentialValidationReport` whose issues contain only:

- a canonical RFC 6901 pointer; and
- a stable machine-readable code.

Messages, params, input values, provider strings, and source errors never cross the validation
report or public HTTP gateway. The API maps codes to API-owned static text. Internal technical
service errors may retain diagnostics and must be collapsed before that boundary. This preserves
actionable field UX without performing an owner lookup or second authorization decision in the
handler.

## Integration boundary

Execution-time slot resolution crosses one object-safe `CredentialSlotResolver` boundary. The
resolver first performs an owner-qualified `get_head`, so missing and cross-tenant identifiers are
indistinguishable and key/capability rejection occurs before the encryption layer decrypts state.
Only after those checks pass does it load material, re-check the id, key, revision, material epoch,
state kind/version, and reauthentication bit against the validated head, then run the projection
the credential type was registered with. Callers receive an opaque
`ErasedCredentialGuard`; checked typed extraction is the
only way to recover `CredentialGuard<S>`. Its secret-free metadata carries both material epoch and
aggregate revision so resource slots can reject stale replacement attempts.

The metadata also carries the admission epoch — the contract's use revision — read in the same
snapshot as the material, never from the earlier head. The backend advances that epoch in the same
transaction as every write that closes use: every advancing replacement (new material, and the
durable reauthentication decision, which advances authority over unchanged bytes), any change of
`reauth_required`, a won revoke claim, the provider-egress sentinel, and threshold escalation.
Display edits and retry-gate writes preserve it, and none of these writes moves the aggregate
revision. Two `Open` observations at equal admission epochs therefore saw the same material epoch
and reauthentication state with no denying observation between them (invariant I-A), which is what
lets a consumer that bound a projection at one epoch treat any other epoch as "old use revision
does not admit". Only the SQL backends provide the claim-side bumps; the in-memory claim repository
cannot. Resource consumers honour it: engine activation and the rotation fan-out track each bound
row at `(material_epoch, admission_epoch)`, a denial read at one epoch is not cleared by an
`Available` read at the same epoch, and a higher epoch at the same material admits new work under a
fresh admission generation (leases admitted before are left open; refusing them is the strict
per-acquire read). See `nebula-resource` `docs/credential-rotation.md`, "Use revision".

Replacement carries material only on `Advance { material: MaterialUpdate::Replace(..) }`. A
display edit or retry-gate write sends `Preserve` and the reauthentication decision sends
`Advance { Unchanged }`; neither carries bytes, so neither can restore stale material captured at
load time, and the encryption layer re-seals only newly installed material.

`CredentialAvailabilityObserver` is the availability-only half of that boundary: the same
owner-qualified checks up to and including the operation-status classification (`classify_use`)
and the head's reauthentication bit, from exactly one `get_operational_head` read and nothing
after it — no material load, no decryption, no projection. A missing, cross-tenant or tombstoned
credential is `Absent` (a consumer that must distinguish a tombstone projects the slot). An `Open`
status also yields its admission epoch (`CredentialAvailabilityObservation::admission_epoch`,
`Some` whether the credential is available or awaits reauthentication; `None` while an operation
is in flight or awaits reconciliation). Resource consumers compare the observed material epoch
with the material they installed and project only when it advanced; at the same material they
compare the use revision, so a denial interval they never observed (an abandoned revoke claim
that lapsed between two reads) still shows as a higher epoch. A store outage is reported as
`Unavailable` and decides nothing here; a strict resource manager, which reads before every new
unit of work, refuses that unit (credentialed egress is no more available than this store).
Resolvers expose it through the defaulted `CredentialSlotResolver::as_availability_observer`
and, as an owned handle a long-lived consumer keeps, `into_availability_observer`. The bounded
refresh join (`REFRESH_JOIN_*`, `REFRESH_BUSY_RETRY_AFTER`) is public so the resource manager's
per-acquire read joins a refresh in flight for the same time as slot projection.

The observer also takes the opposite message. `report_refusal` says that a service refused the
material of one epoch; the runtime answers `Refreshing`, `Replaced` or `Kept`
(`src/runtime/projection/refusal.rs`). `Refreshing` is the one case that writes: the row's expiry
moves to now (`CredentialMaterialTransition::Expire`, compared against the version and the epoch,
which stays the same), and the refresh itself is still the server's. So a worker needs no transport,
no client secret and no claim, many reports about one epoch are one write, and a crash after the
write loses nothing: the scheduler reads the expiry from the row. The choices behind `Kept`:

- Material younger than five minutes stays. A service that refuses a fresh token refuses it for
  another reason, such as a scope or an address, and would otherwise have it refreshed in a loop.
- A report never sets `reauth_required`. A service's `401` is not a decision of the token's issuer;
  the refresh that follows gets that decision, if there is one.

`CredentialProjectionRuntime::from_secure_parts` is the worker composition surface for that
boundary. It accepts only an already-secured `CredentialPersistence` and a `CredentialRegistry`,
reads and projects, and writes nothing but the expiry of a refused credential.
It deliberately cannot own or construct refresh coordination, reclaim tasks, pending acquisition
state, or management command authority; those remain in the server management runtime.

### Where material comes from

Credential material has one source: the encrypted local store. The crate used to carry the halves
of two other ideas that no deployment could reach: reading material from an external secret manager
(`ExternalProvider`, `StateSource::External`, refused by every operation as not wired) and leasing
a secret per execution (`Dynamic`, `LeaseLifecycle`, no caller of `track`). Both are removed, which
supersedes ADR-0051. If either is built, it starts from the need: which manager, who renews, what a
worker without the management plane may do, and what a durable record of an issued lease looks like.
The old scheduler kept leases in the memory of one process, so a restart forgot what it had to
revoke.

### One table of types

`CredentialRegistry` holds, per key, the admitted `CredentialDefinition` and the operations of the
type: a `Copy` set of function pointers taken from the type's `Credential` and capability
implementations. `#[credential]` writes the one declaration they come from
(`DeclaresCredentialOperations`), and the capability bits are read off the same declaration. A type
therefore cannot be listed without being able to run, or advertise a capability it has no operation
for, and there is nothing for a composition root to keep in step by hand.

The registry is filled in one place, `PluginRegistry::freeze` in `nebula-plugin`, from what the
plugins contribute; the built-in types come from the `core` plugin like any other. Server and
worker take it from the same frozen plugin set their plans are compiled against. Types are admitted
in the order of their keys, so the first refusal is the same on every start, and a refused type
stops the freeze.

`nebula-sdk` is the sole supported Rust surface. Its credential authoring contract exposes
`Credential` on `Component`, the shared `Metadata`, typed `Config`, the `#[credential]` impl
macro and `AuthScheme` derive, the shared `Icon`/maturity/deprecation vocabulary, built-in credential types, the
context, `CredentialHandle` for action slots, and universal OAuth types through the SDK prelude. `integration::credential`
exposes resolve and credential-test outcomes. SDK-only external fixtures compile and execute
representative credential derives, while perimeter fixtures prove that owner authority, raw
persistence, runtime constructors, credential records, and unscoped resolvers remain unavailable.

The Phase-5 property design keeps explicit `Credential::Config` canonical, with
value-only `#[property(...)]` fields. Consumer `#[slot(credential, ...)]` dependencies stay
outside properties. Static resolve/project and existing capability traits remain unchanged; the
shared metadata authoring foundation is tracked in the
[integration model](../../../docs/INTEGRATION_MODEL.md#shared-metadata-authoring-current-foundation).

## Non-goals

- No SQL/backend implementation, general HTTP client, or deployment configuration.
- No `None == admin`, string-made owner authority, metadata-only tenant enforcement, or post-read
  tenant check.
- No raw service/store handle for API handlers or integration authors. Public technical port and
  construction seams are unsupported workspace contracts, not SDK products.
- No provider-specific public OAuth ceremony outside the universal typed resolve/begin/continue
  pending protocol.
- No durable command/fact delivery over the lossy event bus.

## Remaining design work

- **K3 closure:** owner-qualified reconciliation, the persisted-state version envelope, and
  crate-private service management methods are implemented. External service management callers
  now enter through the controller, but a global sole semantic writer plus operation-ledger
  idempotency is not yet structurally enforced. Transactional audit/outbox evidence and durable
  cross-aggregate convergence also remain open. Sentinel threshold escalation now commits within
  the credential aggregate's owner-qualified storage transaction.
- **K4:** first-party membership and workspace-directory wiring is implemented in `apps/server`.
  SQLite and PostgreSQL provide durable tenant authority after explicit operator bootstrap; memory
  is a process-local development/test profile. Finish the curated SDK `client`/`embedded` façades
  without exposing internal authority. Production credential adapters live in `apps/server`; the
  API-side factory is an unsupported test fixture only.

### ADR-0088 status, updated 2026-09-22

Each item carries the ADR's own state as of 2026-06-12, then what the tree shows now.

- **D1 — ADR: "partial"; `#[credential]` attr + `CredentialPolicy` shipped, OAuth2 still a
  monolithic type, no shared `OAuth2Protocol` module yet.** Now: done, 2026-12-23. The attribute
  macro is the only authoring path, and `src/oauth2/` is the shared protocol: it composes requests,
  reads answers, holds the stored state and maps the outcome to the credential contract, for a
  login and for a renewal alike. `OAuth2Credential` keeps the form. A named service is a type of
  its own that adds an `OAuth2Service` (its addresses and deviations) to a form, as in
  `nebula-plugin-services`; the maintainer chose that over a list of services inside one type, so
  that a slot can ask for the account of one service.
- **D2 — ADR: "partial"; "runtime does not yet route policy-first in all paths".** Now: dropped.
  No production path ever read a policy, so `CredentialPolicy`, `fn policy` and the
  `CredentialResolver` that consulted it were removed on 2026-12-23 together with the second
  refresh path they belonged to. The capability sub-traits plus the durable `reauth_required` bit
  are the gate (`src/runtime/projection/slot.rs`), and `CredentialService` is the only caller of
  `RefreshCoordinator`. A scheme family still declares its `refresh_classes`, and registration
  still rejects a `Refreshable` credential on a family without an engine-drivable one.
- **D6 — ADR: "seam exists, producer is a frontier gap (M12.4)".** Now: split. The credential
  slot-resolution path landed 2026-09-13 with `CredentialSlotResolver` (now in `src/runtime/projection/slot.rs`).
  The crate carries two impls of it, and the one the engine's execution path reaches is
  `CredentialProjectionRuntime` (`src/runtime/projection/mod.rs`), wired through
  `with_credential_resolver`. Production plan-binding resolution landed in the same commit in
  `apps/server` (`ServerExecutionBindingResolver`). Stored-resource activation calls
  `ResourceFactory::register_and_bind` while the worker's reconciliation driver is live;
  bindings are installed before registration is published and removed during retirement.
  The worker enables rotation and supervises durable credential scans without requiring
  an event bus. This serves linked plugins with resource factories, such as the
  `http` plugin and its `http.api` kind.

ADR-0088 lives in the maintainers' private design vault rather than this repository, so its own
2026-06-12 status table cannot be amended here. What this section does instead is put the residue
where the ADR's own text sends the reader: its pointer names this file for the forward design that
completes the unfinished D1/D2/D6 work, and the entries above are what the reader finds there. The
ADR's table is therefore the older of the two.
