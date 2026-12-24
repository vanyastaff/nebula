# nebula-engine — Agent orientation
> Local guide for `crates/engine/`. Read [root AGENTS.md](../../AGENTS.md) first;
> this guide adds crate-specific rules. Design and status: [README.md](README.md).

**Purpose:** Reusable graph runtime control: `WorkflowEngine`, activation/start services, durable control consumption, and action dispatch. Deployment adapter selection and process lifecycle belong to `apps/`; worker assembly lives in `nebula-worker`.
**Layer:** Exec — follow the root dependency map and `deny.toml` for every new cross-crate edge.

## Common Tasks

| Task | Steps |
|------|-------|
| Change control dispatch | Start with port-owned `ControlCommand`, then `ControlDispatch` and the `EngineControlDispatch` implementation. Update durable encoding/adapters and worker recovery where affected; preserve claim fencing and duplicate-delivery behavior. |
| Change execution state transitions | Use the owning storage port: ordinary transitions use `ExecutionStore::commit(TransitionBatch)`; start/handoff use their dedicated atomic owner ports. Preserve CAS and fencing. |
| Add a new action context field | Wire through `src/credential_accessor.rs` or `src/resource_accessor.rs` — these are the cross-layer bridges. |
| Debug retry behavior | Two disjoint surfaces: Layer 1 (`nebula-resilience::retry_with`, opaque to engine) vs Layer 2 (`retry_policy`, engine parks node in `WaitingRetry`). See ADR-0042. |

## Commands

- Features: `rotation`, `test-util` (never in prod build — ADR-0023). The refresh-coordinator
  chaos harness follows its concrete shared-L2 adapter and lives in `nebula-storage`.
  (Out-of-process plugin execution was retired — ADR-0091; the engine dispatches actions
  in-process via `InProcessRunner`.)

## Key files

- `src/lib.rs` — module map + crate-root re-exports (downstream uses `nebula_engine::X`, not deep paths).
- `src/engine/mod.rs` — `WorkflowEngine` construction and retained runtime configuration.
- `src/engine/frontier/`, `src/engine/checkpoint.rs`, `src/engine/persistence.rs` — dispatch, routing checkpoints, and fenced persistence.
- `src/engine/control_turn.rs` — atomic Control Start acceptance and accepted-turn recovery; `src/engine/resume/` — exact recorded resume and lease handling.
- `src/workflow_activation/`, `src/start_materialization/`, `src/revision_catalog.rs` — compile/install, atomic start admission, and exact revision loading. `start_materialization/carry_over.rs` starts a workflow that another build activated; it never changes the activation, so that every build is compared with what a person activated. `start_materialization/node_upgrade.rs` tells and moves the nodes that were filled in for another version of their action; an activation writes that version (`form_version`) into the nodes.
- `src/execution_carry_over.rs` — moves an execution of another build to this one, or says what is in the way. It is the only writer that changes the build of an execution; `nebula-worker` decides when (its `carry_over` loop).
- `src/effect_driver/` — execution-owned effects: the remote-effect driver and the per-node-attempt `NodeEffectJournal` (`journal.rs`) of stateless, stateful and agent `Journaled` actions (`JournalShape` maps kinds; control and stream stay read-only; an agent's loop keeps the same barrier per turn, labels `turn{n}/unit/v1/#{k:06}` and checkpoints every passed turn — experimental; `RecordedRead` units are observation slots whose answers replay, never unknown — S10/S11; a stateful action's loop keeps the journal's `IterationGate` barrier, labels `it{n}/unit/v1/#{k:06}`, resumes at the journal's fenced, ledger-verified iteration checkpoint (`ExecutionStores.checkpoints`, saved only after a passed `Continue` barrier; invariant S9) or replays from iteration 0 without one, and takes no caller checkpoint sink — stateful actions must be deterministic per iteration or the replay halts as an occurrence mismatch), both over the shared `LedgerSlot` core (`slot.rs`); generic action dispatch must not bypass their ledger grants, and a journal verdict always overrides the action result.
- `src/control_consumer.rs` / `src/control_dispatch.rs` — durable `execution_control_queue` consumer + `EngineControlDispatch` (Start/Resume/Restart/Cancel/Terminate; canon §12.2, ADR-0008).
- `src/credential_accessor.rs` / `src/resource_accessor.rs` — scoped accessors injected into action contexts (cross-layer bridges).
- `src/scoped_resources.rs` — per-branch resource storage, layered lookup, RAII cleanup (M6.1/M6.2).
- `src/runtime/` — `ActionRuntime` dispatch, action runner, blob/queue plumbing.

## Conventions & never-do

- **Persist execution changes through their owning storage ports.** Ordinary transitions use `ExecutionStore::commit(TransitionBatch)` with CAS/fencing; start materialization and turn handoff have dedicated atomic ports. Never replace durable mutation with a local-only state change or split an owner transaction across independent writes.
- **Engine owns the control-queue consumer** — a handler that only logs/discards rows violates canon (L2-§12.2). `Cancel` reaches the live loop via `WorkflowEngine::cancel_execution`; dispatch must be idempotent per `(execution_id, command)`.
- Accepted Start claims recover through execution-owned durable markers. Do not acknowledge the queue a second time after acceptance or uncertain commit acknowledgement; verify the combined handoff in storage and worker tests.
- **Credential accessor is deny-by-default**: only the current node's exact, site-qualified
  entries from the persisted V2 execution binding manifest are resolvable. A missing manifest,
  slot, tenant match, or capability denies access; there is no process-local population or
  fail-open path. (Resources have no allowlist — scoping is the topology layer's job.)
- Not a storage impl or expression evaluator — those are `nebula-storage` / `nebula-expression`. Action dispatch is in-process (`InProcessRunner`); plugins register in-process through `nebula-plugin` (ADR-0091).
- Two disjoint retry surfaces (ADR-0042): in-action `nebula-resilience::retry_with` (Layer 1, opaque to engine) vs operator-declared `retry_policy` (Layer 2, engine parks node in `WaitingRetry`).

## Change checks

| Change | Relevant evidence |
|--------|-------------------|
| Checkpoint/routing semantics | Unit suites [checkpoint_tests](src/engine/checkpoint_tests.rs), [durable_resume_tests](src/engine/durable_resume_tests.rs), plus [retry](tests/retry.rs) and [wait_recovery](tests/wait_recovery.rs) as affected. |
| Control delivery and ownership | [control_consumer_wiring](tests/control_consumer_wiring.rs), [control_dispatch](tests/control_dispatch.rs), [lease_takeover](tests/lease_takeover.rs); include worker accepted-turn recovery for handoff changes. |
| Remote effects | [effect_protocol](tests/effect_protocol.rs) and the storage operation-ledger conformance suites for the affected backend. |
| Journaled resource effects (`effect_driver/journal.rs`, the `Journaled` dispatch arm, `EngineResourceAccessor::with_journal`) | `effect_driver::journal::tests` (key golden vectors, ordinals, iteration labels and their strict parse, the gap an earlier attempt left below a recorded position — across iterations too — or a label of the other family → mismatch, a fresh slot above a recorded position the attempt never met (passed by, or a position a unit gave up) → mismatch with nothing sent, a fresh slot waiting for a lower recorded position still preparing, the iteration barrier (in-flight units, drain timeout, swallowed unknown stops the loop, a bounded occurrence read that defers), admission atomic with the rollover and refused between iterations, the node slot cap on fresh slots only (recorded ones always replay), replay phases, refusal→verdict, no writes and one read for a reading node, crash before the attempt was recorded, grant budget, bounded cleanup, destination/recording-policy mismatch), `engine::tests::journal_exit_tests` (every exit before the action — input, credential refresh, rate limit, cancellation — concludes the journal, so an earlier dispatch's unexplained call fails the node unknown; a branch scope that shadows a global row still refuses the journaled handle), [effect_protocol](tests/effect_protocol.rs) `journal_*` suites (positional occurrences: a redeployed operation key or version at a settled position is a mismatch with nothing sent; a submission dropped unpolled before a crash takes no position, so the resume replays; a resume that skips a settled effect fails; a failing resume that skipped one is retried (and replays) but never ignored or routed past; no error strategy continues past a verdict; `journal_stateful` covers the stateful matrix — per-iteration labels, crash/resume replay, unexplained calls, lost acks, changed requests, cross-iteration gaps, replays that pass a recorded effect by (across or within an iteration: no second provider call), early replay ends, swallowed unknowns, detached units at the barrier, node retries, waits, cancellation, storeless refusal, the slot cap — with every test's controls on its own fixture's gateway; replay-divergence cases run with the checkpoint row lost; in-memory + SQLite; PostgreSQL in the CI evidence job), `journal_checkpoint` (iteration checkpoints: saves per passed barrier, saves that never landed or lost their ack, stale owner, foreign action version, corrupt row, unreachable store, attested slots never re-granted), `journal_agent` (the agent crash matrix — before the model's prepare, model granted unexplained, answer pending its record, answer recorded, mid tool, tools settled, after the barrier before its checkpoint, after the checkpoint: tools once or again only under their recorded key, a recorded answer never asked again, an unrecorded one asked again once at its position, the uncrashed output; lost checkpoint, lost answer ack, changed prompt, plain-Read divergence, joined tools, turn timeout, cancellation, unknown tool outcome, stale owner, foreign version, a stateful recorded read), `effect_driver::journal::tests` recorded-read cases (class 3, never unknown, superseded below any later position, S11, withheld answer holds later effects, spent ceiling → `Exhausted`) and turn cases (labels and strict parse, three-family mismatch, admission per turn), `effect_driver::journal::tests::checkpoint` (attestation, the barrier gate, resume integrity, turn checkpoints of no-progress turns, resume counting only the node's family), `runtime::runtime::tests` agent loop (barrier per turn, checkpoint per `Continue`, resume, timeout and cancellation abandon the turn, turn cap refused before turn 0), [resource_integration](tests/resource_integration.rs) `resource_handle` (storeless read-only detail, raw leases refused). Never change the provider key composition without re-pinning the golden vectors and a migration story. |
| Resource/credential bridges | [resource_slot_identity_cross_crate](tests/resource_slot_identity_cross_crate.rs), and rotation-feature tests when relevant. |

## See also

- `README.md` — full design, known open debts, architecture notes.
- Canon [docs/PRODUCT_CANON.md](../../docs/PRODUCT_CANON.md) §10/§11.1/§12.2/§13 · ADR-0008/0015/0016/0025/0042/0050.
