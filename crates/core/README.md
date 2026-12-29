---
name: nebula-core
role: Shared Vocabulary (identifiers, keys, auth primitives, scope system, context contracts)
status: frontier
last-reviewed: 2026-04-23
canon-invariants: []
related: [nebula-error, nebula-schema, nebula-action, nebula-resource, nebula-credential]
---

# nebula-core

## Purpose

Every crate in the Nebula workspace needs stable, opaque handles for executions, workflows, users,
and resources. Without a single home for these identifiers and keys, each crate invents its own
ULID newtype, scope concept, or auth enum — and they diverge. `nebula-core` is the one crate every
other crate can safely depend on for shared vocabulary: typed identifiers, normalized keys, scope
levels, auth scheme enums, context contracts, and lifecycle signals.

## Role

**Shared Vocabulary** — the vocabulary layer at the bottom of every other crate in the workspace
(cross-cutting infrastructure per `AGENTS.md` layer direction). Pattern: *Layered Architecture with
cross-cutting infrastructure* (Fundamentals of SW Architecture). This crate sits below Core in the
stack; nothing here depends upward. Changing any of these identifiers or keys cascades across the
workspace — extend `nebula-core` deliberately (canon §3.10).

## Public API

- `ExecutionId`, `ExecutionContractBundleId`, `WorkflowId`, `WorkflowVersionId`, `OrgId`, `WorkspaceId`, `UserId`, `ServiceAccountId`, `ResourceId`, `CredentialId`, `TriggerId`, `TriggerEventId`, `AttemptId`, `InstanceId`, `SessionId`, `QuestionId` — prefixed ULID typed identifiers, all defined in this crate.
- `PluginKey`, `ActionKey`, `CredentialKey`, `ParameterKey`, `ResourceKey`, `NodeKey` — normalized string keys with validation.
- `ScopeLevel`, `Scope`, `Principal`, `ScopeResolver` — hierarchical scope system (Global → Organization → Workspace → Workflow → Execution).
- `Context` trait, `BaseContext`, `BaseContextBuilder` — base context with capability traits (`HasCredentials`, `HasResources`, `HasMetrics`, `HasEventBus`, `HasLogger`).
- `ResourceAccessor`, `CredentialAccessor`, `Logger`, `MetricsEmitter`, `EventEmitter`, `Clock` — capability accessor traits injected through context.
- `Guard`, `TypedGuard` — RAII guard traits for scoped resource/credential wrappers (module `guard`). Debug helpers: `debug_redacted`, `debug_typed`.
- `AuthScheme`, `AuthPattern` — open auth scheme trait and credential classification enum (module `auth`). Canonical home; re-exported by `nebula-credential` for discoverability.
- `LayerLifecycle`, `ShutdownOutcome` — lifecycle signal types.
- `TraceId`, `SpanId` — observability identity types.
- `CoreError` — typed error for this crate (thiserror, no anyhow).
- `OrgRole`, `WorkspaceRole`, `effective_workspace_role` — organization and workspace role enums for RBAC (module `role`).
- `Permission` — granular permission definitions (module `permission`). `PermissionDenied` — access-control error type (module `tenancy`).
- `TenantContext`, `WorkspaceGrant`, `ResolvedIds` — multi-tenant context, workspace-bound role grants, and resolved organization/workspace IDs (module `tenancy`).
- `Slug`, `SlugKind`, `SlugError`, `is_prefixed_ulid()` — validated slug strings for human-readable identifiers (module `slug`).
- `ExecutablePlanRevisionId`, `ExecutionContractBundleFingerprint`, `PluginSetId`,
  `WorkerFlavorRevisionId`, `ArtifactSetDigest` — default-public opaque 32-byte transport
  identities with strict lowercase 64-hex wire encoding. Derivation, hashing policy, and
  operational interpretation belong to their owning crates. In particular, `PluginSetId` is an
  independent plugin-set pin; the ID alone is not proof of schemas, runtime behavior, artifact
  authenticity, authorization, or a complete frozen registry.

Credential-specific vocabulary (`CredentialEvent`) lives in `nebula-credential`. `CredentialId` is defined in this crate (module `id`). The `AuthScheme` trait and `AuthPattern` enum are canonical in this crate (module `auth`); `nebula-credential` re-exports them for discoverability.

## Contract

- **[L1-§3.10]** Identifiers and keys in this crate are the stable, opaque handles shared by every other crate. Changing their representation cascades across the workspace.
- **[L2-§12.5]** No secret material may appear in log output or error strings. Credential material (`SecretString` and related wrappers) lives in `nebula-credential`, not here. Test coverage: see `docs/MATURITY.md`.
- Transport digest types define type separation and canonical wire encoding only. They do not
  select a hash algorithm, canonicalize manifests, prove referenced content, or grant
  capabilities.

## Non-goals

- Not a validation system — see `nebula-schema` for schema and `nebula-validator` for rules.
- Not an error taxonomy — see `nebula-error` for `NebulaError`, `Classify`, and `ErrorCategory`.
- Not a resilience pipeline — see `nebula-resilience`.
- Not a storage or persistence layer — types here are vocabulary; persistence lives in `nebula-storage`.

## Maturity

See `docs/MATURITY.md` row for `nebula-core`.

- API stability: `frontier` — identifiers and keys are stable and in active use; context and accessor traits are still evolving as the integration model solidifies. Role, permission, tenancy, and slug modules are new and may see breaking changes.
- Identifier types are load-bearing and unlikely to change; context capability traits may gain new associated methods.
- New modules (`role`, `permission`, `tenancy`, `slug`) are actively used by `nebula-api` routing infrastructure.

## Related

- Canon: `docs/PRODUCT_CANON.md` §3.10 (shared vocabulary), §12.5 (secrets / redaction).
- Integration model: `docs/INTEGRATION_MODEL.md` §1 (identifier usage across concepts).
- Siblings: `nebula-error` (error taxonomy used by this crate), `nebula-schema` (configuration schema).

## Appendix: Identifier Conventions

All ID types use prefixed ULIDs via the `domain-key` crate (no direct `uuid` dependency).
All ID types are `Copy`, support `new()`, `nil()`, `parse(&str)`, serde, and re-export
`UlidParseError` for parse error handling.

Prefix examples: `ExecutionId` → `exe_01J9…`, `ExecutionContractBundleId` → `ecb_01J9…`,
`WorkflowId` → `wf_01J9…`.

### Prelude

```rust
use nebula_core::prelude::*;

let execution_id = ExecutionId::new();
```
