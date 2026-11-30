# nebula-action — design

| Field | Value |
|-------|-------|
| **Status** | `frontier` — Variant A trait shape shipped (M6 / §M11, 2026-04-29) |
| **Layer** | Contract / authoring (Ports & Adapters) — author programs to traits, engine wires adapters |
| **Redesign role** | **Затронут как downstream-потребитель, НЕ как площадка редизайна.** Прямой потребитель credential/resource: `#[slot]` поля (`Component::dependencies()`), `CredentialGuard<Scheme>`, `FromWorkflowNode` = consumer-сторона bind-population (M12.4). |
| **Related** | ADR-0081 (M6 binding cascade ⊇ ADR-0042/0043/0044/0045), ADR-0091 (in-process, WASM non-goal), ADR-0092 (credential consolidation), PRODUCT_CANON §3.5/§11.3/§13.4/§13.5 |

---

## 1. Назначение и границы

`nebula-action` определяет **типизированное семейство трейтов действий** (Action Trait Family) плюс
статический дескриптор исполнения (`ActionDefinition`) — контракт между «что делает узел workflow»
и «как движок его оркестрирует». Авторы пишут typed-трейты; движок диспатчит **in-process** через
`ActionFactory` → `ActionHandle`.

**Владеет:**
- Базовым трейтом `Action` (Sized, identity + статич. метаданные) и под-трейтами
  `StatelessAction` / `StatefulAction` / `TriggerAction` / `ResourceAction` / `ControlAction`.
- DX-надстройками: `PaginatedAction` / `BatchAction` (над Stateful), `WebhookAction` / `PollAction` (над Trigger).
- Engine-side стиранием типов: `ActionHandle` enum + per-variant `XxxHandle` + `Generic*Factory`.
- Slot-binding фабрикой `FromWorkflowNode` (тело генерит derive).
- Типизированной моделью результата/ошибки/выхода: `ActionResult` (flow-control intent),
  `ActionError` + `RetryHintCode`, `ActionOutput` (inline/blob/stream/deferred).
- Webhook-доменом: HMAC-примитивы (`verify_hmac_sha256*`), `SignaturePolicy` (fail-closed `Required`),
  встроенные провайдеры Slack/Stripe/Generic.
- Capability-контекстами (`ActionContext` / `TriggerContext` трейты + runtime-реализации) и тест-обвязкой.

**ЯВНО НЕ делает:**
- Не машина состояний исполнения — это `nebula-execution` (`ExecutionStatus`, CAS-переходы).
- Не единственная retry-поверхность — engine-level retry живёт в `NodeDefinition.retry_policy` (ADR-0042,
  срабатывает ПОСЛЕ финального исхода), in-call retry — в `nebula-resilience`. Два слоя компонуются на разных границах.
- Не схемная система — `parameters` держит `ValidSchema` из `nebula-schema`; схема `Config`/`Output`
  читается через `nebula_schema::schema_of::<A::Config>()` (нет метода `schema()` на трейте, ADR-0052 P3).
- Не WASM / не process-изоляция — non-goal (ADR-0091, canon §12.6); единственный драйвер = `InProcessRunner`.

## 2. Публичная поверхность

| Item | Where |
|------|-------|
| `Action: Component<Kind = kind::Action>` (NOT object-safe; `Output: HasSchema`; ports, isolation, effect contract, concurrency as trait items with defaults; `dependencies()`) | `src/action.rs` |
| `StatelessAction` / `StatelessHandler` / `StatelessActionAdapter` | `src/stateless.rs:47,74,97` |
| `StatefulAction` + DX `PaginatedAction` / `BatchAction`, `StatefulActionAdapter` | `src/stateful.rs` |
| `TriggerAction`, `TriggerHandler`, `TriggerEvent`, `TriggerSource` | `src/trigger/mod.rs` |
| `ResourceAction` / `ResourceHandler` (graph-scoped DI, configure/cleanup) | `src/resource.rs:31,60` |
| `ResourceProduces<R>` (Output-маркер, пустая схема + topology-tag) | `src/resource_produces.rs:52` |
| `ControlAction` / `ControlOutcome<T>` (If/Switch/Router/Stop/Fail) | `src/control.rs` |
| `WebhookAction` + HMAC (`verify_hmac_sha256*`, `SignaturePolicy` fail-closed `Required`) | `src/webhook/mod.rs` (2431 строк) |
| `PollAction`, `PollTriggerAdapter`, `POLL_INTERVAL_FLOOR`, `DeduplicatingCursor` | `src/poll/mod.rs` |
| `ActionHandle` enum + `StatelessHandle/StatefulHandle/TriggerHandle/ResourceActionHandle/ControlHandle` | `src/handle.rs:184,40-176` |
| `ActionFactory` + `Generic{Stateless,Stateful,Trigger,Resource,Control}Factory` | `src/factory.rs:53,69-497` |
| `FromWorkflowNode` (async slot-binding фабрика; тело генерит derive) | `src/from_workflow_node.rs:61` |
| `ActionError` + `RetryHintCode` (retryable vs fatal), `ValidationReason` | `src/error.rs:154,31,58` |
| `ActionDefinition`, `ActionKind`, `IsolationLevel` | `src/metadata.rs` |
| `ActionResult<T>`, `TerminationReason`, `WaitCondition`, `BranchKey` | `src/result.rs:40,195,297` |
| `ActionOutput<T>`, `OutputEnvelope`, `DeferredOutput` | `src/output.rs` |
| `ActionContext`/`TriggerContext` + `ActionRuntimeContext`/`TriggerRuntimeContext` | `src/context.rs:81,108,144,397` |
| `#[derive(Action)]` + `#[action_phantom]` (proc-macro) | `macros/src/lib.rs` (re-export `lib.rs:126`) |
| `TestActionContext`, `Spy*`, `StatefulTestHarness` | `src/testing.rs` |
| Webhook-провайдеры Slack/Stripe/Generic + `WebhookActionFactory` | `src/webhook/providers/`, `src/webhook/factory.rs:163` |

## 3. Зависимости и зависимые

**Зависит от:** `nebula-action-macros` (path=macros), `nebula-core`, `nebula-credential`, `nebula-error`,
`nebula-metadata`, `nebula-schema`, `nebula-resource`, `nebula-workflow`; + `http`/`bytes`/`url` (webhook-словарь),
`hmac`/`sha2`/`hex`/`base64`/`subtle` (подписи), `zeroize` (пин «1.8.2», **не** через workspace).
Dev: `nebula-credential-macros`, `nebula-expression`, `trybuild`, `insta`, `rstest`.

**От него зависят:** `nebula-plugin` (`plugin/Cargo.toml:22`), `nebula-sdk` (`sdk/Cargo.toml:17`),
`nebula-engine` (`engine/Cargo.toml:28`), `nebula-api` (`api/Cargo.toml:28`).

## 4. Внутренняя архитектура

~18.4k строк в `src/`. Поток данных: **derive → metadata/factory → engine erasure → context-bound execute**.

- `action.rs` — базовый `Action` (identity + статич. метаданные).
- `stateless.rs` / `stateful.rs` — one-shot и итеративные действия + handler/adapter + DX (paginated, batch).
- `trigger/` — `TriggerAction`, transport-agnostic `TriggerEvent`-конверт, `TriggerSource`.
- `webhook/` — крупнейший домен: `WebhookAction`, конфиг, HMAC-верификация, `Clock`, фабрика, providers (slack/stripe/generic).
- `poll/` — `PollAction` поверх Trigger: interval floor, warn-throttle, cursor-дедуп.
- `resource.rs` + `resource_produces.rs` — `ResourceAction` (graph-DI) и Output-маркер.
- `control.rs` — flow-control узлы, desugar в stateless-поверхность.
- `handle.rs` + `factory.rs` — engine-side стирание типов (`ActionHandle` + `XxxHandle`) и per-исполнение фабрики (т.к. `dyn Action` невозможен).
- `from_workflow_node.rs` — async-резолв slot-bindings из узла workflow.
- `context.rs` — capability-трейты контекстов + runtime-реализации.
- `error.rs` / `result.rs` / `output.rs` — типизированные ошибки, flow-control результат, выходные данные.
- `metadata.rs` / `port.rs` / `idempotency.rs` / `capability.rs` / `validation.rs` / `testing.rs` / `macros.rs` / `prelude.rs` — метаданные, порты, дедуп-ключ, Noop/default capability, валидация пакета, тест-утилиты, assert-макросы.
- `macros/` (крейт `nebula-action-macros`) — derive `Action`, `#[action_phantom]`, разбор `#[slot]` полей (общий с derive `Resource`, `nebula-macro-support::slot`).

## 5. Инварианты и контракты

- **`Action` не object-safe by construction.** `dyn Action` не компилируется; engine-диспатч идёт
  через `Arc<dyn ActionFactory>` + `ActionHandle` над per-variant `Box<dyn XxxHandle>`. Это структурный инвариант, не дисциплина.
- **Slots-only на `Self`, form-data на `Self::Input`** (canon §3.5). Action-структура держит только
  slot-поля (`#[slot]`); пользовательские данные — на отдельной `Self::Input: HasSchema`.
  Устраняет `self.text` vs `input.text`-неоднозначность на этапе компиляции.
- **Routing по трейту, не по `ActionKind`** (canon §3.5). `ActionKind` — метаданные node-таксономии
  для UI/валидатора/аудита; движок маршрутизирует по семейству трейта (структурно, по хендлу, который
  производит фабрика). Добавление нового трейта = canon-ревизия (§0.2).
- **Webhook fail-closed** (ADR-0022). `SignaturePolicy::Required` с пустым секретом по умолчанию;
  HTTP-транспорт даёт `401 problem+json` на mismatch, `500` на `Required`-без-секрета. `OptionalAcceptUnsigned`
  — явный opt-out. **Секрет НЕ течёт через dyn `TriggerHandler`** — webhook-конфиг читается из typed-action
  на activation-time и форвардится в `WebhookTransport::activate` явным параметром.
- **Trigger delivery — at-least-once** (canon §13.4). Нет тихого drop; дубль обрабатывается через
  stable event identity + dedup/idempotency. Seam: `TriggerAction::start`, `TriggerEvent`.
- **Remote-effect semantics** (canon §11.3 / §13.5). Текущий
  `IdempotencyKey` / `check_and_mark` — только локальный replay/dedup oracle, не атомарный
  контракт с remote-системой. Базовая семантика вызова — at-least-once с возможным дублем.
  После ambiguous boundary effecting call может повторить только destination с pinned
  stable-key contract: bounded, для той же `Prepared` operation и того же `OperationId`,
  пока полная гарантия остаётся valid. Reconciliation всегда read-only и никогда не
  повторяет effecting call. Исчерпание bounded recovery или expiry гарантии переводит
  operation в `OutcomeUnknown`, после чего effecting re-invocation запрещён. Будущий
  runtime-протокол должен выделять storage-minted `EffectSlotId` для каждого намеренного
  эффекта, заранее durable-prepare стабильный runtime-minted `OperationId` и сохранять его
  при recovery. Same-slot с другим fingerprint даёт `OperationMismatch` без durable delta;
  разные slots остаются разными даже при одинаковом payload. `AcknowledgementUnknown`
  относится отдельно к prepare и outcome DB commits: prepare uncertainty запрещает provider
  invocation, пока DB reconciliation не подтвердит exact prepared record и записанный ID;
  outcome uncertainty разрешает только ledger read и exact frozen-evidence recommit.
- **`RetryHintCode` различает retryable vs fatal** (`src/error.rs:31`) — типизированная классификация, не строки.

## 6. Известные напряжения / долг

1. **Stale doc в derive — закрыто.** Утверждения «Action structs must be unit structs with no fields» в
   `macros/src/lib.rs` больше нет (сверено 2026-09-29).
2. **Спурьёзные дизайн-доки — закрыто (удалены).** `nebula-action-types.md` рисовал `TriggerAction`
   потомком `StatefulAction`, а `docs/Action Types.md` (1691 строка) описывал иерархию, которой нет в коде
   (`ProcessAction`, `SupplyAction`, `StreamingAction`, `InteractiveAction`, `TransactionalAction`,
   `PollingAction`, `SimpleAction` — ни одного такого трейта в `src/`). Единственный документ иерархии —
   этот DESIGN.md; `TriggerAction` — отдельный трейт «outside the execution graph» (`lib.rs`, `trigger/mod.rs`).
3. **Legacy path-space.** `lib.rs:60` / `handler.rs` — handler-трейты живут в доменных файлах, но
   ре-экспортируются через `handler::*` «for backwards compatibility». Четыре прод-пути сознательно остаются
   на legacy handler-поверхности (webhook routing, plugin discovery, SDK runtime, EventSource adapter).
4. **Stateful checkpoint recovery.** Публичный `CheckpointPolicy` удалён вместе с setter/getter:
   неподдерживаемые режимы нельзя объявить через API. Внутренние итерации stateful action пока
   не имеют production checkpoint sink; сохранение результата узла не даёт им SQL durability.
5. **План-идентификаторы в Cargo.toml — закрыто.** «Phase 9 / Task 9.1» и «Stage-4 review I3» в
   `Cargo.toml` отсутствуют.
6. **`zeroize` не через workspace — закрыто.** Обе записи (`[dependencies]` и `[dev-dependencies]`) теперь
   `zeroize = { workspace = true }`.

## 7. Роль в пост-0092 credential/resource модели

`nebula-action` — **consumer-сторона** обоих редизайнов, не их площадка. Его контракт авторинга прямо опирается
на типы из credential/resource, поэтому консолидация затрагивает его dep-пути и типы guard'ов.

- **Credential-слоты.** `#[slot]`-поле типа `CredentialSlot<C>` держит `CredentialGuard<C::Scheme>` —
  **спроецированную auth-схему**, не сам тип credential. Фреймворк проецирует state→scheme до заполнения слота.
  Re-export `CredentialGuard`/`CredentialRef` живёт в `lib.rs:132`. После ADR-0092 credential схлопывается в
  ОДИН крейт (contract+runtime+`CredentialService`+builtin); крейты `credential-runtime`/`builtin`/`testutil`/`vault`
  УДАЛЕНЫ. Для `nebula-action` это означает: те же типы guard'а, но из единого `nebula-credential` — точка
  проекции state→scheme должна уважать correction «policy(&State) driving routing» и `CredentialSelector` owner-isolation
  на стороне резолвера (action их не реализует, но получает уже-изолированный guard).
- **Resource-слоты.** `#[resource(key = "…")]`-поле держит `ResourceHandle<R>` (или `Option<ResourceHandle<R>>`) —
  с 0.27.0 единственная resource-capability, которую action может назвать. `ResourceGuard<R>`-слот в любой обёртке
  derive отклоняет с migration-подсказкой (лиза обходит effect journal); re-export `ResourceRef` удалён.
  `ResourceAction` ставит `type Output = ResourceProduces<Self::Resource>` (graph-side эффект, пустая data-схема).
  Per-slot rotation FAN-OUT теперь во владении `nebula-resource` (`credential_fanout/`, ex-engine) — action только
  потребляет уже-резолвленный/уже-ротированный guard, не участвует в fan-out-механике.
- **Bind-population seam (M12.4).** `FromWorkflowNode::from_workflow_node` — **то самое место**, где slot-bindings
  резолвятся: derive читает `node.resource_binding(slot)` / `node.credential_binding(slot)` (fallback на
  provider contract key для resource-слота), зовёт `ctx.resource_handle_by_id::<R>` / `ctx.resolve_credential_by_id::<C>`,
  собирает `Self`. Это consumer-конец producer-gap'а bind-population — `slot_bindings` отделены от `parameters`,
  привязка к конкретному `CredentialId`/resource-id идёт через ADR-0042 hybrid-механизм (default=slot key,
  override через `node.slot_bindings`). Values-only persistence: схема приходит из зарегистрированных типов
  (`HasSchema` → `nebula-metadata` → API catalog), не из inline-значений.
- **Что меняется:** dep-пути (всё credential — из одного крейта за sole-public-`nebula-sdk`), потенциально
  упрощение re-export-блока в `lib.rs`. **Что остаётся:** сама форма слотов (`#[slot]`,
  `CredentialSlot<C>`, `ResourceHandle<R>`), `FromWorkflowNode`-seam, webhook «секрет не через dyn»-инвариант,
  routing-по-трейту. Lease — first-class на стороне credential; action видит его опосредованно через guard, не как
  собственный примитив. [Phase-5 authoring](../../schema/docs/PHASE5_PROPERTY.md) — target design,
  implementation pending; текущие field-атрибуты слотов остаются implementation baseline.

## 8. Forward design / открытые вопросы

- ~~Заменить `nebula-action-types.md` этим DESIGN.md~~ — сделано (Напряжение №2).
- ~~Починить stale derive-doc~~ — сделано (Напряжение №1).
- ~~Снять долг Cargo.toml~~ — сделано (Напряжения №5/№6).
- **Согласовать re-export-блок credential** (`lib.rs:132`) с пост-0092 топологией: после коллапса credential-крейтов
  проверить, что `CredentialGuard`/`CredentialRef` приходят из единого `nebula-credential`, и нет ли осиротевших путей
  к удалённым `credential-runtime`/`builtin`.
  *Сверено 2026-09-29:* `CredentialGuard`/`CredentialRef` реэкспортируются из единого `nebula-credential`
  (`src/lib.rs`), осиротевших путей к удалённым крейтам нет.
- **Checkpoint contract:** публичный выбор cadence удалён. Поле `checkpoint_policy` остаётся
  приватным wire evidence: новые metadata и планы записывают `inherit`, исторические значения
  сохраняются при чтении, но non-default не проходят readmission, registry compatibility и
  scheduler projection. Будущий selector требует полноценного scheduling/recovery контракта.
- **Retry contract:** `ActionResult::Retry` намеренно отсутствует. Внутренний retry интеграции
  оборачивает outbound call через resilience; повтор узла выполняет engine после typed retryable
  failure по `NodeDefinition.retry_policy` / `WorkflowConfig.retry_policy`. Retry hint не даёт
  дополнительных попыток или полномочий на внешний эффект.
- **Риск bind-population:** `FromWorkflowNode` готов как consumer-конец. Credential-сторона
  producer'а закрыта 2026-09-13 (`CredentialSlotResolver` вызывается на execution-пути engine);
  открыт остаётся resource-half — прод-резолвер на стороне `nebula-resource` (`register_and_bind`
  живых вызывающих не получил). Пока resource-producer не зрелый, end-to-end slot-binding
  нельзя считать закрытым со стороны action.
- **Phase-5 revised proposal, implementation pending** —
  [контракт](../../schema/docs/PHASE5_PROPERTY.md) сохраняет явные `Input` / `Output`,
  `execute(&self, input, ...)`, `FromWorkflowNode` и существующие behavior families.
  Value-only `#[property(...)]` живёт на data-типе; отдельные `#[slot(credential, ...)]` /
  `#[slot(resource, ...)]` — на action. Slots остаются вне `HasSchema` и persisted parameters.
  Target `schema_type(input)` / `schema_type(output)` owns real Serde and Schema
  derives on the associated DTO; require recursive InputCodec / OutputCodec bounds.
  Schema-only supplies no codec witness. Every behavior family rejects protected
  output domains at admission before handlers/serializers, even absent/inactive
  nested or external branches. Serialize actual ordinary output once and validate
  literal payloads under the exact admitted outbound schema before publish/persist,
  without inbound aliases/transforms/defaults; codec errors are payload-free.
  Target trigger output is also `Action::Output: OutputCodec` (including HasSchema):
  remove independent `PollAction::Event`, return `PollResult<Self::Output>`, and use
  public `TriggerEventOutcome<Self::Output>` with `Skip`, `Emit(T)`, `EmitMany(Vec<T>)`.
  Propagate this through `WebhookResponse<Self::Output>`; raw inbound `TriggerEvent`
  and `TriggerSource::Event` remain independent transport inputs. Reject protected
  output before activation, poll setup/poll, event callbacks or serialization.
  Only checked serialization and outbound validation may construct the runtime
  erased Value output boundary; no raw `Emit(Value)` adapter bypass is permitted.
  Validate all EmitMany and poll Ready/Partial elements before any workflow
  publication from that call/batch. Staging state is per handler call/batch; a bad
  item yields zero publications. Runtime policy owns explicit item-count and
  aggregate encoded-byte caps: enforce them before unbounded staging allocation/work
  with bounded serialization and checked size accounting. Limit/accounting overflow
  is payload-free with zero publications; acceptance asserts serializer/encoder-work
  and publication counters. These are not author metadata limits.
  Existing runtime/trigger orchestration retains
  transaction, delivery and cursor ownership, without a new batch-atomicity claim.
  Retain an independent pre-poll `Cursor: Clone` snapshot through staging. For
  Ready/Partial serialization, validation or budget/accounting failure, restore it
  and discard all cycle cursor/checkpoint changes before retry/stop/persist; staging
  cancellation also commits no progress. `PollCursor::rollback()` only restores the
  latest checkpoint. Existing dispatch/Partial cursor rules resume only after all
  output passes; failure policy cannot advance checkpoints for this zero-publication failure.
  Every ingress/dispatch path, including direct public `TriggerHandler` calls,
  factory handles, webhook/poll adapters, harnesses, event sources and lifecycle/
  context emission, must use the checked adapter or an explicit trusted adapter
  enforcing the same gate. The proposal includes trigger compile/admission/runtime
  acceptance and coordinated migration tasks; these are unshipped targets.
  Action возвращает общий `Metadata` (schema-free lifecycle и `with_*`, без ключа), как
  credential и resource: ключ — `Component::KEY`, объявленный один раз на типе. Порты,
  isolation, effect contract и concurrency — элементы трейта `Action` со значениями по
  умолчанию, а не поля метаданных. Factory ставит ключ при допуске и выводит обе схемы и kind
  (`ActionDefinition`). Так на каждом пути, включая `InstanceFactory::new(action)`: один тип —
  одна запись каталога. Другой ключ или версия той же реализации — новый тип;
  `stateless_entry!` объявляет такой тип, делегирующий выполнение существующему stateless
  action; он может объявить свои порты, isolation, effect contract или concurrency.
  Constructor/SDK parity issue 1018 описана в [integration model](../../../docs/INTEGRATION_MODEL.md#shared-metadata-authoring-current-foundation-target-parity).
