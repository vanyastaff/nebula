# Credential rotation sequence

How a credential refresh or revoke, decided entirely inside `nebula-credential`,
reaches a live resource instance's `Provider::on_credential_refresh` /
`on_credential_revoke` hook without ever handing this crate credential
material or rotation policy. Gated behind the `rotation` cargo feature
(`crate::credential_fanout`) — off by default so the base build pays no eventbus-subscriber
overhead.

These event buses carry ephemeral observations. Delivery may be lost, duplicated,
or reordered; fan-out is not durable revoke authority or an audit log. Persisted
credential state and its owning runtime remain authoritative.

## Worker lifecycle

The worker starts reconciliation before consuming execution commands. Stored rows
activate lazily through the linked plugins' factories and bind their resolved
credential slots before becoming discoverable. Two kinds are linked: `http.api`
of the `http` plugin and `postgres.database` of the `postgres` plugin.

The driver can run without the hint bus. Closing it leaves resolver-backed
durable scans running. Startup input or manager-affinity errors are typed failures;
unexpected driver completion or panic stops the worker. Shutdown cancels and joins
the driver, including its tracked children and lifecycle callback, before tearing
down the resource manager. Reconciliation reads credential projection and never
becomes a second credential writer.


## Material replacement recovery

`ResourceFanoutDriver::try_spawn` accepts a credential resolver and an optional
credential hint bus. With a resolver, `MaterialReplaced` queues an owner-qualified durable
projection outside the event receive loop, while `Refreshed` requests a coalesced
durable scan. On startup and then at jittered intervals of 15–30 seconds, the driver reconciles live slot metadata
only when the same credential, slot and exact resource row has a published reverse-index
binding. A `SlotBinding` without a credential ID therefore remains explicitly opted out
of rotation even if its slot contains projection metadata. Direct material dispatch and
reconciliation share one limit of 32 concurrent
credential projections; the permit is released after installation and hook admission,
before hook observation. The driver watches a refresh hook it admitted for one second.
A slower one is reported as deferred, and wakes the driver when it ends, so one slow
backend does not hold up the rows of every other credential. Together, these paths recover replacement observations lost before
subscription, during subscriber lag, or across driver restart. Ordinary refresh hints
are coalesced by credential ID and scanned independently, while startup, periodic,
or bounded-queue overflow requests a full scan. At most one material scan runs at a time.
Queue-rejected revoke admissions run in a separate periodic task, so a batch of drain or
hook-observation budgets cannot delay unrelated material projection. Slow projections do
not block revoke reception.

Every published rotation binding retains its durable owner and credential key.
Material replacement context is retained in the reverse index until projection
succeeds. Its key space is bounded by live credential bindings, so queue overflow
cannot lose the owner and key needed to recover a bound but still-empty slot.
Every row settles on its own: one that is up to date serves again at once, while the
context stays for the rows that failed or are still busy.
Startup and periodic scans enumerate those bindings directly, including generation-zero
empty slots and metadata-cleared slots. A live reread installs only into an initially
empty or matching projection; a tombstone can still taint a metadata-cleared bound row.

If an owner-qualified reread finds a durable credential tombstone, reconciliation
uses the same terminal path as a revoke observation: it synchronously taints the
exact registered resource row before awaiting its drain and revoke hook. A lost
`Revoked` event therefore cannot leave the old credential-backed resource acquirable.
Physical absence and cross-owner lookups remain indistinguishable to public callers.

The production projection stores its credential ID, contract key and owner scope
alongside the slot's accepted material epoch. Owner metadata excludes interactive
authentication bindings. Derived credential slots preserve
this metadata. A published rotation binding remains the participation authority.
Hand-written `HasCredentialSlots` implementations must provide
`supports_credential_slot_projection` for each participating slot,
`credential_slot_projection` (an atomic generation/metadata snapshot), and
`install_credential_slot_at_generation` plus
`fence_credential_slot_at_generation`, forwarding to the matching `SlotCell`
ports, to participate in reconciliation. Registration rejects a rotation binding when
that complete projection contract is absent. Metadata without an owner cannot authorize a
reread and is reported as a failed reconciliation row; metadata without a published
binding is skipped as an opt-out.

Each projection has a 30-second deadline and a cancellation token cancelled on
timeout or driver shutdown. The target registration is pinned before projection;
the slot also rejects another credential or owner even at a higher epoch. The
observed slot generation is checked under the writer lock before installation
or a tombstone-driven taint,
so a concurrent `store`, `take`, or other transition fences the in-flight
projection. Superseded projections report `ProjectionChanged` without mutation. After I/O,
the exact registration is revalidated under the manager lifecycle admission lock.
Validation, slot installation and synchronous hook admission share this lock with
revoke, row replacement, removal and shutdown; none of these sections awaits
provider I/O or hook completion. Retired or tainted rows reject refresh admission
with a typed error, failure metric and lifecycle event. Terminal slot revoke clears
projection routing metadata, and scans skip tainted rows, so neither is repeatedly
resolved by startup or periodic reconciliation.
Only a newer epoch installs a guard. Hook admission is tracked separately: queue rejection
leaves that installed epoch and slot generation pending, so a later scan retries
admission only while the same projection is live. Unqualified writes invalidate
the pending attempt. Acceptance consumes the pending state before any await, even if the hook later fails or its
observer is cancelled: an instance the hook did not bring up to date is caught at its
next checkout (see [Refresh sequence](#refresh-sequence)), so nothing has to repeat it.
Repeated scans are no-ops for unchanged, admitted epochs,
including duplicate refresh events arriving before or after a scan. Unqualified
`store` and successful `install_at_material_epoch` writes clear
projection metadata so later scans cannot associate their values with an old
credential. Completed, timed-out, deferred and abandoned hook outcomes stay
distinct in the fan-out result. Reconciliation does not retry accepted hooks or
turn the event bus into durable command authority.

---

## Refresh sequence

`nebula-credential` decides *when* and *how* to refresh. This crate brings the
finished refresh to every resource row that uses the credential, and keeps one rule:

> **An instance behind the credential its row holds is never handed out.** The
> refresh hook brings it up to date, or it is replaced.

The rule holds at checkout, so it does not depend on the delivery below. A row
may therefore serve as soon as its slot holds the new material.

```text
new material is known             CredentialEvent, the 15-30 s scan, a strict
(any process may have             read that met newer material, or the
refreshed it)                     activation of a stored row
        |
        v
resolve it for the row's          outside every lock, 32 at once
owner
        |
        v
install it into the slot          under Manager.admission: only newer material,
                                  only the same credential and owner, never a
                                  tainted or replaced row
        |
        |-- the row keeps its registration, handles and leases
        |-- new work reads the new guard (self.<field>_slot())
        v
Provider::on_credential_refresh   on the release queue, for every instance it
(&self, slot, instance)           can reach
        |
        |-- Applied   the instance keeps serving
        |-- Replace   it is not handed out again
        |-- Err, panic, timeout: decided at the next checkout
        v
ResourceEvent::SlotRefreshed { key, slot }
(or SlotRefreshFailed { .. })
```

### What the hook answers

`on_credential_refresh` returns `CredentialRefresh`:

| Answer | Use it when |
|---|---|
| `Replace` (the default) | the instance logged in once, such as a database connection |
| `Applied` | the instance took the new credential in place, or holds none because every call reads the slot |

The framework cannot see inside an instance, so the default is the safe answer. An
HTTP client that reads the slot for each request should override the hook with
`Applied`: otherwise each refresh rebuilds the client and drops its connections.

### Which instance is caught when

Each built-in topology that reuses an instance remembers the slot epoch the
instance is known to work with, and compares it with the live one before it hands
the instance out:

- **`Pooled`.** The fan-out hooks the idle instances. One that was leased meanwhile
  or whose hook failed gets the hooks of every declared slot when it is returned or
  checked out. A failure there, or `Replace`, destroys it.
- **`Resident`.** The shared instance is hooked in place. When it has to be replaced,
  the next acquire builds the new one. Leases of the old one keep it until they end.
- **`Bounded`.** The one instance of an exclusive row is treated like a pooled one.
  The other modes build an instance for each lease, so the next lease uses the new guard.
- **An instance being created** while the refresh lands may have read either
  credential. In every built-in topology it gets the hooks before its first lease, or
  another one is created in its place.
- **A custom topology** does this itself, in `Topology::accept` and
  `Topology::dispatch_credential_hook`. `accept` is also asked about an entry that a
  refresh overtook while it was being created.

An instance caught up this way is not hooked a second time when the fan-out's own
delivery of that refresh arrives.

A lease that already holds an instance is not interrupted: a refresh does not make
the old secret invalid. Revoke does, and closes leases (below).

### Who installs the material

- **The fan-out** (feature `rotation`), on an event or its scan.
- **Activation of a stored row.** It rereads the row's credentials on every run. New
  material goes into the running row (`Manager::install_credential_row`). The row is
  registered again only when it cannot take the guard, for example after a revoke.
- **A strict read, by asking.** Events do not leave their process, so a refresh made by
  another worker is first seen by the read of the next acquire or call. The read asks
  the fan-out for that credential (at most one reread per second for each) and waits up
  to 2 s, within the caller's deadline, for the row to hold the new material. It then
  reads once more, so a block recorded during the wait still refuses the unit. A row that
  is not up to date by then refuses `Rebinding`. Without a live driver it does so at once.

---

## Revoke sequence

Revoke is **two-phase and cancellation-safe by construction** — the
synchronous taint always completes before any `.await`, so a dropped or
timed-out future can never leave a revoked credential silently servable.

```text
nebula-credential                nebula-resource
  CredentialService::revoke
  emits CredentialEvent::Revoked  ──▶  ResourceFanoutDriver
                                        (a repeated event for one credential
                                         runs no hook twice)
                                     │
                                     ▼
                          ResourceFanoutIndex::dispatch_revoke(cid, mgr, timeout)
                                     │
                    ┌────────────────┴─────────────────────┐
                    │ phase 1 — SYNCHRONOUS, before any await │
                    ▼                                        │
        Manager::taint_slot_for_identity(key, scope, slot, id)
          - sets the resource-scoped taint flag
          - bumps the per-row revoke epoch (Pooled: idle entries with a
            stale checkout epoch are evicted, never re-handed-out)
          ⇒ new acquires against this row are rejected from this instant
                    │
                    │ (drain and admitted hook execution have separate
                    │  budgets — the taint above is synchronous)
                    ▼
        Manager::drain_and_revoke(tainted, per_resource_timeout)
          - waits (best-effort) for in-flight leases on *this row only* to
            release — revoking resource A never blocks on unrelated
            resource B's traffic
          - runs Provider::on_credential_revoke(&self, slot_name, instance)
                    │
                    ▼
          ResourceEvent::SlotRevoked { key, slot }
          (or SlotRevokeFailed { .. } on Err/timeout — the row STAYS
           tainted either way; a timed-out hook never un-revokes)
```

Hook admission transfers execution ownership to the cleanup queue. Expiry of
the observer's deadline while the job has not started returns
`SlotDispatchOutcome::Deferred`; it does not cancel the admitted hook.
Once the worker starts, observation follows the independently bounded hook to
its terminal result. Queue abandonment is reported as `Abandoned`, never as
still-running work. Retained-generation cleanup settles separately: a cleanup
failure cannot change a successful author hook into a hook failure.

`RotationOutcome` exposes `success()`, `failed()`, `timed_out()`,
`deferred()`, and `abandoned()` through accessors. These classifications sum
to `dispatched()`; `drain_timed_out()` and `observation_timed_out()` are
orthogonal counts and must not be added to that total. A timed-out drain can
coexist with a successful hook. Deferred observations do not increment terminal
attempt metrics: the queue records the eventual terminal outcome exactly once.
All of these counts are observability signals, not durable audit records.

---

## What the fence guarantees, and where it is tested

- **No new lease is ever handed out on a since-revoked credential**, even
  under maximum adversarial timing (revoke landing mid-checkout, mid-probe,
  or mid-drain):
  - `tests/revoke_recycle_toctou.rs`
  - `runtime::acquire_loop::tests::probe_revoke_mid_probe_destroys_probed_entries_not_redeposited`
    (`src/runtime/acquire_loop/tests.rs`) — a revoke landing while idle entries are
    being health-probed destroys the probed entries instead of re-depositing
    them.
- **The taint is synchronous-before-the-first-await**, so cancellation of
  the subsequent drain/hook observer cannot undo the applied fence
  — see the [`manager`](../src/manager/mod.rs) module doc's "two-phase
  revoke / drain invariant" section for the canonical proof.
- **A slot name that does not match one of the resource's declared
  `#[credential]` slots is rejected before dispatch** (`Error::unknown_credential_slot`),
  so `on_credential_refresh` / `on_credential_revoke` never observe an
  undeclared slot.

### Same-material blocks: credential suspension

A credential can deny use without changing its material: it needs
reauthentication, a revoke is in flight, or an operation's outcome is unknown
and awaits reconciliation. That is not a rotation, so nothing is re-projected;
instead every row bound to the credential is **suspended**
(`Manager::suspend_credential_row`, reason
`CredentialUnavailableReason::{ReauthRequired, OperationBlocked}`):

- New acquires, `Manager::until_accepting` and managed units' quota waits end with
  `ErrorKind::CredentialUnavailable` (retryable; 30 s hint for
  reauthentication, 1 s for an operation block). It never trips the recovery
  gate.
- Every lease admitted since the previous suspension observes
  `ResourceGuard::closing` — the whole admission span, not only the current
  generation (Design CONTRACT "same-material block"; review ADM-N1). A create
  in flight across the suspension is refused at hand-out, even if the row
  reopened meanwhile.
- No instance is built (warmup, min-idle refill), idle entries are kept but
  not health-probed (a probe authenticates), and stale or lifetime eviction
  continues. The resident master and retained owners stay.
- A taint still wins: a tainted row reports `Tainted` and never reopens.

The row **reopens** when the credential is usable again at the same material
(`Manager::reopen_credential_row`, presenting a `CredentialGateTicket`
captured before the credential was observed; a suspension recorded after the
ticket supersedes it). It reuses its physical owners under a fresh admission
generation; leases admitted before the suspension stay closed. A material
advance goes through the ordinary install, which also reopens when the
installer captured a ticket. The public `install_and_refresh_slot_for_identity`
never reopens.

A suspended or tainted row keeps its `ResourcePhase`, so the phase alone does
not say whether the row serves: read
`ManagedResourceView::{credential_suspension, revoked_credential_slot}` with it.
The status a worker publishes does: it calls such a row `failed` and names the
slot and the reason.

#### A credential that may not be sent to the host

The owner of a credential can list the hosts it may be sent to
(`nebula_credential::AllowedHosts`). The configuration of a resource says where
the credential of a slot goes (`ResourceConfig::credential_hosts`). The two are
compared wherever one of them can change:

| When | A host that is not on the list |
|---|---|
| Registration | the row is not registered |
| `reload_config` | the new configuration is refused, the row keeps the old one |
| New material for a running row (`install_credential_row`, the fan-out) | the material is not installed and the row is suspended with `CredentialUnavailableReason::HostNotAllowed` |

A resource whose configuration answers `None`, the default, does not say where
it sends the credential, and that counts as a host that is not on the list. An
empty answer means that the credential goes nowhere, and always passes.

The last two checks run under `Manager.admission`, so a new configuration and a
new list cannot pass each other. The suspended row keeps the old material and
closes its leases, as with any other suspension, because the old material must
not go to that host any more either. It serves again when material with another
list installs, or, after a reload to an allowed host, when the material it
refused is offered again by the next scan or activation. A strict acquire does
not wait for material the row has refused: it answers `HostNotAllowed`, not
`Rebinding`.

#### Use revision

Every observation carries where it was made (`CredentialObservedAt`): the
material epoch and, from an `Open` credential status, the **use revision** —
the admission epoch the credential backend advances in the same write as every
transition that closes use (a won revoke claim, a refresh sentinel, a
reauthentication flag, any material advance). Two `Open` reads at one use
revision saw no denial between them; a higher one at the same material means
use was closed and reopened in between (Design CONTRACT "old use revision does
not admit"). The row's gate orders observations by `(material_epoch,
admission_epoch)`, per slot:

| Observation | Row suspended | Row admitting |
|---|---|---|
| Denial read with its revision (reauthentication) | floor := that revision; only a **strictly newer** one reopens | suspend at that revision |
| Denial read without one (operation in flight, reconciliation, resolver error) | floor := admitted revision; equal or newer reopens | suspend |
| Usable, older than the admitted revision | `StaleObservation`, nothing changes | `StaleObservation` |
| Usable, at the admitted revision | reopens an unwitnessed floor only | `NotSuspended`, nothing changes |
| Usable, newer, same material | reopens | **`Readmitted`**: fresh generation, predecessor stays open |
| Usable, another material than installed | `StaleObservation` (new material installs) | `StaleObservation` |

The ticket is checked first: a suspension recorded after it was captured
supersedes the reopen whatever the revision. Refusals mutate nothing. A
readmission is the answer to a **missed interval**: an abandoned revoke claim
acquired and lapsed between two scans or activations. Nothing observed the
denial, so nothing was closed; new work is admitted under a fresh generation,
and the leases admitted before stay open and are not rebuilt. That is a
conscious relaxation of "do not revive cancelled units" for a true block that
was missed. A strict manager (below) reads before every acquire, so a block
lasting across any acquire is observed and closes admitted work; only an
interval with no acquire, create, activation or fan-out scan at all is
missed. Readmission is logged (`info`), not published as a `ResourceEvent`.

Witnessed floors come only from reads that carry the revision, and every
backend (the reference store included) advances it when a reauthentication
flag flips or material advances, so a strict floor always clears. A resolver or
observer that reports no revision falls back to the ticket-only rule; one with
a constant revision never readmits. A display rename moves the credential's
aggregate revision only and neither re-registers nor readmits a row.

Who suspends and reopens:

- **Engine activation** re-checks a registered row's credentials on every
  activation, availability before material, and tracks each binding at
  `(material_epoch, admission_epoch)`. A same-material block suspends the kept
  registration and fails the turn; a newer use revision at the same material
  reopens it (or readmits an admitting row) without registering again, while a
  row still suspended after the check (an `Available` read at the denial's own
  revision) fails the turn with the credential error. The gate is asked only
  when the row is suspended or a revision advanced, so a steady row costs no
  gate call. A material advance is installed in place; only a credential that
  can no longer be resolved (revoked, missing, refused) retires the row.
- **The rotation fan-out** (feature `rotation`) re-observes bound rows on its
  30 s scan and on a `CredentialEvent::ReauthRequired` hint (a targeted
  availability scan, which never dispatches the legacy refresh hook to
  context-less bindings). With a resolver exposing
  `CredentialAvailabilityObserver` the check reads the credential's
  operational head only and never decrypts; only an advanced material is
  projected. Every usable observation at the installed material goes through
  the gate (reopen or readmit); without an observer a projection at the
  installed material does the same through the install path.

### Strict per-acquire admission

A manager configured with a credential availability observer
(`ManagerConfig::with_credential_observer`; the worker requires both borrowed and owned
observers from its credential resolver and rejects missing observers at startup) is **strict**: every new unit of work on a
credential-bound row reads the bound credentials' availability first (Design
CONTRACT: every new credentialed unit reads availability first; no cached
admission; an outage denies). Each row reports its profile
(`CredentialAdmissionProfile`, in the health snapshot and on
`ManagedResourceView`):

| Profile | When | New work on a bound row |
|---|---|---|
| `Unbound` | the resource declares no credential slots | nothing is read |
| `StrictPerAcquire` | the manager has an observer | each acquire and each create (of `warmup_pool`, the registration warmup or the maintenance refill) reads availability first |
| `StrictPerAttempt` | the manager has an observer and a lease of the row became a managed call facade | as `StrictPerAcquire`, and each provider attempt reads availability after its quota wait (below) |
| `InterimRowGate` (interim) | no observer | admitted until activation, the fan-out or a caller suspends the row; one warning per manager |

The strict read of one acquire:

1. After the rate-limit wait, outside every lock: capture the row's
   `CredentialGateTicket`, snapshot each bound slot's installed projection
   (an unbound slot is skipped; material without owner-qualified metadata is
   unobservable and refuses), and read every slot concurrently — slots bound
   to the same credential lane share one read.
2. Reads are **join-next** coalesced per credential lane (credential id,
   owner, contract key): a caller only takes a read issued at or after it
   arrived, at most one read per lane is in flight, and a dropped or
   timed-out leader hands the lane to a waiter. A burst of acquires during
   one read costs one more read. There is no freshness window.
3. Each read is bounded by the caller's deadline and 2 s. A refresh crossing
   the provider boundary is joined — re-read after a pause bounded by 25 ms,
   doubling to 400 ms, until the credential crate's 5 s join wait or the
   deadline. Each pause is jittered over the upper half of its bound, so
   acquires across the fleet that met the same refresh do not re-read in
   lockstep.
4. Under `Manager.admission`, after the post-count taint/shutdown re-check,
   the installed material is re-read and each slot decided:

| Slot read | Gate | Acquire |
|---|---|---|
| usable at the installed material, row admitting, revision not newer | — | admitted |
| usable at the installed material, newer revision | readmit (fresh generation, predecessor open) | admitted |
| usable at the installed material, row suspended | reopen under the floors above | admitted if the row admits afterwards |
| usable or refreshing at newer material that the row refused for its host | — | `HostNotAllowed` |
| usable or refreshing at newer material, not installed within the wait of [who installs](#who-installs-the-material) | — | `Rebinding` |
| usable at older material | — | `CheckUnavailable` |
| refresh still in flight after the join | — | `RefreshInFlight` |
| reauthentication required | suspend (witnessed) | `ReauthRequired` |
| operation in flight / reconciliation | suspend | `OperationBlocked` |
| absent, another contract | — | `Absent` |
| store or source unavailable, invalid state, timeout | — | `CheckUnavailable` |

Every blocked slot is suspended; the reported reason is the highest of
`Absent` > `ReauthRequired` > `HostNotAllowed` > `OperationBlocked` >
`Rebinding` > `RefreshInFlight` > `CheckUnavailable`. No refusal takes a recovery-gate
ticket. Every create is a unit of its own: `warmup_pool`, the registration
warmup and the maintenance refill read immediately before each create and
stop at the first refusal, so a block committed between two creates stops
the second. `warmup_pool` applies what each read sees like an acquire;
background creates (the maintenance refill, the registration warmup) change
no gate state. A strict manager refuses to register a row whose declared
slot lacks the projection port.

**Availability coupling.** Credentialed egress is no more available than the
credential store: while the store or source cannot answer, new credentialed
work is refused (`CheckUnavailable`, retry after 1 s) and nothing is
suspended; work already admitted continues.

**Latency.** Each new credentialed unit costs one secret-free operational-head
read (no decryption), shared by concurrent acquires of the same credential.
The engine's activation re-check and the fan-out keep their roles — installing
new material, retiring terminal credentials, failing a blocked turn early,
cache and cleanup — but the safety of a new call is decided by the acquire's
own read; the 30 s scan interval is not a safety parameter on a strict
manager.

### Strict per-attempt admission (managed call facade)

The managed call facade (`ResourceHandle`, built by `Manager::handle`)
makes each provider call an attempt of a unit (`OperationCx::attempt`). On a strict
manager every attempt on a credential-bound row is a new credentialed unit
of work and reads its credentials the same way, with the same two functions:

1. Budget and the row's lock-free pre-check (a closed generation or a
   suspended row refuses before any read), then the attempt's quota booking
   and the row gate, nothing checked out.
2. After every wait of the attempt, outside every lock: the strict read
   above — join-next, shared with acquires and other attempts of the same
   credential lane, bounded by the unit's deadline and 2 s, and raced against
   the unit's generation and the unit's cancel (a generation that closes or a
   unit cancelled before its first grant ends the read, unsent). `Cost::FREE`
   attempts read too.
3. On the unit's first attempt only: pin the slots (`PinSlots::pin_slots`),
   bracketed by the slots' generations and retaken (up to three times) when
   a rotation raced the pin.
4. The attempt's own checkout through the acquire pipeline's admission; a
   checkout that created its instance reads once more (below).
5. Under `Manager.admission` (reached through the row's `AdmissionLink`):
   taint (`Revoked`) and shutdown (`Cancelled`) re-checked; the reading
   decided and applied exactly as the table above (a block suspends the row
   and closes its generation); the row's suspension and the checkout's
   generation checked; the unit's pin checked current — a pin whose
   slot generations moved since it was taken refuses `Rebinding`; then the
   grant, still under the lock.

Every refusal is unsent; a quota slot booked for it is forfeited (no
refund). The first attempt runs on the binding its own read validated,
because the pin is taken after that read and checked under the lock. A
later attempt whose pin a rotation superseded is refused `Rebinding` (retry
after 1 s) rather than switching material mid-unit; the unit's settled
outcome decides the retry — `Read` / `Idempotent` units are retryable, a
`Write` whose earlier attempt was sent ends `OutcomeUnknown`. The next unit
pins the new material. A `ResourceHandle` checks out per attempt, after the
attempt's waits and its first read (below); a raw `ResourceGuard` never
becomes a facade.
Interim managers and slot-less rows read nothing and register without the
lock.

Open in the design package and chosen here for now: the refusal code and
hint of a superseded pin (`Rebinding`, 1 s); no bound on how often a caller
re-submits after a rebinding and no runtime-owned re-preparation of the unit
(an opt-in resubmission of a cloneable operation is a follow-up); no
deadline between an attempt's admission and its egress; one read per
credential lane per attempt (no batched multi-slot reads); refunds; and an
engine that does not yet act on the refusals' backoff hints.

### A credential the provider refuses

Every read above asks the credential store, and the store can be wrong: a
provider revokes a token, or ends it early, without telling anyone. The first
to learn it is the call. An operation that recognizes the refusal in the
answer returns `OperationError::credential_refused(detail)`; the SDK's HTTP
client does so for a `401`, not for a `403`.

`Attempt::finish` then reports it, for each bound credential of the row, at
the material epoch the unit pinned
(`CredentialAvailabilityObserver::report_refusal`, 2 s at most and within the
unit's deadline). A provider does not say which credential it meant, so all are
reported. The answers decide how the unit settles:

| Answer | Meaning | The unit ends with |
|---|---|---|
| any `Refreshing` | a refresh of the credential is due or in flight | `CredentialUnavailable { Refused }`, retry after 40 s |
| else any `Replaced`, or the pin is superseded | newer material exists | `CredentialUnavailable { Rebinding }`, retry after 1 s |
| `Kept`, an error, a timeout, no observer | nothing new will come | the rejection itself, `Permanent` |

- **No swap mid-unit.** The unit never sees the new material; another unit
  does. `call` does not take another attempt after a refusal.
- **Repeating a write is safe.** A provider that refuses the credential did
  nothing, so the unit settles like one that was not applied, in its journal
  too. A unit that must not be repeated and whose earlier attempt may have been
  applied keeps the rejection.
- **The row stays open.** One answer is no reason to suspend: another call may
  need less, and the store has the last word. Until the refresh, further calls
  are refused by the provider in the same way, without another write to the
  store.
- An answer that the operation takes as a result (`accept_rejections` of
  `http.request`) reports nothing.

### Sessions and connection-bound pools

A `ResourceHandle` (`Manager::handle`) holds no lease: each attempt books
its quota and waits for the row gate with nothing checked out, then reads
(R1) outside every lock, pins the unit's slots on its first attempt, and
checks out through the acquire pipeline's own admission (lock #1: the read
applied, the row's suspension and phase, the checkout's generation
captured). Two reads bracket a checkout that **creates** its instance on a
strict row: R1 decides admission, and a join-next R2 after the create — the
instance was built after R1 — is applied under a second hold of
`Manager.admission` (lock #2) together with the checkout's generation and
the unit's pin, before the grant. An idle hit is served by R1 alone (no
freshness window is assumed beyond it). A block observed by either read
refuses unsent and suspends the row; the refused checkout returns to the
pool untainted. A row with no bound slot, or an interim manager, reads
nothing and skips lock #2.

A database login is bound to the **connection**, not to each call: once a
connection authenticated, rotating the slot does not change what it is
logged in as. A pooled entry therefore records the credential slot epoch
read immediately before its instance was created, and a
`SessionBinding::Connection` session (the default) runs only on an instance
built at the slot epoch its unit pinned:

- an idle instance built before a rotation is destroyed and the checkout
  retried (until the unit's deadline) — the next one is created with the
  new material;
- a created instance that already does not match means the unit's pin was
  superseded while it was being built: the attempt refuses `Rebinding`,
  unsent.

A `SessionBinding::Session` provider (a token sent with each request) may
reuse any healthy instance; it authenticates each session with the pinned
slots itself.

On a strict manager a rotation reaches a session once the fan-out or an
activation has installed the new material. Until then the read sees newer
material than the row holds, and waits for it or refuses `Rebinding`. The next
session then evicts the connection logged in with the old password and opens
a new one (the engine's PostgreSQL acceptance, PG5). A reauthentication flag
refuses before any connection is made and suspends the row (PG4); a row
attempt refuses a suspended row without reading, so the row is reopened by
the next acquire or activation that reads the cleared flag.

A session's outcome is what the provider said at close: `Committed` is
`Sent`, `RolledBack` `NotSent`, and `Unknown` — the connection lost during
the commit — `MaybeSent`, so a `Write` session is `OutcomeUnknown` and its
connection is destroyed (PG3). Who reconciles an unknown commit is open in
the design package. Long-lived subscriptions (`LISTEN` / `NOTIFY`, IMAP
`IDLE`) are not supported: the unit deadline stays capped at five minutes,
and an interval profile needs an ADR revising the per-unit rule.

**Default.** The technical library still permits `InterimRowGate` for a manager
without an observer. First-party worker composition instead requires both borrowed
and owned availability observers and rejects a missing observer at startup.
A host using the interim profile does not inherit the worker's strict admission contract.

### What suspension does not cover

- **It is cooperative.** Closing a lease stops no work, revokes no borrow and
  rolls nothing back remotely; an already-authenticated session is not
  terminated.
- **A missed interval closes nothing.** A denial that came and went between
  two observations is detected by its higher use revision, but only new work
  is affected (readmission); units admitted before it keep running. On a
  strict manager only an interval with no acquire, create, activation or
  scan at all is missed.
- **Latency on an interim manager.** A row is suspended at the next
  activation of the stored row or at the next fan-out scan (30 s, sooner on a
  `ReauthRequired` event); until then it keeps admitting. A strict manager
  observes the block at the next acquire.
- **A long wait after the read.** An acquire that waits for capacity after its
  read is not read again; the managed call facade reads per attempt, after
  the attempt's own waits.
- **Readmission keeps old leases.** A usable read at the installed material
  with an advanced use revision readmits the row without closing anything,
  so later attempts on a lease admitted before the denial are admitted too.
- **Outages decide no suspension.** A credential store or source outage
  changes no gate: an admitting row stays admitting and a suspended row stays
  suspended. On a strict manager new credentialed work is refused while it
  lasts; on an interim one it is admitted.

---

## See also

- [`recovery.md`](recovery.md) — the separate thundering-herd gate for backend *failures* (not credential rotation).
- [`events.md`](events.md) — the `SlotRefreshed` / `SlotRevoked` / `SlotRefreshFailed` / `SlotRevokeFailed` event catalog entries.
- The crate-root "Guarantees" rustdoc section — the revoke-fence guarantee restated with its enforcing test.
