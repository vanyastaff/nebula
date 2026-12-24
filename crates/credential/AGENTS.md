# nebula-credential — Agent orientation
> Local guide for `crates/credential/`. Read [root AGENTS.md](../../AGENTS.md) first;
> this guide adds crate-specific rules. Design and status: [README.md](README.md).

**Purpose:** The typed Credential Contract — declares the split between stored `State` (encrypted at rest) and projected auth `Scheme` (what action code receives). Runtime resolve/refresh/rotation **orchestration** lives in `src/runtime/` and `CredentialService` (ADR-0092). `apps/server` owns production management, key, catalog, refresh, and authority adapters; worker composition may build the read/project-only `CredentialProjectionRuntime` over the same secure persistence boundary. `nebula-api` retains only unsupported `test-util` fixtures; `nebula-engine` consumes typed runtime seams, and neither duplicates projection or refresh logic.
**Layer:** Shared-infra (credential contract) — importable by Exec/API/Business per the `deny.toml` `[bans].deny` `wrappers` allowlist; depends only on Core + cross-cutting (root AGENTS.md → Layered Dependency Map).

## Common Tasks

| Task | Steps |
|------|-------|
| Add a credential or scheme | Implement the scheme's `AuthScheme`/sensitivity contract; define the type with `#[credential]` and contribute it from a plugin (`Plugin::credentials`; built-ins from `nebula-plugin-core`). That is the only registration: `PluginRegistry::freeze` fills the `CredentialRegistry` the server and the worker run. Never list types in a composition root. |
| Add a new capability | Add sub-trait in `src/contract/` and its operation in `src/service/ops.rs` — capabilities are sub-trait membership, never const flags; the bits come from the operations a type declares. Duplicate-KEY `register` is fatal. |

## Commands

- Feature flags: `rotation` (gated, evolving)
- `tests/compile_fail_*.rs` encode capability, sensitivity, guard, slot, and service-management visibility invariants. For a timeout, reproduce the affected target with `cargo test -p nebula-credential --test <target>` to distinguish compilation cost from a hang, then rerun the required nextest check. Never accept a timeout as passing evidence.

## Key files

- `src/lib.rs` — flat root re-exports are the canonical surface (`use nebula_credential::SecretString`); submodules are escape hatches only.
- `src/contract/` — `Credential` base trait + capability sub-traits (`Interactive`/`Refreshable`/`Revocable`/`Testable`), `CredentialRegistry`, resolve types.
- `src/scheme/` — `AuthScheme` base + `SensitiveScheme`/`PublicScheme` dichotomy (§15.5) + 9 built-in scheme types.
- `src/oauth2/` — the OAuth2 protocol: `service.rs` names a service and its deviations, `login.rs` and `renewal.rs` run the two exchanges, `request.rs` composes, `answer.rs` reads, `state.rs` stores. `src/credentials/oauth2.rs` holds only the form of the generic type; a named service is a type in `nebula-plugin-services`. A quirk of a provider's answer belongs in `answer.rs` with a test that quotes it. The fields of `OAuth2State` are the stored row: changing one makes every stored OAuth2 credential unreadable.
- `src/secrets/` — `SecretString`, `CredentialGuard`, PKCE helpers (AES-GCM crypto moved out, see below).
- `src/runtime/refresh/` — `RefreshCoordinator` (L1 single-flight, durable L2 claim, reclaim sweep, scheduler). `src/service/capabilities.rs` is its only caller: there is one refresh path, do not add a second.
- `src/service/facade.rs` — `CredentialService` construction; public technical reads and slot projection, crate-private management operations.
- `src/runtime/projection/` — shared read-only slot projection and worker composition; service adapters delegate here.
- `src/scope.rs` — shared tenant identity/authentication binding.
- `src/service/controller.rs` — one-decision authority boundary; `src/service/crud.rs` — semantic mutations and property validation.
- `src/lifecycle.rs` — `CredentialLifecycleState`, the public status of a stored credential.

## Conventions & never-do

- **No expression execution for credential properties.** Decode property JSON as
  literal `AuthoredValue` under the declared `C::Config` schema, consume it
  through `validate` and `resolve_data`, decode `C::Config` once at the trusted
  secret-aware boundary, and pass `&C::Config` to provider resolve. Never run
  `ValidValues::resolve` against workflow context. Template-like data stays literal;
  executable nodes are rejected. Secret values cannot depend on runtime workflow
  state (seam: `tests/properties_pipeline.rs`).
- **Properties are declarations, not proofs.** `Properties` is the schema-bearing
  type; unknown test doubles use `serde_json::Value`, never `ResolvedValues`.
  Fixtures construct proof through `schema_of::<C::Config>()`, literal
  ingestion, consuming validation, and `resolve_data`; no fake `Any` proof for
  a concrete credential. Assert required-field and type rejections at the schema
  boundary, including canonical paths and codes, before a provider can be called.
- **Declared secrets are already protected at dispatch.** Built-in secret fields use
  zeroizing `SecretString`. Typed decoding uses the separately named
  `into_typed_exposing_secrets` boundary once; ordinary `into_typed` refuses secrets.
  Keep decoder causes and public reports redacted, and never repeat transforms on
  prepared values.
- **Catalog construction is checked.** `Credential::metadata` returns a
  schema-free `Metadata` from `Component::metadata()`; registry admission derives the one
  canonical schema from `C::Config` through fallible `schema_of`. Propagate
  admission failures before registration or dispatch; do not panic or
  substitute an empty schema.
- **Crypto lives in `nebula-crypto`** (ADR-0088): import AES-256-GCM/`EncryptedData`/`encrypt_with_aad` from there, NOT this crate. AAD-free `encrypt` is deliberately unexposed (SEC-11). The object-safe persistence contract and port-local rows live in `nebula-storage-port`; the sole backend/decorator implementations live in `nebula-storage`. On the supported authenticated HTTP management path, `CredentialController` derives mandatory owner-bound selectors only after authority allows the command. Technical runtime/service paths still accept `TenantScope`; making the controller plus operation ledger the sole semantic writer is K3 debt.
- **Capabilities are sub-trait membership, never const flags** — duplicate-KEY `register` is fatal in debug AND release; a declared-but-unimplemented capability is a compile error. Don't reintroduce capability bools or per-trait `*_schema` (schema = `Properties: HasSchema`, read via `schema_of`).
- `CredentialState` requires `ZeroizeOnDrop`; `Debug` redacts secrets; `CredentialGuard` is `!Clone` and drop-zeroizes.
- Use authority is the backend-authored admission epoch in `CredentialOperationStatus::Open`: a projection is admitted at the epoch read with its material (`CredentialGuardMetadata::admission_epoch`), and a consumer must not keep using it once the credential reports another. Display edits and retry-gate writes send `Preserve` (no bytes); the durable reauthentication decision sends `Advance { Unchanged }`; only resolved material sends `Advance { Replace }`.
- Refresh authority is the backend-authored material epoch, not serialized-byte equality or the general row version. Display/gate transitions preserve it; explicit material/reconnect, every durable reauthentication decision, and every successful refresh advance it even for byte-identical data and clear the old gate. A refresh with an unknown provider outcome stores a growing pause (`RefreshRetryGate::OutcomeUnknown`) before it releases the claim, and is repeated; never release over nothing stored, and never repeat a revoke. Exact local finalization failures remain distinct from `OutcomeUnknown` for both winners and payload-free L1 waiters, and both retain the claim fail-closed.
- First-party management/refresh wiring belongs in `apps/server`; worker wiring is limited to `CredentialProjectionRuntime` and must not construct refresh, reclaim, or management authority. Its one write is `report_refusal`, which brings a refresh forward (`CredentialMaterialTransition::Expire`) and leaves it to the server's scheduler; it must never contact a provider or set `reauth_required`. `nebula-api::ports::credential_service_factory` is an unsupported `test-util` fixture and must never acquire production or provider policy.
- Supported authenticated HTTP management calls enter through `CredentialController`: one injected `CredentialTenantAuthority` decision, then one privately minted owner-bound command. Port-local owner/selector constructors and `CredentialPersistence` are public technical data/contracts, not authority and not supported SDK/API surfaces. Never add `None == admin`, expose those handles to handlers/integrations, or describe K1 as the K3 sole-writer/ledger closure.
- Service management operations (`create`, `update`, `delete`, `test`, `refresh`, `revoke`, `resolve`, `reauthorize`, `continue_resolve`) are crate-private. External callers submit `CredentialCommand` through `CredentialController`; do not reopen direct service operations for fixtures. Public technical reads, binding validation, and slot projection remain available.

## Change checks

| Change | Relevant evidence |
|--------|-------------------|
| Validation and secrecy | [properties_pipeline](tests/properties_pipeline.rs), [redaction](tests/redaction.rs), [serde_redaction](tests/serde_redaction.rs). |
| Capability registration | [registry_capabilities_iter](tests/registry_capabilities_iter.rs), [runtime_duplicate_key_fatal](tests/runtime_duplicate_key_fatal.rs), and the affected compile-fail suite. |
| Refresh and persistence boundary | [refresh_routing_architecture](tests/refresh_routing_architecture.rs) and `src/service/refresh_tests/` (races through the service), plus the affected storage refresh/lifecycle tests; local runtime tests alone do not prove backend atomicity. |
| Service management visibility | [compile_fail_service_mutations_private](tests/compile_fail_service_mutations_private.rs); controller tests separately cover authority and dispatch. Visibility alone does not prove operation-ledger idempotency or a global sole-writer boundary. |

## See also

- `docs/DESIGN.md` — current K1 authority and K2 persistence boundary plus explicit K3/K4
  follow-up work
- `README.md` — current shipped design (v4 / Phase 5 trait shape, §15.4–15.8, migration recipe)
- Canon §3.5 / §12.5 / §13.2; ADR-0081; ADR-0088 (crypto split), ADR-0033 (Plane B, in `HISTORICAL.md`)
