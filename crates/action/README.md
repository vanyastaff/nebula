---
name: nebula-action
role: Action Trait Family + Execution Policy Metadata (Ports & Adapters)
status: frontier
last-reviewed: 2026-04-29
canon-invariants: [L1-3.5, L2-11.3, L2-13.4, L2-13.5]
related: [nebula-core, nebula-schema, nebula-credential, nebula-resource, nebula-resilience, nebula-plugin]
---

# nebula-action

## Purpose

Workflow nodes need a typed contract between "what this step does" and "how the engine orchestrates it." Without one, every action re-invents credential plumbing, retry folklore, and checkpoint placement — and the engine cannot enforce guarantees across them. `nebula-action` defines that contract: a trait family (`StatelessAction`, `StatefulAction`, `TriggerAction`, `ResourceAction` and DX specializations) that determines iteration semantics, trigger lifecycle, and graph-scoped resource supply; plus `ActionDefinition` that carries the static descriptor (key, ports, parameters, isolation, category) the engine uses for discovery, validation, and dispatch. Action authors describe what their node does via slot-binding fields and a typed `Self::Input`; the engine wires, validates, and executes.

## Role

**Action Trait Family + Execution Policy Metadata (Ports & Adapters pattern)**. Core types and traits live here; the engine dispatches actions **in-process** (`InProcessRunner`). Process/WASM isolation is a non-goal (ADR-0091, `docs/PRODUCT_CANON.md` §12.6).

Pattern inspiration: *Ports & Adapters / Hexagonal Architecture* — action authors program to traits; the engine wires driver adapters. Adding a new trait family requires a canon revision (§3.5, §0.2).

## Public API (v4 — M6 / dependency redesign, 2026-04-29)

The v4 surface lands per ADR-0042 (binding mechanism), ADR-0043 (dependency declaration DX), ADR-0044 (Resource::Credential supersession), and ADR-0045 (EventTrigger scope deferral). Phase 0–10 of the M6 plan.

### Base `Action` trait — `Sized + type Input/Output + static fns`

```rust
pub trait Action: Sized + Send + Sync + 'static {
    const KEY: &'static str;                      // identity, declared once
    type Input:  HasSchema + DeserializeOwned + Send + Sync;
    type Output: HasSchema + Serialize         + Send + Sync;

    fn metadata()       -> ActionMetadata;      // keyless catalog metadata
    fn dependencies()   -> &'static Dependencies;  // slot-binding metadata
}
// No schema method — the `Input`/`Output: HasSchema` bound is the single
// source of truth; read it via `nebula_schema::schema_of::<A::Input>()`
// (ADR-0052 P3).
```

`Action` is **not object-safe** — `dyn Action` will not compile. Engine dispatch goes through `ActionFactory` + `ActionHandle` (see below).

Catalog admission is fallible: `HasSchema::schema()` and `schema_of::<T>()`
return `Result<ValidSchema, ValidationReport>`. Structural factory constructors
stamp `Action::KEY`, derive both schemas, stamp the action kind, validate the
package once, and retain the resulting immutable definition.
`ActionFactory::definition()` returns the shared `Arc<ActionDefinition>` by
reference. Admission fails when the input form names an option source that is not
registered, or one that works with a credential of a type for which the action
does not have exactly one slot; `ActionFactory::loaders()` hands the registered
ones to whoever serves the form. Propagate factory construction errors before
publishing a catalog entry.

Typed input and output roots retain their serde shape. Unit values serialize as
`null`, empty-braced records as `{}`, and primitives have known scalar schemas.
Factories do not turn supplied objects into unit values or parse literal strings
as expressions. `serde_json::Value` declares an intentionally unknown root.

Erased handles accept `ActionInput::Raw(Value)` or `ActionInput::Resolved(ResolvedValues)`.
Raw ingress uses the admitted schema's `values_from_wire`, `validate`, and no-engine
`resolve_data` path. Resolved input must match the complete declared schema, including
rules and preparation metadata; adapters consume that proof without preparing it again.
Neither variant exposes its payload through `Debug`.

Aliases, transforms, rules, and secret promotion belong to schema preparation.
Typed decoding uses `into_typed_exposing_secrets` at this trusted action boundary.
Control adapters pass the declared Rust input type to `ControlAction::evaluate` and
serialize only `ControlOutcome<A::Output>`. Raw JSON handler entrypoints remain literal-only. Public input errors
contain fixed diagnostics, never schema payloads or serde causes.

An action's key is `Action::KEY`, declared once on the type; `key_of::<A>()`
returns it as a typed `ActionKey` and fails the build on an invalid literal.
`ActionMetadata::new(metadata_name!("Echo"), description)` constructs the
author's keyless metadata; `try_new(name, description)` checks dynamic display
names. A factory stamps the key at admission and yields an `ActionDefinition`.
Action macros retain the complete SemVer, including prerelease and build fields.
Read identity and lifecycle through `base.key()`, `base.name()`,
`base.version()`, `base.schema()`, `base.maturity()`, and `base.deprecation()`.
Use `mark_experimental`, `mark_beta`, `mark_stable`, or a typed
`DeprecationNotice` through `with_deprecation` for lifecycle changes; a notice takes
precedence regardless of setter order. Schema compatibility remains conservative
equality, separate from expression-edge assignability.

**Catalog migration:** `with_categories` and `add_link` accept typed catalog
values. `with_icon`, `with_inline_icon`, and `with_url_icon` use the shared
`Icon` representation; there is no separate `icon_url` field. `with_documentation_url`
authors the Overview link. Tags are trimmed, sorted, and deduplicated; categories
and links are also canonicalized. Serialized
metadata now has a nested `base` with required `metadata_wire_version: 2`.
`RecordedActionDefinition` rejects old flat/unversioned records and compares every
shared field and action-specific field against fresh factory admission, including
same-SemVer catalog changes. Use its bounded `from_slice`/`from_reader` APIs for
raw ingress; direct serde is structural validation, not a parser-allocation bound.
See [catalog construction and wire migration](../../docs/INTEGRATION_MODEL.md#catalog-construction-and-wire-migration)
for limits and the separation from durable plugin records.

### Sub-traits — execution shapes inherit `<Self as Action>::Input/Output`

| Trait | Shape | Method |
|---|---|---|
| `StatelessAction` | one-shot pure | `async fn execute(&self, input: Self::Input, ctx) -> Result<ActionResult<Self::Output>, ActionError>` |
| `StatefulAction` | iterative | `async fn execute(&self, input, state: &mut Self::State, ctx) -> Result<ActionResult<Self::Output>, ActionError>` |
| `TriggerAction` | start/stop trigger | `async fn start(&self, input, scheduler, ctx)` + `async fn stop(&self)` |
| `ResourceAction` | scoped resource provider | `Output = ResourceProduces<Self::Resource>`; `configure` / `cleanup` |
| `ControlAction` | flow-control (If, Switch, NoOp, Stop, …) | desugared to a stateless surface |
| `PaginatedAction` / `BatchAction` | DX over `StatefulAction` | cursor / chunk patterns |
| `WebhookAction` / `PollAction` | DX over `TriggerAction` | webhook + interval polling |

### Slot-binding fields — `#[resource]` / `#[credential]` per-field attrs

Action structs hold **only slot fields** (resources + credentials). User-facing form data lives on `Self::Input` (a separate `#[derive(Schema, Deserialize)]` companion struct).

```rust
use nebula_action::{Action, CredentialHandle, StatelessAction};
use nebula_resource::call::ResourceHandle;
use nebula_schema::Schema;
use serde::{Deserialize, Serialize};

#[derive(Schema, Deserialize)]
struct SendTelegramInput {
    #[property(display(label = "Chat ID"))]
    chat_id: i64,

    #[property(display(label = "Text"), validate(length(max = 4096)))]
    text: String,
}

#[derive(Schema, Serialize)]
struct MessageId(i64);

#[derive(Action)]
#[action(
    key = "telegram.send",
    version = "1.0",
    input  = SendTelegramInput,
    output = MessageId,
)]
struct SendTelegram {
    #[resource(key = "bot")]
    bot: ResourceHandle<TelegramBot>,
    #[credential(key = "auth")]
    token: CredentialHandle<TelegramCredential>,
}

impl StatelessAction for SendTelegram {
    async fn execute(
        &self,
        input: SendTelegramInput,
        ctx: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<nebula_action::ActionResult<MessageId>, nebula_action::ActionError> {
        // `SendMessage` is the bot's `Operation` (`EFFECT = Effect::Write`): the
        // unit checks out the client per attempt and the engine journals it.
        let id = self
            .bot
            .submit(SendMessage { chat_id: input.chat_id, text: input.text })
            .await?;
        Ok(nebula_action::ActionResult::ok(MessageId(id)))
    }
}
```

A `#[resource]` field holds a `ResourceHandle<R>` (or `Option<ResourceHandle<R>>`) —
since 0.27.0 the only resource capability an action can name. A `ResourceGuard<R>`
slot is refused at compile time ("`ResourceGuard<T>` slots were removed in 0.27.0;
hold `ResourceHandle<T>` — a lease bypasses the effect journal"); raw leases stay a
host-only capability of the resource manager and the engine.

**Why slots-only on `Self`?** Eliminates `self.text` vs `input.text` ambiguity at compile time. `Self` carries deps; `Self::Input` carries form data. Single source of truth per field.

#### Field-type matrix

| Field type | Semantics |
|---|---|
| `ResourceHandle<R>` / `CredentialHandle<C>` | required |
| `Option<ResourceHandle<R>>` / `Option<CredentialHandle<C>>` | optional: `None` when nothing is bound |

A `CredentialHandle<C>` names the credential **type** and holds its ready-to-use
material: it dereferences to `C::Scheme`, for example a `SecretToken`, and wipes it when
the node ends. The `key` attribute names the slot, by default after the field. Which
stored credential fills the slot is chosen in the workflow and fixed when an execution
is admitted; the action never sees its id.

Slots are filled before the action runs, on every attempt. When a slot cannot be filled
the node fails with a `CredentialSlotError`: its record names the slot and the reason, and
the reason decides about a retry:

| What happened | The node |
|---|---|
| the credential is being refreshed, the store is unavailable, an operation on it has not finished | retryable, with a wait |
| the account owner has to log in again | retryable, with a wait of 30 s |
| the credential is revoked, deleted, of another type, or its stored state cannot be read | fatal |
| nothing is bound | fatal for a required slot, `None` for an optional one |

An optional slot is `None` only when the workflow names nothing for it. If the credential
it names was deleted, the execution does not start; if it cannot be used, the node fails.
An action must not go on unauthenticated because a login expired.

Resources are chosen by the slot as well, so an action may have several slots of one
type, and a workflow fills each with a resource of its own:

```rust,ignore
#[derive(Action)]
#[action(key = "db.copy", input = CopyInput, output = CopyReport)]
struct CopyRows {
    #[resource(purpose = "The database to read from")]
    source: ResourceHandle<Postgres>,
    #[resource(purpose = "The database to write to")]
    target: ResourceHandle<Postgres>,
    #[resource]
    log: Option<ResourceHandle<Postgres>>, // `None` unless the workflow names one
}
```

`GET /actions/{key}/resource-slots` tells an editor the slots, with the type and the
`purpose` of each. The error of a call names the slot beside the type:
``[postgres.pool, slot `target`] the database refused the row (permanent; sent)``. So does
the record of a node whose resource could not be prepared.

A resource that the action asks for by its key with `ctx.resources()` is found only while
the node holds one resource of that type.

`Lazy<…>` around either handle is refused at compile time, because a slot has nothing to
defer. So is `CredentialGuard<S>`, which names the material and not the credential type,
and `ResourceGuard<R>` in any wrapper, with the 0.27.0 migration hint.

### `FromWorkflowNode` async factory

Every concrete action also implements `FromWorkflowNode`. The engine calls it once per dispatch to resolve slot bindings.

```rust
pub trait FromWorkflowNode: Sized + Send + 'static {
    type Error: Send;

    fn from_workflow_node<'a>(
        node: &'a NodeDefinition,
        ctx:  &'a dyn ActionContext,
    ) -> impl Future<Output = Result<Self, Self::Error>> + Send + 'a;
}
```

`#[derive(Action)]` emits the body — call `ctx.resource_handle_by_slot::<R>(slot)` and `ctx.credential_by_slot::<C>(slot)` (the `try_` forms for an optional slot), assemble `Self`. Start admission has already turned the selectors of the workflow into bindings of the slots. A run without a durable store has no such bindings; its node still names a resource by the key of its type, and the body asks `ctx.resource_handle_by_id::<R>(id)` for it. Plugin authors never write the body by hand.

### Engine-side dispatch — `ActionFactory` + `ActionHandle`

Because `Action: Sized` is not object-safe, the engine's registry holds `Arc<dyn ActionFactory>` (object-safe, generic over factory variant) and dispatches through `ActionHandle` over `Box<dyn XxxHandle>` per-variant trait objects:

| Handle trait | Mirrors |
|---|---|
| `StatelessHandle` | `StatelessHandler` (legacy) |
| `StatefulHandle`  | `StatefulActionAdapter<A>` |
| `TriggerHandle`   | `TriggerHandler` |
| `ResourceActionHandle` | `ResourceHandler` |
| `ControlHandle`   | dyn control flow |

Generic factories (`GenericStatelessFactory<A>`, `GenericStatefulFactory<A>`, …) wrap any `A: Action + FromWorkflowNode + StatelessAction` (etc.) into an `ActionFactory` automatically — see `crates/action/src/factory.rs`.

### `ResourceProduces<R>` marker

`ResourceAction` is required to set `type Output = ResourceProduces<<Self as ResourceAction>::Resource>`. The marker carries the topology tag for catalog/UI scope-binding visualizations and produces an empty schema (resource action outputs are graph-side effects, not data).

### Other public API

- `ActionDefinition`, `ActionMetadataBuilder` — static type descriptor (key, version, ports, isolation, category).
- `ActionUpgrade`, `UpgradeFault` — what became of the parameters of an older version, and why such a description is refused. See [A new version of an action](#a-new-version-of-an-action).
- `ActionResult` — execution result with flow-control intent (Success, Skip, Branch, Wait, Stop, Fail).
- `ActionOutput` — first-class output type: value, binary data, reference, deferred result, collection. The next node reads binary data as a `nebula_schema::File`; an action can also put a `File` in its own `Output`. A node that reads a deferred result or a reference fails, because the engine neither waits nor reads external storage yet.
- `ActionError`, `RetryHintCode` — typed error distinguishing retryable from fatal.
- `Context`, `ActionContext`, `TriggerContext`, `ActionContextExt` — execution context traits + extension helpers (`resource_handle_by_slot`, `try_resource_handle_by_slot`, `resource_handle_by_id`, `try_resource_handle_by_id`, `credential_by_slot`, `try_credential_by_slot`). `ActionRuntimeContext::has_resource` checks a key; there is no raw resource accessor on the context since 0.27.0.
- `Dependencies`, `SlotField`, `SlotKind` (re-exported from `nebula-core`) — declarative slot metadata.
- `WebhookConfig`, `SignaturePolicy`, `RequiredPolicy`, `SignatureScheme` — ADR-0022 signature enforcement.
- `IsolationLevel`, `ActionKind` — in-process capability gating and node-taxonomy classification (also drives UI grouping / validation / audit).
- `TestContextBuilder`, `StatefulTestHarness`, `TriggerTestHarness`, `SpyEmitter`, `SpyLogger`, `SpyScheduler` — testing utilities. To unit-test an action with credential slots, bind material with `TestContextBuilder::with_credential::<C>(slot, material)`. For resource slots, register the rows on a real `nebula_resource::Manager` and pass it to `TestContextBuilder::with_resource_manager`: the built context serves the row of each slot's type that is registered under `SlotIdentity::Unbound`, bound to the context's cancellation. For two slots of one type, register each row under an identity of its own and name it with `TestContextBuilder::with_resource_slot(slot, identity)`. Test handles carry library effect semantics — every unit runs, unjournaled; assert the engine's journaled / read-only routing in an engine test.

### Macros

- `#[derive(Action)]` — emits `Action` + `FromWorkflowNode` impls; parses `#[action(key, version, input, output, …)]` struct attribute and `#[resource]` / `#[credential]` field attributes.
- `validate_action_package`, `ActionPackageValidationError` — package-level validation.

## A new version of an action

A workflow keeps the parameters that a person filled in, also when the server gets another
version of the action. `version` says what they can rely on: within one major version (before
1.0, one minor version) every workflow goes on without anybody looking at it. A change of the
form that would break one, such as a new name for a field or a new required field, takes a new
major version. The action then says what became of the older parameters:

```rust
use nebula_action::{ActionMetadata, ActionUpgrade, MetadataVersion, metadata_name};

let metadata = ActionMetadata::new(metadata_name!("Send message"), "Sends a message")
    .with_version(MetadataVersion::new(2, 0, 0))
    .with_upgrade(
        ActionUpgrade::from_version(&MetadataVersion::new(1, 0, 0))
            .move_value("/subject", "/message/title")
            .move_value("/recipients/*/email", "/recipients/*/address")
            .replace_value("/format", [("markdown", "md")])
            .set_missing("/priority", "normal")
            .remove("/preview"),
    );
```

With the derive, a function returns the upgrades:
`#[action(version = "2.0.0", upgrades = upgrades_of_send_message, ..)]`.

- **One upgrade for each older version, straight to this one.** Version 3 has one from 1.x and
  one from 2.x. Nothing is chained, so each can be read and tested alone.
- **An upgrade without steps** says that this form reads the older parameters as they are, for
  example when only the output changed. Without an upgrade a person fills in the node by hand.
- **Steps never guess.** An expression, a template or a reference moves with its field. Where a
  step would have to look into a value that is computed later, or its new place is taken, also
  under another name that the form reads (`#[serde(alias)]`), the value stays and the person is
  told. A later `remove` leaves such a value alone.
- **A mode has one variant in each node.** `set_missing` writes nothing where the chosen variant
  does not have the field. The other steps act on every node that has a value at the place,
  whichever variant it has chosen, so a name that two variants share cannot be changed for one.
- **A node without parameters stays empty.** Such a node takes what the previous node sends, so
  no `set_missing` writes a default there, and the person is told to look at it.
- **Admission checks the steps against `Input`.** A step that leads to a field that the form does
  not have, also inside a value that a step writes, a value for a secret, a group that is left
  behind without its fields, two upgrades from one version or an upgrade from a version that is
  not older refuse the action (`ActionPackageValidationError::InvalidUpgrade`). The older form is
  not in the build any more, so a wrong *old* name shows only when a node is moved: keep the
  parameters of a real node of the older version in a test, and move them there with
  `nebula_action::testing::upgrade_parameters`. It runs the steps alone; what the next point
  says is done by the server.
- **What a workflow does not store cannot be moved.** If a field holds a secret in the new form,
  its older plain text is dropped, and the person puts it into a credential.
- Only parameters move. A renamed slot or output still needs a person, and a trigger cannot have
  upgrades.

A person sees the result before it is saved; see `POST .../nodes/{node}/upgrade` in
[`nebula-api`](../api/README.md).

## Migration recipe (pre-v4 → v4)

The v4 surface is a hard break: no compatibility shims preserve the old shapes (see the *Nebula is / is not* table in [`docs/PRODUCT_CANON.md`](../../docs/PRODUCT_CANON.md)). There is no automated codemod; migrate by hand:

1. **Split form data off `Self`.** Move form fields off the action struct into a `<Name>Input: HasSchema + Deserialize` companion struct. Add `type Input = <Name>Input` to the `Action` impl (or `input = <Name>Input` to the derive's struct attribute).
2. **Drop `metadata()` boilerplate from `Self`.** The derive emits fallible `metadata()` from the `#[action(key, version, …)]` arguments and the associated input/output schemas. Generic factories cache the admission result. Delete the manual `impl Action::metadata` block.
3. **Replace `dependencies()` macros with field attributes.** Old: a separate `DeclaresDependencies` impl listing `ResourceKey`s and `CredentialKey`s. New: `#[resource(key = "…")]` / `#[credential(key = "…")]` per field on the struct.
4. **Update sub-trait method signatures** to take `Self::Input` explicitly: `execute(&self, input: SendTelegramInput, ctx)` not `execute(&self, ctx)`.
5. **Replace `dyn Action` with `Arc<dyn ActionFactory>`** anywhere the engine or plugin loader stored a dynamic action handle. Existing transports / SDK harnesses that wrap `Arc<dyn StatelessHandler>` continue to work — four production paths intentionally stay on the legacy handler surface: webhook routing, plugin discovery, SDK runtime, EventSource adapter. The original architectural rationale survives in `git log` (commits up to the retire-AI-Factory pass).
6. **For `ResourceAction` impls**, set `type Output = ResourceProduces<Self::Resource>`. The marker auto-derives `HasSchema`.
7. **For `Resource` impls**, drop `type Credential` (per ADR-0044) and declare credential deps via `#[credential(key = "…")]` field attributes — see `crates/resource/README.md` for the resource-side migration.

The full architectural rationale and per-phase migration shape for this redesign survive in `git log` only — the original plan and phase-block notes (the retired `.ai-factory/plans/m6-resource-finalization-integration-audit.md` and `PHASE3/4/7_BLOCKED.md` artifacts) were removed with the AI Factory framework.

## Runnable examples

The headline patterns are exercised end-to-end in the workspace `examples/` member:

- `cargo run -p nebula-examples --example resource_postgres_pool` — Pool topology + scoped resource configure/cleanup
- `cargo run -p nebula-examples --example resource_telegram_multi_workflow` — Resident topology + cross-workflow shared-resource dedupe (1 bot, 10 workflows, 1 `Resource::create` call)
- `cargo run -p nebula-examples --example resource_resident_http` — Resident topology + OAuth-style credential refresh hook

The examples deliberately wire slot resolution manually (no `#[derive(Action)]`) because they run outside an engine; the slot-binding **mental model** is illustrated explicitly. For derive-form authoring, see `crates/action/tests/derive_action.rs` and the trybuild probes under `crates/action/tests/probes/`.

## Contract

- **[L1-§3.5]** The action trait family (`StatelessAction`, `StatefulAction`, `TriggerAction`, `ResourceAction`) is the typed dispatch surface. Adding a new trait requires a canon revision (§0.2). The engine routes by trait, not by `ActionKind` — that field is metadata for UI, validation, and audit only.
- **[L2-§11.3]** Remote effects are not atomic with Nebula's database. The current
  `IdempotencyKey` / `check_and_mark` path is a local replay/dedup oracle only; it does not prove
  whether a provider accepted an effect. Every compiled action carries an
  `ActionEffectContract`: the default `Journaled(JournalProtocol::V1)`, `ReadOnly`, or
  `Remote(RemoteEffectDescriptor)`. `Journaled` covers only effects routed through
  resource handles; a side channel the action opens itself is invisible to the engine
  and is never journaled (nor is a lease-facade unit). A `Journaled` action runs on the
  engine's node dispatch only. When the turn has execution stores, a stateless one (or a
  stateful one, per iteration, or an agent, per turn — experimental: journaled turns,
  under the determinism contract of `AgentAction`) gets
  resource handles under its node attempt's effect journal: every `Idempotent` /
  `Write` unit is prepared, granted and recorded in the operation ledger, replayed on
  retry or resume, and an unknown outcome fails the node even if the action swallowed
  the unit's error. Without execution stores (refusal detail "journaled effects need
  execution stores"), for control actions (which decide flow and must not cause
  effects), and for stream actions, the handles are read-only: reads run and writes are refused
  before any provider call, with a detail saying why. `ReadOnly` and `Remote` actions
  likewise get read-only handles only. No contract reaches a raw lease: since 0.27.0 the action surface has no lease route
  (`ResourceGuard<R>` slots and `acquire_resource_by_id` are removed), because a lease would
  bypass the journal. A `Remote` contract is never declared in metadata: it is the
  action type's `RemoteEffectAction::descriptor()`, which `RemoteEffectInstanceFactory`
  stamps into the definition at admission (metadata that declares any effect contract on a
  remote action, or a `Remote` one on any other factory, is refused). A remote stateless
  factory exposes `RemoteEffectFactory`; generic action dispatch cannot invoke it. Preparation produces
  bounded canonical request and destination-binding bytes without invocation authority.
  Only the execution owner issues an `EffectInvocationContext` after the ledger
  acknowledges a fresh call grant. After an ambiguous boundary, only a pinned stable-key destination may make
  bounded effect-call re-invocations of the same `Prepared` operation with the same
  `OperationId`, and only while its complete guarantee remains valid. Reconciliation is
  authenticated and read-only; it never repeats the effecting call. Exhaustion or expiry records
  `OutcomeUnknown`, after which no effecting re-invocation is allowed. The runtime
  protocol binds each intended occurrence to a storage-minted `EffectSlotId`, injects one stable,
  durably prepared runtime-minted `OperationId`, and retains it across recovery. Same-slot
  fingerprint mismatch is `OperationMismatch`. `AcknowledgementUnknown` applies independently to
  prepare and outcome database commits: prepare uncertainty forbids provider invocation until
  database-only reconciliation confirms the exact prepared record and ID; outcome uncertainty
  permits only ledger reads and exact frozen-evidence recommit. An outstanding call
  found after a crash becomes unknown and may only use the separate
  `ReadOnlyEffectQuery` capability. Known applied outputs are replayed from bounded
  persisted evidence; oversized or unsupported outputs become `OutputUnavailable`
  without another effect call.
- **Derived no-effect actions.** `#[action(read_only)]` is an
  explicit author attestation and emits `ActionEffectContract::ReadOnly`
  (serialized with its frozen `"NoExternalEffects"` tag, so recorded plans stay
  readable). Omitting the flag keeps the `Journaled(JournalProtocol::V1)` default
  (serialized as `{"Journaled":"V1"}`); the old `Undeclared` tag was removed and no
  longer decodes. The flag never grants
  remote-effect authority: effecting adapters still use the execution-owned
  preparation, operation-ledger, invocation, and recovery protocol above.
- **[L2-§13.4]** For `TriggerAction`-backed workflow starts, tests must cover the declared delivery contract (at-least-once): no silent drop, and duplicate delivery is handled via stable event identity and dedup/idempotency. Seam: `TriggerAction::start`, `TriggerEvent`.
- **[ADR-0022]** `WebhookAction::config()` is the declarative seam for webhook-transport signature enforcement. Default is `SignaturePolicy::Required` with an empty secret (fail-closed); the HTTP transport returns `401 problem+json` on signature mismatch and `500 problem+json` when `Required` is used without a secret. `OptionalAcceptUnsigned` is the explicit opt-out; `Custom(fn)` composes the primitives in `webhook.rs`. Secret material never flows through the dyn `TriggerHandler` surface — webhook configuration is read from the typed action at activation time and forwarded to `WebhookTransport::activate` as an explicit parameter.
- **[L2-§13.5]** For ordinary `StatelessAction` instances that cause irreversible external
  effects, integration tests must exercise retry/restart at the provider-acceptance boundary.
  Same effect slot and fingerprint must retain one operation identity; a fingerprint mismatch
  changes no durable state, while distinct intended slots remain distinct even for identical
  payloads. Stable-key fixtures must prove every bounded effect-call re-invocation uses the same
  prepared operation and ID while the pinned guarantee remains valid; exhaustion or expiry
  becomes `OutcomeUnknown`, after which provider call count cannot increase. Reconcilable-only
  fixtures issue read-only queries and never repeat the effecting call. Prepare and outcome
  `AcknowledgementUnknown` are tested separately: prepare uncertainty makes zero provider calls
  until the exact durable prepared record is confirmed, while outcome uncertainty uses only
  ledger reads and exact frozen-evidence recommit. The current local key guard alone does not
  satisfy this bar.
- **Checkpoint boundaries** are owned by runtime control. The durable graph profile commits processed node outcomes, waits, retries, and completion through fenced execution-state transitions. Internal stateful iterations do not acquire SQL durability from action metadata.

### Checkpoint and retry migration

`CheckpointPolicy`, `ActionMetadata::with_checkpoint_policy`, and
`ActionDefinition::checkpoint_policy` are removed, including SDK re-exports.
Remove these imports and setter calls. The former `OnePass`, `Stepwise`, and
`ForcedHandoff` choices had no runtime enforcement; there is no replacement
authoring selector until their scheduling and recovery contracts exist.

Serialized metadata retains `checkpoint_policy` as private historical evidence.
Fresh factory admission writes `"inherit"`. Historical values still decode and
reserialize exactly, but non-default records fail fresh-definition readmission.
Likewise, historical plans remain readable while non-default action cadence
prevents registry compatibility and scheduler projection. Readability does not
make these plans resumable; recompilation creates a newly admitted contract.

`ActionResult::Retry` is intentionally absent. Integration-internal retry may wrap
an outbound call with resilience; engine redispatch follows the operator's
`NodeDefinition.retry_policy` or `WorkflowConfig.retry_policy` after a typed
retryable failure. Existing retry hints do not grant additional attempts or
remote-effect authority. These layers own different retry boundaries.

## Non-goals

- Not the execution state machine — see `nebula-execution` (`ExecutionStatus`, `ExecutionPlan`, CAS transitions).
- Not the only retry surface — per ADR-0042 the engine carries an
  operator-declared retry layer (`NodeDefinition.retry_policy`) that
  fires AFTER the action returns its final outcome. Action authors keep
  using `nebula-resilience::retry_with` internally for in-call retry;
  workflow authors declare engine-level retry at the node level. The two
  layers compose because they trigger at different boundaries (in-call
  vs. post-finalisation).
- Not the execution driver — the engine runs actions in-process (`InProcessRunner`); process/WASM isolation is a non-goal (ADR-0091).
- Not a schema system — `ActionDefinition.parameters` holds a `ValidSchema` from `nebula-schema`; field definitions and validation rules live there.
- Not WASM — see canon §12.6.

## Maturity

See `docs/MATURITY.md` row for `nebula-action`.

- API stability: `frontier` — Variant A trait shape (Sized + type Input/Output + static metadata + slot-binding derive + FromWorkflowNode factory + ActionHandle dispatch) shipped under M6 / §M11 (2026-04-29). The factory spine (`ActionFactory` → `ActionHandle`) is the sole engine dispatch path as of D0 (ADR-0098 PR3); `XxxHandler` dyn traits remain for SDK harnesses and event sources that operate outside the workflow-node dispatch loop.
- `#![forbid(unsafe_code)]`, `#![warn(missing_docs)]` enforced.
- Action-authored checkpoint cadence is absent; historical non-default evidence is readable but cannot readmit or project into an executable graph.
- DX specializations (`PaginatedAction`, `BatchAction`, `WebhookAction`, `PollAction`) are implemented and tested; cross-action-type integration tests: partial.

## Related

- Canon: `docs/PRODUCT_CANON.md` §3.5 (action trait family; adding a trait = canon revision), §11.2 (in-action and operator-declared retry layers), §11.3 (remote effects and local dedup), §12.6 (WASM non-goal), §13.4 (trigger delivery), §13.5 (non-idempotent side effects).
- ADR-0081 (M6 binding cascade — consolidates ADR-0042/0043/0044/0045).
- Integration model: `docs/INTEGRATION_MODEL.md` §`nebula-action` (checkpoint and retry contracts).
- In-process plugin registry: `crates/plugin/README.md` — `Plugin` trait + `PluginRegistry` (ADR-0091).
- Siblings: `nebula-schema` (`ValidSchema` + `#[derive(Schema)]` for `Self::Input`), `nebula-credential` (`CredentialHandle` slot fields), `nebula-resource` (`ResourceHandle` slot fields, `ResourceAction`), `nebula-resilience` (retry/timeout/circuit-breaker inside actions).
- Resource sharing across nodes/workflows: see `crates/resource/README.md` "Shared resource pattern" — when multiple actions or workflows acquire the same `Resource` at the same scope, the manager dedupes by `(key_of::<R>(), ScopeLevel)` so a single `Resource::create` call serves every acquirer (e.g. one `TelegramBot` client for ten workflows).
