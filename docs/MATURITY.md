---
name: Nebula crate maturity dashboard
description: Manual per-crate state dashboard. Edited in PRs that change a crate's API stability, test coverage, doc state, engine integration, or SLI-readiness.
status: accepted
last-reviewed: 2026-12-23
related: [PRODUCT_CANON.md, STYLE.md]
---

# Crate maturity dashboard

Updated manually in PRs that touch a crate's public surface, test bar, docs, engine integration, or observability. Reviewers check that this file stays truthful.

Legend:
- `stable` — end-to-end works, tested, safe to depend on.
- `frontier` — actively moving; breakage expected; do not add consumers without coordinating.
- `partial` — works for declared happy path; known gaps documented in the crate README.
- `n/a` — dimension does not apply to this crate.

| Crate | API stability | Test coverage | Doc completeness | Engine integration | SLI ready |
|---|---|---|---|---|---|
| nebula-action        | frontier | stable  | stable | partial (webhook sig `Required` by default at trait surface — ADR-0022; unsupported action checkpoint selection removed, historical non-default tags cannot readmit or project; retry intentionally has two layers: integration-internal resilience and operator-declared engine `retry_policy` after typed retryable failures. `ActionResult` grants no retry authority; journaled stateful iterations use fenced, ledger-verified SQLite/PostgreSQL checkpoints; journaled agent turns use the same store experimentally, without a stable agent SDK/API contract.) | n/a |
| nebula-api           | frontier | stable  | stable | partial (pure library; `apps/server` is its HTTP composition root and submits starts plus control commands through durable acceptance ports. `apps/worker` owns exact-flavor consumption and accepted-turn recovery. A supported deployment must point both roots at the same SQLite or PostgreSQL authority and declare the same runtime contract; the repository verifies each composition and cross-process recovery, but does not claim a packaged multi-process deployment profile yet.) | partial |
| nebula-api-contract  | frontier | partial | stable | n/a (versioned `v1` wire types extracted from `nebula-api`, which serves them through the `openapi` feature; round-trip coverage is a focused wire suite while the OpenAPI suites stay in `nebula-api`; the SDK client façade keeps its own client-side shapes, and a unit test pins its credential acquisition requests to these types) | n/a |
| nebula-server        | frontier | stable  | partial | partial (thin composition root; selects transport via `--transport=api\|webhook\|realtime\|all`; verbatim-ported transport runtime from pre-refactor `nebula-api` bins; 3 nextest tests green; Postgres idempotency path gated behind `postgres` feature) | n/a |
| nebula-component     | frontier (the shared `Component` contract; `Credential` and the resource `Provider` are built on it, `Action` follows) | stable  | stable | n/a | n/a |
| nebula-core          | frontier (adds default-public `ExecutionContractBundleId`, `ExecutablePlanRevisionId`, `ExecutionContractBundleFingerprint`, and existing flavor digest vocabulary; representation only, with operational policy owned above) | stable  | stable | stable for existing shared vocabulary; the new execution-contract identities have no engine production-consumption claim | n/a |
| nebula-credential    | stable | stable  | stable | stable for the delivered slot projection, refresh and owner-bound management paths; one refresh path (`CredentialService` over `RefreshCoordinator`), the unused `CredentialResolver` and `CredentialPolicy` are gone; one table of types (`CredentialRegistry`, filled by the plugin-set freeze), so a type a plugin contributes is acquired, read, tested, refreshed and revoked like a built-in one; a refresh without a proven outcome (5xx, lost answer) is repeated after a stored, growing pause; a credential that a service refuses (`401`) before its expiry is reported by the worker and refreshed by the server, for calls of a managed resource only; material comes from the encrypted local store only (the unreachable external-provider and lease code is gone); partial K3 closure (owner-qualified reconciliation of durable `OutcomeUnknown` poison ships as the credential reconcile command; threshold escalation atomically records the incident and commits `ReauthRequired`; refresh claim writes are split between coordinator lease ownership, background reclaim, and controller adjudication (the writer-inventory test pins this claim-state authority structure, not global semantic-writer closure); persisted credential state carries the ADR-0107 version envelope with fail-closed decode. Remaining debts — global sole semantic writer and operation-ledger idempotency, transactional audit/outbox evidence, and durable cross-aggregate convergence — and the ADR-0088 D1/D2/D6 status are recorded in `crates/credential/docs/DESIGN.md`.) | n/a |
| nebula-crypto        | stable   | stable  | stable | n/a (cross-cutting leaf — AES-256-GCM + Argon2id + `Cipher`/`Kdf` ports + `EncryptedData`/`key_id` envelope; extracted from `nebula-credential` per ADR-0088/0092; consumed by `nebula-credential` + `nebula-storage`) | n/a |
| nebula-env           | stable   | stable  | stable | n/a (cross-cutting typed environment reader — ADR-0086) | n/a |
| nebula-engine        | partial  | stable  | stable | partial (the first-party worker constructs the exact-flavor `ControlConsumer`, atomically accepts claimed Start/Resume/Restart turns, recovers accepted turns, and drives remote effects through the durable operation ledger. Execution state carries exact plan, flavor, and bundle pins; genuine resume never reloads a newer workflow. Runtime authority is covered across the reference adapter, SQLite, and required live PostgreSQL conformance. Broader engine maturity remains partial: recorded non-default workflow checkpoint configuration, variables, and per-node timeouts are rejected. Journaled stateful iterations have fenced SQL checkpoints through `ExecutionStores.checkpoints`, verified against the operation ledger on resume; missing rows replay from iteration zero, while unavailable loads defer. Journaled agent turns use this mechanism experimentally and remain outside the stable SDK/API. Retry is intentionally operator-policy-driven, not result-driven.) | n/a |
| nebula-error         | stable   | stable  | stable | n/a | n/a |
| nebula-eventbus      | stable   | stable  | stable | n/a | n/a |
| nebula-execution     | stable existing state-machine/journal/plan path; partial default-public revision and Graph-v1 bundle vocabulary | stable  | stable | partial bundle path is consumed by activation, persisted start materialization, exact-flavor dispatch, resume, and restart; the wider crate remains partial while its supported surface is curated through `nebula-sdk` | partial |
| nebula-expression    | stable   | stable  | stable | stable | n/a |
| nebula-log           | stable   | stable  | stable | n/a | n/a |
| nebula-metadata      | stable | stable  | stable | n/a | n/a |
| nebula-metrics       | stable   | stable  | stable | n/a | n/a |
| nebula-plugin        | stable mutable registry path; partial default-public frozen plugin-set/flavor epoch and pure Graph-v1 compiler | stable  | stable | partial frozen path is consumed by activation, persisted plan/flavor catalogs, server materialization, and worker exact-flavor dispatch; registry compatibility is checked before a turn receives execution authority; the frozen set also carries the credential types both roots run | n/a |
| nebula-resilience    | stable   | stable  | stable | n/a (`ResiliencePipeline`, hedge and the adaptive rate limiter have no in-repo production consumer yet; `Gate` is consumed by the server shutdown drain; the unconsumed contracts are pinned by their own suites) | n/a |
| nebula-storage-port  | stable existing row-model seam; partial runtime-authority ports | stable  | stable | partial exact-revision catalogs, start acceptance, turn handoff, scoped operation ledger, and recovery discovery are consumed by first-party roots; mutation authority remains aggregate-scoped and backend implementation remains exclusively in `nebula-storage` | n/a |
| nebula-storage-loom-probe | partial | stable | partial | partial (`loom`-checked concurrency probes for storage critical sections; library, no SLI) | n/a |
| nebula-tenancy       | stable   | stable  | stable | stable (ADR-0072 policy plus decorators for the enumerated general Scope-taking ports; credential persistence is the separate owner-bound exception) | n/a |
| nebula-resource      | frontier | stable  | stable | stable for the operational substrate (ADR-0067): lock-free `SlotCell` slot store + `&self`+`&Runtime` refresh/revoke hook, narrow `Manager::{refresh_slot,revoke_slot}(_for)` port, structural slot-identity dedup key closing the cross-tenant `fingerprint()==0` bleed, config CRUD + CAS update + read-only runtime-status API with no HTTP lifecycle (INTEGRATION_MODEL §13.1), ADR-0028 §7 redaction gate green. The per-slot rotation fan-out **dispatch path is wired and e2e-proven** (2026-05-17; **relocated from `nebula-engine` into this crate's `credential_fanout/` per ADR-0092**): a `ResourceFanoutDriver` subscribes the `CredentialEvent::{Refreshed,Revoked}` bus and drives `dispatch_refresh`/`dispatch_revoke` with per-resource drain + post-taint re-check (#679), a two-phase cancellation-safe revoke port (#681), and rotation-vs-first-acquire epoch reconcile (#680). A credential that turns `ReauthRequired` or blocks new use without a material change now **suspends** every bound row (acquires refused with `CredentialUnavailable`, admitted leases closing, owners kept) on the next stored-row activation or fan-out scan, and the same material usable again reopens it (`crates/resource/docs/credential-rotation.md`). A manager configured with a credential availability observer — the worker's — is **strict per acquire**: every acquire and create reads the bound credential's availability first (join-next coalesced, bounded), so a block is observed at the next acquire and a credential store outage refuses new credentialed work; first-party worker composition rejects a resolver without both borrowed and owned availability observers. Other technical hosts can still construct the library's interim profile. The managed call facade is **strict per attempt** on such a manager: every provider attempt reads the bound credentials after its quota wait, registers under the admission lock, and runs on the slots its unit pinned at its first grant (a superseded pin refuses `Rebinding`, unsent); the `Limited` closure family is removed in its favour. A `ResourceHandle` checks out per attempt, after the attempt's quota and FIFO row-gate waits, so a unit waiting for quota holds no connection, and runs **sessions** (one transaction per unit, committed or rolled back by a `SessionProvider`; a connection-bound session only runs on a connection built with the credentials its unit pinned), accepted on real PostgreSQL in the engine (PG1–PG8). Actions reach a `ResourceHandle` through a derived `#[resource] ResourceHandle<R>` field, served by the engine's resource accessor under the node's slot identity: its units are cancelled with the execution until their first grant (`NotSent`) and bounded by the execution budget (accepted over encrypted SQLite, F7, and real PostgreSQL, PG9). **Still gating full §M11.5/§M12.4 closure:** suspension stays cooperative (admitted work is told to stop, not stopped), a plain lease waiting for capacity after its acquire's read is not re-read (only facade attempts are), derived actions must explicitly declare `read_only`; engine-served row facades admit reads only and refuse mutating units before provider dispatch, and the interim profile is still the library default; stored rows already activate lazily through the worker's plugin factories and credential resolver. The worker starts a resolver-backed reconciliation driver before command consumption and supervises its lifetime. Activation publishes credential bindings before the row becomes discoverable; hosts without a live driver deliberately opt out of the rotation index. Durable credential projections remain authoritative and event buses are optional wake hints. Three first-party kinds ship: `http.api` of `nebula-plugin-http`, covered from a stored row to the provider by the worker's smoke test, `ai.model` of `nebula-plugin-ai`, on the same adapter, and `postgres.database` of `nebula-plugin-postgres`, covered against a real server. Narrow adoption and the admission limits above keep this crate `frontier`. | n/a |
| nebula-schema        | frontier: policy-v2 property hardening is implemented, but full authoring, admitted file/blob references and domain-kind coverage remain incomplete; #995 is not yet a complete stable freeze | partial: focused [policy](../crates/schema/tests/schema_policy_epoch.rs), [unknown-kind](../crates/schema/tests/unknown_property_admission.rs), [derive](../crates/schema/tests/property_derive_contract.rs) and [size-cap](../crates/schema/tests/validation_error_size.rs) contracts | stable ([coverage and limits](../crates/schema/README.md#input-coverage), [extension registry](../crates/schema/docs/JSON_SCHEMA_EXTENSIONS.md), [form contract](../crates/schema/docs/FORM_SCHEMA.md)) | partial: existing proof-carrying consumers work; remaining input-family and leaf-slot contracts require end-to-end evidence | n/a |
| nebula-sdk           | partial (the curated one-dependency authoring surface covers `ActionMetadata`, typed `Action::Input`/`Output`, `simple_action!`, `WorkflowBuilder`, credential `TestResult`, resource providers/custom topologies, and representative Action/Credential/Plugin/Resource/Schema/Validator derives; credential v1 transport models and an optional HTTP credential client exist; workflow execution client and embedded remain gaps) | partial (SDK-only compile-pass fixtures exercise the supported authoring and derive paths, a renamed-leaf fixture checks derive path resolution, and 46 missing-name plus one opaque-bridge compile-fail probes pin internal metadata/proof/runtime authority out of both persona and `__private` paths; committed source-walker snapshots track the export map and resource signatures, with textual feature gates and documented walker limits, rather than a SemVer freeze) | stable (gaps, the curated perimeter, and unsupported direct-leaf workarounds documented) | n/a | n/a |
| nebula-storage       | partial  | stable for runtime authority (reference, SQLite, and required live PostgreSQL conformance); broader storage coverage remains partial | stable | partial (SQLite and PostgreSQL implement exact revision catalogs, live-reference admission, keyed start acceptance, atomic turn handoff, bounded durable checkpoints, operation ledger, and accepted-turn recovery. InMemory remains an internal reference and conformance adapter.) | partial |
| nebula-validator     | frontier | stable  | stable | stable | n/a |
| nebula-worker        | partial  | stable  | partial | partial (reusable exact-flavor control consumption and accepted-turn recovery are composed by `apps/worker`; deployment backend and lifecycle remain application-owned) | partial |
| nebula-workflow      | stable   | stable  | stable | stable | n/a |

Credential authority/persistence delivery is intentionally staged:

- **K1 (delivered):** supported authenticated HTTP management authority, owner-bound technical
  persistence, and the verified manual/builder SDK subset.
- **K2 (current, implemented):** paired SQLite/PostgreSQL migration `0039` makes owner and
  live/tombstoned structure database invariants; ready-store admission prevents raw-pool bypass;
  statement `RETURNING` plus bounded versions provide linearizable secret-free commit receipts;
  and live PostgreSQL owner/concurrency suites are a required gate. Refresh/revoke now run behind
  one cancel-safe L1/L2 boundary: ambiguous provider or commit outcomes retain UUID-identified
  durable poison and never gain replay authority from elapsed TTL.
- **K3 (partial debt):** durable sentinel-to-reauth is implemented inside the owner-qualified
  aggregate transaction; replace trace-only audit with transactional audit/outbox evidence and
  close global operation-ledger idempotency.
- **K4 (partial):** the first-party server owns membership and workspace-directory composition
  over the selected backend and shares that authority with credential policy. SQLite and
  PostgreSQL are the durable deployment profiles; memory is a process-local development/test
  profile whose tenant authority disappears on restart. No profile creates an implicit tenant or
  privileged owner. The operator bootstrap path provisions durable authority for SQLite/PostgreSQL
  before serving. The supported SDK workflow execution client and embedded deployment facades
  remain debt; the credential client subset exists.

---

## Review cadence

This file is a living dashboard. Reviewers check truthfulness on every PR that touches a crate's public surface, test suite, or docs. Canon §17 DoD includes "MATURITY.md row updated if the PR changes crate state."

Last full sweep: 2026-04-17 (Pass 4 of docs architecture redesign).
Last targeted revision: 2026-12-23 — **one credential refresh path.** `nebula-credential` lost the
`CredentialResolver` with its handles, scheme factory and policy routing, which no production code
called; the race evidence now runs through `CredentialService`
(`crates/credential/src/service/refresh_tests/`). A rename or a committed refresh between the head
check and the material read no longer fails a slot projection.
Prior targeted revision: 2026-10-05 — **capability evidence reconciliation.** Corrected stale
iteration-checkpoint absence, acknowledged experimental journaled agent turns and the credential
client/API snapshot subsets, and narrowed the credential writer-inventory claim to refresh claim
state. Frozen plugin consumption remains partial pending stable freeze acceptance. This is source
reconciliation, not fresh passing test or release evidence. Relevant contracts:
[checkpoint and agent effect tests](../crates/engine/tests/effect_protocol.rs),
[checkpoint reconnect](../crates/engine/tests/durable_checkpoint_reconnect.rs),
[claim writer inventory](../crates/credential/tests/writer_inventory.rs), and
[SDK source snapshots](../crates/sdk/tests/public_api_snapshot.rs).

Prior targeted revision: 2026-09-16 — **credential-subsystem follow-up truth pass.** The
`nebula-credential` row no longer sends a reader to a document that records none of what it is
cited for: the ADR-0088 D1/D2/D6 residue is now written into `crates/credential/docs/DESIGN.md`
under "Remaining design work", where ADR-0088's own text already points. The row no longer names an
unresolvable crate-internal `CredentialRuntime`; the deployment credential-runtime composition
module is `apps/server/src/credential_composition.rs`, and the row's `resolve_for_slot` clause no
longer claims the execution seam. No crate state changed. The pass also corrected the propagated
copies of those claims, which had reached `crates/engine/docs/DESIGN.md`,
`crates/resource/docs/DESIGN.md`, and `crates/resource/src/manager/mod.rs`, so a reader meets the
same facts wherever the credential boundary is described.
Prior targeted revision: 2026-09-15 — **schema property admission hardening.**
`nebula-schema` now accepts structured `#[property(display(...), input(...),
validate(...))]` in `#[derive(Schema)]`, keeps presentation annotations as
non-authoritative projections, rejects removed `$root.foo` rule references with
a JSON Pointer rewrite, pins `ValidationError` to a small boxed shape, and
freezes the JSON Schema `x-nebula-*` extension keys and values in docs plus snapshots.
Policy v2 makes requiredness independent of presentation and distinguishes
historical schema evidence from fresh authority. Unsupported kinds cannot grant
value proof or export as unconstrained JSON Schema. The API remains `frontier`:
directional codecs, full property-family coverage, checked conditions, slots,
options-provider admission and trigger/deferred output gates still need evidence.
Last targeted revision: 2026-09-08 — issue 996: `nebula-metadata` frontier→stable. Deduplicated
`default_version`/`is_default_version`/`is_default_maturity` into a private `defaults.rs`; removed
`Metadata::schema_arc` and `MaturityLevel::is_unstable`/`is_deprecated` (zero in-workspace callers,
`Cargo.toml` version bumped 0.3.0→0.4.0 per the 0.x-minor-is-breaking convention); made
`ManifestError::MissingRequiredField` reachable (`PluginManifestBuilder::build()` now rejects an
empty/whitespace-only `name`); added integration test coverage (`crates/metadata/tests/`, zero
before this change); widened `nebula-sdk`'s prelude to re-export `BaseCompatError`,
`validate_base_compat`, `ManifestError`, `PluginDependency`, `PluginManifestBuilder` alongside the
metadata types already there. README/AGENTS/DESIGN doc-debt from ADR-0090 resolved in the same PR.
Prior targeted revision: 2026-09-07 — **durable runtime authority truth pass.** Updated the API,
engine, execution, plugin, storage-port, storage, and worker rows to reflect first-party exact-flavor
control consumption, persisted start/turn authority, accepted-turn recovery, bounded checkpoints,
and durable remote-effect identity across SQLite and PostgreSQL. The rows remain partial where the
repository has no packaged multi-process deployment profile or where broader crate capabilities
remain incomplete; InMemory is described only as the internal reference adapter.
Last targeted revision: 2026-07-27 — **immutable execution-contract vocabulary, pure plan
compilation, and Tasks 13A/14A exact-revision component boundary.** Removed the former opt-in feature
names and made revision, frozen-registry, and Graph-v1 bundle primitives default-public. Added
canonical bundle identity/fingerprint vocabulary, structural wire validation, frozen component
snapshots, the authority-free Graph-v1 compiler, checked plan/flavor recorded forms, technical
exact catalog roles, an InMemory drain/reference model, engine install/load bridges, and dormant
paired 0041 SQLite/PostgreSQL layout constraints. Existing state-machine and mutable-registry paths
remain stable. SQL adapters, production owner-transaction reference mutation, admission, bundle
materialization, persisted routing, and exact-flavor dispatch remain explicitly `partial`; the
component and DDL evidence is not a production-consumption claim.
Prior targeted revision: 2026-07-22 — **K1 credential authority/persistence and SDK perimeter truth pass.**
Removed the raw credential OAuth authorization/callback routes and their API-owned
pending authority. The supported Plane-B HTTP acquisition contract is now only
`resolve` / `resolve/continue`; Plane-A identity OAuth remains mounted and public.
OpenAPI absence, exact runtime 404s, and source-structure regressions pin the boundary.
Prior targeted revision: 2026-07-09 — **retry scheduler canon reconciliation.**
Corrected PRODUCT_CANON §11.2 and crate docs/status to distinguish implemented
operator-declared engine retry (`retry_policy` → `WaitingRetry` / `next_attempt_at`
/ re-dispatch) from non-existent result-driven `ActionResult::Retry`; removed stale
mentions of the `unstable-retry-scheduler` feature, which is not present in the
current action/engine manifests.
Prior targeted revision: 2026-06-12 — **credential-subsystem inventory truth pass
(ADR-0092 as-built).** Removed dead rows `nebula-credential-runtime` and
`nebula-credential-builtin` (both crates deleted; contents folded into
`nebula-credential`). Added missing rows `nebula-crypto` and `nebula-env`.
Corrected `nebula-engine` (credential module now bridge + test-harness only) and
`nebula-resource` (per-slot rotation fan-out relocated into this crate). Also fixed
"engine owns orchestration" drift across PRODUCT_CANON §3.5/§13.2, STRATEGY,
root README + AGENTS layer maps, and the credential/engine/resource crate docs.
Prior targeted revision: 2026-06-10 — **`nebula-credential-testutil` deleted.**
Its two in-memory store shims (`InMemoryStore`, `InMemoryPendingStore`) were
redundant copies of the canonical `nebula_storage::credential` backends.
`nebula-tenancy` (Business-tier, cannot depend on the Exec storage adapter)
formerly kept a colocated credential-store double. That legacy credential scope/store seam was
removed in the 2026-07-22 authority and object-safe-persistence pass; current credential test
doubles implement the port-local `CredentialPersistence` contract.
Prior targeted revision: 2026-05-26 — **AI Factory retired entirely.**
The `.ai-factory/` directory, `.ai-factory.json` install manifest,
`.claude/skills/aif-*` (Claude variant) and `.github/skills/aif-*`
(Copilot variant) skill packs, and the `.claude/agents/` subagent fleet
(loop-*, *-sidecar, plan-*, implement-*, commit-preparer, docs-auditor)
were removed from the repository. Coding workflow now runs through
`task` + `worktree.sh` + guard hooks; AI tooling rules live in
`AGENTS.md`. External references in AGENTS.md, `crates/action/README.md`,
`crates/engine/src/lib.rs`, `crates/engine/tests/scoped_resources.rs`,
the maintainers' private design vault, ADR-0046, ADR-0050, this file, and the recon
working notes were rewritten in the same change. Earlier AI Factory
artifacts survive in `git log` only.
Prior: 2026-05-26 — **Crate inventory truth pass:** removed ghost rows for crates that no longer exist (`nebula-runtime`, `nebula-telemetry` — merged into `nebula-metrics` per ADR-0046; `nebula-testing` — never landed); added missing rows for crates that do exist (`nebula-storage-port`, `nebula-storage-loom-probe`, `nebula-tenancy`, `nebula-credential-vault`, `nebula-credential-testutil`). README crate map and `.github/copilot-instructions.md` synced in the same change.
Prior: 2026-05-20 — **M12.2 nebula-credential + nebula-credential-runtime stabilize sweep:**
`nebula-credential` API stability `frontier → stable` (error taxonomy reshape, SecretBox migration, ValidatedCredentialBinding, resolve_for_slot seam, fallback-on-interrupt, three-registry probe, dyn-compat probe, AuthStyle moved to scheme::oauth2, testutil extracted, ADR-0084 defers proactive refresh to 1.1). `nebula-credential-runtime` row added at `stable` (ADR-0066 facade extracted; all M12.2 hardening items in production path).
Prior: 2026-05-15 — **nebula-api Phase 0 structural refactor (behavior-neutral):**
worktree `restructure` (branch `refactor/api-restructure`) converts `nebula-api` from a
mixed lib+bin crate into a **pure library**; a new `apps/server` workspace member
(`nebula-server` crate) becomes the composition root with a single binary selecting
transport via `--transport=api|webhook|realtime|all`. Internal reorganization: god-files
split (`config.rs` → `config/`, `errors.rs` → `error/`, `middleware/idempotency.rs` →
`middleware/idempotency/`); `services/` renamed `transport/`; per-domain module structure
introduced under `domain/` (§12.7 knife seam); `simple_server.rs` example relocated to
root `examples/` member. Behavior-neutral: 239 total nextest tests green (236 `nebula-api`
+ 3 `nebula-server`), OpenAPI 3.1 spec and operationIds byte-identical (ADR-0047 drift
tests green), knife §13 green. The 501 honest stubs (`me/*`, `org/*`,
`execution/{terminate,restart}`, `resource/*`) are unchanged — Phases 1–4 will implement
the engine-honored subset. `nebula-system` crate row removed (crate deleted, orphan —
commit `6f5e72e9`). MATURITY rows: `nebula-api` note updated; `nebula-server` row added.
Prior: 2026-04-26 — **credential П2 refresh coordination L2 landed:**
worktree `worktree-credential-p2` lands cross-replica refresh coordination per sub-spec
ADR-0041 (refresh coordination; design archived — see the maintainers' private design vault) in
6 stages — Stage 1 storage infrastructure (`RefreshClaimRepo` trait + 3 impls + migrations
0022/0023 + loom CAS probe); Stage 2 engine refactor (`L1RefreshCoalescer` private + new
outer two-tier `RefreshCoordinator` composing L1 + L2 claim repo + sentinel set before
IdP POST); Stage 3 originally shipped sentinel N=3-in-1h as a lossy observation and was later
closed by owner-qualified migration 0054 plus atomic incident/aggregate convergence. The
`reauth_required` field is now persisted both for exact provider rejection and threshold
escalation; Stage 4 observability (5 metrics + 3 spans + 3
audit events) + nightly chaos test (3 replicas × 100 creds × 10 min); Stage 5 doc sync.
`nebula-credential` Engine integration handles the multi-replica mid-refresh race through
the durable claim repo and atomic reauthentication escalation. Closes n8n #13088 class production race
where rotated `refresh_token_v2` invalidates `refresh_token_v1` on a parallel replica.
The concrete shared-L2 chaos harness lives in `nebula-storage`, is always ignored by ordinary
test gates, and nightly CI opts into its 10-minute plane with `--features chaos-full
--run-ignored only`. Public
API breaking change: `AuditOperation` lost `Copy` derive. PRODUCT_CANON anchor
`#132-rotation-refresh-seam` fixed in this PR (out-of-band cleanup).
Tracked under PR [#583](https://github.com/vanyastaff/nebula/pull/583) (squash-merge to `main`).
Prior: 2026-04-26 — **credential П1 trait scaffolding landed:**
worktree `worktree-credential-p1` lands the validated CP5/CP6 trait shape per
Tech Spec §15.4-§15.8 in 8 stages — capability sub-trait split (Tech Spec §15.4
— `Interactive`/`Refreshable`/`Revocable`/`Testable`/`Dynamic` replace 4 capability bools);
`AuthScheme` sensitivity dichotomy (§15.5 — `SensitiveScheme: AuthScheme + ZeroizeOnDrop`
vs `PublicScheme: AuthScheme`); fatal duplicate-KEY registration (§15.6 —
`Result<(), RegisterError>`); `SchemeGuard`/`SchemeFactory` refresh hook (§15.7);
capability-from-type authority shift (§15.8 — `iter_compatible(required: Capabilities)`).
ADR-0035 phantom-shim canonical form via `#[capability]` proc-macro and `#[action]`
attribute. 10 mandatory landing-gate compile-fail probes + 1 runtime probe green.
`nebula-credential-builtin` scaffold present (concrete catalog types land in flagship milestone 1).
Tech Spec frontmatter status flipped to «П1 in-implementation 2026-04-26»; §16.5.1
implementation tracker entry added; 5 architectural register rows flipped to
`in-implementation`; 5 stage5-followup process rows resolved.
Prior: 2026-04-24 — **credential scheme pruning + honest multi-replica status:**
removed `FederatedAssertion`/`OtpSeed`/`ChallengeSecret` schemes (Plane A / integration-internal);
removed corresponding `AuthPattern` variants (`FederatedIdentity`/`OneTimePasscode`/`ChallengeResponse`);
`nebula-credential` Engine integration downgraded `stable → partial` honestly — single-process
refresh coordination only, multi-replica race handling tracked in Spec H0. Archived 8-file
credential redesign exploratory drafts (archived — see the maintainers' private design vault) with STATUS.md
(not adopted: Q1 compile test + 4-agent review converged).
Prior: 2026-04-23 — **API routing infrastructure (spec 05):**
`nebula-core` gains 4 public modules (`role`, `permission`, `tenancy`, `slug`);
`nebula-api` gains tenant-scoped routes, RBAC/tenancy/CSRF middleware, cursor
pagination, new port traits, extended `ApiConfig`, 10 new `ApiError` variants,
6 new route files, 7 new handler files with TODO stubs.
Prior: 2026-04-23 — **nebula-credential architecture cleanup:**
retry dedup (→ `nebula-resilience`), `oauth2/` flattening, `accessor/`+`metadata/`
flattened to root modules, `AuthScheme`/`AuthPattern` moved to `nebula-core`,
eventbus removed, `ExternalProvider`/`CredentialMetrics`/prelude added,
`Guard`/`TypedGuard` on `CredentialGuard`, DYNAMIC credential support,
historical store-impl gating (then named `test-util`; concrete stores now live
in `nebula-storage`), rotation orchestration → engine, OAuth HTTP →
api/engine, `Cargo.toml` dep diet.
Prior: 2026-04-22 — **Test stack:** workspace `dev-dependencies` for
`insta`, `pretty_assertions`, `rstest`, `wiremock`, `mockall`, `assert_cmd`, `predicates`,
`assert_fs`; cross-links from `QUALITY_GATES` / `PRODUCT_CANON` §15;
example tests in `nebula-api`, `nebula-credential`, `nebula-storage`, `nebula-cli`.
Prior: 2026-04-21 — **P6–P11 credential cleanup:** add
credential cleanup P6–P11 plan (archived — see the maintainers' private design vault; ADR-0032 pointer, spec §12
rolled-up status: storage/engine/API phases landed); P1–P5 plan links to it; `credential/Cargo.toml`
tokio comment corrected (resolver/executor in engine).
Prior: 2026-04-21 — `nebula-credential`: trim `rotation/mod.rs` rustdoc noise;
fix `store_memory` / utility-module comments in `lib.rs`; README **Architecture cleanup status**
(ADR-0032 trait home, remaining `oauth2/flow.rs` follow-up). No API removal — cleanup was
already landed in P1–P8; deleting contract/runtime files would break the crate.
Prior: 2026-04-21 — ADR-0033 **implementation start**: `crate`-level `//!` docs
for Plane A vs Plane B (`nebula-api` `middleware::auth` vs `credential` / `routes::credential`;
`nebula-credential` `Credential` trait; `nebula-engine::credential`).
Prior: 2026-04-21 — `docs/INTEGRATION_MODEL.md` **correctness**: `AuthScheme` / `AuthPattern`
now canonical in **`nebula-core::auth`**, re-exported by `nebula-credential`;
`SecretString` / `CredentialEvent` remain in **`nebula-credential`**. `MATURITY.md` Plane B
wording includes **`AuthPattern`** alongside **`AuthScheme`**.
Prior: 2026-04-21 — `docs/INTEGRATION_MODEL.md` adds an **industry reference**
subsection (n8n credential taxonomy vs Nebula Plane B axes: acquisition /
`AuthScheme` / `AuthPattern` / persistence). Illustrative bucket counts from a public codebase;
not a Nebula API surface.
Prior: 2026-04-21 — ADR-0033 (historical)
names **Plane B (integration credentials)** vs future Plane A / `nebula-auth`, and
documents acquisition vs `AuthScheme` / `AuthPattern` vs persistence. Cross-links in
`docs/INTEGRATION_MODEL.md` and `crates/credential/README.md`.
Prior: 2026-04-21 — OAuth2 HTTP transport split: `nebula-credential`
gains Cargo feature `oauth2-http` (default on) with optional `reqwest`;
authorization URL construction lives in `oauth2/authorize_url.rs` without HTTP.
CI checks `cargo check -p nebula-credential --no-default-features`. Aligns with
ADR-0031 incremental relocation of token exchange out of the contract crate.
Prior: 2026-04-21 — P10 slice of credential cleanup completed:
feature-gated API OAuth controller landed (`/credentials/:id/oauth2/auth`,
GET/POST callback), callback path now persists exchanged OAuth2 state into
`oauth_credential_store`, and callback tests cover both create and overwrite
paths (`callback_persists_oauth_state_in_credential_store`,
`callback_overwrites_existing_oauth_state`). With P8/P9/P10 landed, the
`nebula-credential` row now marks Engine integration as `stable`; `nebula-api`
remains `partial` while OAuth remains optional behind `credential-oauth`.
Prior: 2026-04-21 — P8 slice of credential cleanup: engine-owned
`credential` runtime surface landed (`CredentialResolver`, `CredentialRegistry`,
`execute_resolve`/`execute_continue` and pending-lifecycle coverage under
`crates/engine/tests/credential_pending_lifecycle_tests.rs`). Legacy runtime
modules (`resolver.rs`, `registry.rs`, `executor.rs`) were removed from
`nebula-credential`; crate now keeps contract/types/primitives while runtime
orchestration lives in `nebula-engine`.
Prior: 2026-04-20 — P4 of credential cleanup: `AuthPattern`,
`AuthScheme`, `CredentialEvent`, and `CredentialId` migrated from
`nebula-core` into `nebula-credential` (credential-specific types no longer
pollute the cross-cutting base). Consumers updated: `nebula-action`,
`nebula-plugin` (tests), `nebula-resource` (now depends on `nebula-credential`
for `AuthScheme`); `nebula-sandbox`, `nebula-engine`, `nebula-runtime`,
`nebula-sdk` carried no direct references. The `#[derive(AuthScheme)]` and
`#[derive(Credential)]` proc-macros emit `::nebula_credential::...` paths,
resolved inside the credential crate itself via `extern crate self as
nebula_credential`. Spec:
credential architecture cleanup design (archived — see the maintainers' private design vault).
Both crate rows (`nebula-core`, `nebula-credential`) remain `frontier` per
canon decision to hold off API-stability bumps.
Prior: 2026-04-20 — Plugin load-path stabilization
slice B landed: `Plugin` trait returns runnable `Arc<dyn Action|Credential|Resource>`,
`PluginManifest` moved to `nebula-metadata` with `ManifestError` companion,
`PluginMeta` deleted from the SDK, `ResolvedPlugin` per-plugin wrapper
enforces the namespace invariant at construction, multi-version runtime
registry (`PluginType` / `PluginVersions`) dropped (YAGNI — zero
production consumers), `PluginRegistry` simplified + gains
`all_*` / `resolve_*` aggregate accessors, wire protocol bumped to v3
with full manifest + per-action `ValidSchema` per action, `plugin.toml`
parsed at discovery with `[nebula].sdk` semver-constraint check,
`RemoteAction` wraps `ProcessSandboxHandler` as `impl Action`,
`DiscoveredPlugin: impl Plugin` is the host-side adapter.
Workflow-config-sourced `PluginCapabilities` enforcement at the broker
remains open under ADR-0025 slice 1d. See ADR-0027.
Prior: 2026-04-19 — Phase 1 of Rust 1.75–1.95 adoption complete: `once_cell` workspace dependency dropped (`LazyLock`/`OnceLock` fully adopted); ~60 `#[allow]` attrs flipped to `#[expect]` across 18 crates (Phase 1b free-lunch sweep), reducing total `#[allow]` from 116 to 56. Phases 2–5 (inherent AFIT, dynosaur, precise-capture, late polish) remain. Prior: 2026-04-19 (nebula-metadata row added; `compat.rs` extracted to BaseCompatError + validate_base_compat; action / credential / resource wired to the shared check). Prior: 2026-04-19 (ADR-0008 B1 / ADR-0017 follow-up: `pg::PgControlQueueRepo` landed — Postgres now honors the durable control plane via `FOR UPDATE SKIP LOCKED` and a concurrent-safe `reclaim_stuck` CAS; in-memory + Postgres share one behavioral parity test suite). Prior: 2026-04-19 (ADR-0008 A3 landed: engine cancel registry + dispatch_cancel / dispatch_terminate wired end-to-end; ADR-0016 documents the cooperative-cancel contract and the forced-shutdown gap).
