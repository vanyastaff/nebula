# nebula-engine — design

| Field | Value |
|-------|-------|
| **Status** | Partial — durable workflow execution, activation and recovery contracts; remaining integration limits are listed below |
| **Layer** | Composition root / оркестратор исполнения workflow (L2 control-plane) |
| **Redesign role** | **Затронут с обеих сторон.** Credential: после ADR-0092 runtime (resolver/refresh/rotation-state) уехал в `nebula-credential`; последний остаток credential-модуля — `default_in_memory_coordinator()` — удалён (sole-management-writer), а credential-сторона bind-population (M12.4) закрыта 2026-09-13: `CredentialSlotResolver` подключён через `with_credential_resolver` и вызывается на execution-пути. Resource: stored activation вызывает typed factories и, с живым reconciliation driver, `register_and_bind`. Durable credential projection остаётся источником истины; driver принадлежит `nebula-resource`. |
| **Related** | ADR-0092, ADR-0088, ADR-0008 (control plane), ADR-0016 (cancellation), ADR-0068 (layered retry), ADR-0050, PRODUCT_CANON §10/§11.1/§11.2/§12.2/§12.5 |

---

## 1. Назначение и границы

`nebula-engine` — **composition root**: единственный компонент, который собирает все остальные
крейты и доводит исполнение от «активированный workflow» до терминального состояния. Без него
вызывающая сторона вынуждена самостоятельно сшивать runtime, storage, execution-слой и
plugin-registry — и рискует разойтись с canon §12.2 control-plane.

**Владеет:**
- построением `ExecutionPlan` из DAG workflow и резолвом входов узла из выходов предшественников;
- переводом состояния исполнения через storage-port (`ExecutionStore::commit(TransitionBatch)`,
  CAS по `version`) — никакой in-memory мутации lifecycle (canon §11.1);
- level-by-level обходом DAG с bounded concurrency, Layer-2 retry-heap и cancel-registry
  (`engine.rs:125`, поток `run_frontier`);
- durable-консьюмером `execution_control_queue` (canon §12.2): polling + claim/ack + W3C
  trace-parent restore (ADR-0050);
- in-process диспатчем экшенов (`ActionRuntime` / `InProcessRunner`) — бывший крейт
  `nebula-runtime` поглощён как `src/runtime/`.

**ЯВНО НЕ делает** (Non-goals из README):
- не storage-реализация — это `nebula-storage-port` (порт-трейты) и `nebula-storage`
  (in-memory / PostgreSQL адаптеры);
- не исполнитель экшенов как таковой — диспатч живёт в поглощённом `runtime/`, но контракт экшена
  принадлежит `nebula-action`;
- не изолятор плагинов — плагины регистрируются и работают in-process через `nebula-plugin`
  (ADR-0091);
- не вычислитель выражений — это `nebula-expression`;
- не владелец credential-runtime (после ADR-0092 — см. §7) и не владелец per-slot rotation
  fan-out (теперь `nebula-resource`).

## 2. Публичная поверхность

| Item | Where |
|------|-------|
| `WorkflowEngine` (`new`, `cancel_execution`, `with_credential_resolver`, `execute_workflow`, `resume_execution`) | `engine.rs`, `engine/resume/` |
| `ControlConsumer` / `ControlDispatch` / `ControlDispatchError` (polling + claim/ack очереди управления) | `control_consumer.rs:281 / 125 / 94` |
| `EngineControlDispatch` (канонический impl Start/Resume/Restart/Cancel/Terminate, идемпотентность по `(execution_id, command)`, ADR-0008/0016) | `control_dispatch.rs:72` |
| `EngineCredentialAccessor` (deny-by-default доступ по node-scoped V2 manifest) | `credential_accessor.rs` |
| `EngineResourceAccessor` (без allowlist; скоупинг — дело topology-слоя) + `slot_identities_for_key` | `resource_accessor.rs:24 / 148` |
| `resource::{ResourceActivator, ResourceActivatorRegistry, KindActivator, RegisterRequest, RegistrarError, ResourceRegistrationOutcome}` (seam «stored row (kind+JSON) → типизированная регистрация в `nebula_resource::Manager`»; unrecognized kind = typed error) | `resource/registrar.rs:103-418` |
| `runtime::{ActionRuntime, ActionRegistry, ActionRunner, InProcessRunner, TaskQueue, MemoryQueue, BlobStorage, DataPassingPolicy, BoundedStreamBuffer, StatefulCheckpoint(-Sink)}` | `runtime/runtime/mod.rs:61-116`, `registry.rs:53`, `runner.rs:25-89`, `queue.rs:22-132` |
| `scoped_resources::{BranchId, ScopedResourceMap, DashScopedResourceMap, LayeredResourceAccessor, ScopedResourceGuard, run_cleanup(_with_timeout)}` (per-branch хранение, scoped→global precedence, RAII LIFO-cleanup с таймаутом) | `scoped_resources.rs:116-698` |
| `daemon::{Daemon, DaemonRegistry, DaemonRuntime, EventSource, EventSourceRuntime/Adapter, RestartPolicy, DaemonError}` | `daemon/mod.rs:37-52`, `registry.rs:38-273`, `runtime.rs:37`, `event_source.rs:32-164` |
| `store_seam::{ExecutionStores, WorkflowStores, node_output_record…}` (мост к spec-16 storage-port; реальный per-message `Scope` протягивается в `resume_execution`, плейсхолдер удалён) | `store_seam.rs:44-126` |
| `ExecutionResult` · `EngineError` · `ExecutionEvent` (eventbus broadcast) · `NodeOutput` | `result.rs:10` · `error.rs:10` · `event.rs:19` · `node_output.rs:9` |
| `resource_status::{ResourceRuntimeStatus, ResourceRuntimeFailure, EngineResourceStatus, StoredResourceStatus, ResourceStatusPublisher}` | `resource_status.rs` — статус строк публикуется воркером в `ResourceStatusStore`, API читает его оттуда; строка, чей credential удалён, отозван или закрыт для использования, показывается как `failed`; причину и её текст для статуса и для записи упавшего узла составляет `resource/failure.rs` |
| Re-export plugin-типов: `Plugin, PluginKey, PluginManifest, PluginRegistry, ResolvedPlugin` | `lib.rs:102` |

## 3. Зависимости и зависимые

- **Deps (14 intra-workspace, намеренно для composition root):** `nebula-core`, `nebula-error`,
  `nebula-action`, `nebula-expression`, `nebula-plugin`, `nebula-workflow`, `nebula-execution`,
  `nebula-schema`, `nebula-credential`, `nebula-eventbus`, `nebula-resource`, `nebula-resilience`,
  `nebula-storage-port`, `nebula-metrics`. `nebula-storage` — только dev-dep (после удаления
  credential-модуля lib его больше не линкует).
  Внешние ключевые: `tokio`, `dashmap`, `opentelemetry` / `tracing-opentelemetry`, `async-trait`,
  `zeroize`.
- **Фичи:** `rotation` (пробрасывается в credential/storage/resource), `test-util` (не в prod,
  ADR-0023). Multi-replica refresh chaos после ADR-0092 живёт рядом с concrete shared-L2
  adapter в `nebula-storage`, а не в engine.
- **Зависимые:** **только `nebula-api`** (`crates/api/Cargo.toml:29`; комментарий :143 — api
  получает runner-типы через engine). `sdk` / `server` на engine **не** зависят.

## 4. Внутренняя архитектура

- `engine.rs` (~9.8k строк) — `WorkflowEngine`: `run_frontier`, retry-decision (`compute_retry_decision`,
  `effective_retry_policy`), budget, cancel-registry. Самый нагруженный модуль.
- `control_consumer.rs` / `control_dispatch.rs` / `control_trace.rs` — консьюмер очереди управления
  + восстановление W3C trace-parent на dispatch-span (ADR-0050).
- `credential/` — удалён (sole-management-writer): модуль сводился к
  `default_in_memory_coordinator()`, и конструктор claim-стора вне composition противоречил
  единственному management-writer'у `CredentialController`. `rotation.rs` — re-export shim
  ротации, если вернётся.
- `credential_accessor.rs` / `resource_accessor.rs` — cross-layer мосты business-трейтов в
  engine-типы (README признаёт: архитектурно место им в credential/resource).
- `daemon/` — реестр и runtime долгоживущих фоновых провайдеров + EventSource-адаптеры.
- `resource/` — registrar: kind-string → typed activation в `Manager`.
- `runtime/` — поглощённый `nebula-runtime`: ActionRuntime-диспатч, ActionRegistry,
  InProcessRunner, очередь, blob, data-policy, backpressure.
- `resolver.rs` (`pub(crate)`) — `ParamResolver`: `NodeParameters` (данные + источники) → JSON.
- `scoped_resources.rs` — M6.1/M6.2 per-branch ресурсы; `store_seam.rs` — фабрики записей/Scope для
  storage-port.
- Мелкие типы: `node_output.rs`, `result.rs`, `error.rs`, `event.rs`, `resource_status.rs`.

**Поток данных:** workflow DAG → `ExecutionPlan` → level-by-level frontier (bounded concurrency) →
для каждого узла `ParamResolver` собирает входы из выходов предшественников → диспатч экшена через
`ActionRuntime` → переход состояния через storage-port (CAS по `version`) → `ExecutionEvent`
broadcast через eventbus. Control-plane (`ControlConsumer`) идёт параллельно: дренит
`execution_control_queue` и через `EngineControlDispatch` сигналит живой frontier-loop.

## 5. Инварианты и контракты

- **[L2-§11.1] CAS-переходы.** Переходы состояния идут только через storage-port
  (`ExecutionStore::commit(TransitionBatch)`, CAS по `version`); ни один handler внутри engine не
  мутирует lifecycle в памяти и не изобретает параллельный жизненный цикл.
- **[L2-§12.2] Engine владеет control-queue.** Все пять команд (Start/Resume/Restart/Cancel/Terminate)
  сшиты end-to-end через `EngineControlDispatch`. `Cancel` достигает живого frontier-loop через
  per-instance cancel-registry (`WorkflowEngine::cancel_execution`; ADR-0016); `Terminate` делит
  cooperative-cancel body до появления отдельного forced-shutdown пути. Handler, который только
  логирует и отбрасывает строки, нарушает инвариант.
- **Cancel не теряется на границах хода.** Ход держит lease чуть дольше, чем числится в
  registry, поэтому порядок шагов фиксирован. Consumer сначала записывает запрос в строку
  execution (`ExecutionStore::request_cancel`), потом ищет ход в registry, потом пробует взять
  lease. Ход сначала регистрируется, потом читает запрос; в конце снимает регистрацию, отпускает
  lease и читает запрос ещё раз. Кто опоздал, тот видит запись другого. Каждый шаг закрыт тестом в
  `tests/turn_races.rs`.
- **Идемпотентность control-команд.** Дисптач идемпотентен по паре `(execution_id, command)`
  (ADR-0008 §5); `Cancel`/`Terminate` идемпотентны через лежащий ниже `CancellationToken`.
- **Deny-by-default credential manifest** (`credential_accessor.rs`). Доступ разрешён только по
  точной site-qualified записи текущего узла в persisted V2 execution contract (canon §12.5,
  §4.5). Отсутствие manifest/slot, несовпадение tenant или capability приводит к deny-baseline.
  Process-local population и fail-open escape hatch отсутствуют by-construction.
- **No resource allowlist** (`resource_accessor.rs:24`). В отличие от кредов, allowlist для ресурсов
  нет: скоупинг намеренно принадлежит topology-слою (pool scope, daemon scope), не engine.
- **Два retry-слоя, непересекающиеся по границе триггера** (ADR-0042): Layer 1 (in-call,
  `nebula-resilience::retry_with` внутри экшена — engine видит лишь финальный исход) и Layer 2
  (operator-declared `NodeDefinition.retry_policy` — после `Running → Failed` engine паркует узел в
  `NodeState::WaitingRetry` с `next_attempt_at`; cancel / terminate / budget breach дренят
  parked-retries в `Cancelled` без re-dispatch; глобальный cap — `ExecutionBudget.max_total_retries`,
  canon §11.2).
- **Unrecognized resource kind = typed error.** `ResourceActivatorRegistry` при незнакомом kind
  возвращает типизированный `RegistrarError`, не паникует (`resource/registrar.rs`).

## 6. Известные напряжения / долг (честно)

1. **Самоссылочный typo после поглощения runtime.** `lib.rs:9` («delegates action dispatch to
   `nebula-engine`») и `lib.rs:81-83` («absorbed `nebula-engine` public surface») — оба должны
   читаться `nebula-runtime`.
2. **README рассинхронизирован с кодом.** `README.md:7,30,100,128` ссылаются на `nebula-runtime`
   как на отдельный sibling-крейт, которого больше нет (поглощён). `last-reviewed: 2026-04-17`,
   status `partial`.
3. **Re-export shim-слой ADR-0092.** `credential/mod.rs` удалён (sole-management-writer:
   единственный management-writer — `CredentialController`); `rotation.rs` в дереве отсутствует —
   строка ниже о нём осталась от периода, когда shim ещё существовал.
4. **Legacy-путь регистрации экшенов удалён (ADR-0098 D0, PR3).** Registry и runtime
   работают через единый factory-spine (`ActionFactory` → `ActionHandle`).
5. **Legacy ExecutionRepo vs spec-16 store.** Двойной seam схлопнут (ADR-0072): остался только
   spec-16 port-стore — `ExecutionStore::acquire_lease` / `commit` (CAS на `version` +
   `FencingToken`); legacy-ветка отсутствует — без сконфигурированных store'ов движок работает
   без lease (`Ok(None)`).
6. **`engine.rs` ~9.8k строк** — монолит, признан в AGENTS.md «largest, load-bearing»; декомпозиция
   откладывается.
7. **TODO `engine.rs:1086`** — warning-лог при failure cleanup'а prior run.
8. **`ExecutionBudget` переехал в `nebula-execution`** — import cleanup pending (`engine.rs`,
   README Appendix).
9. **Edge-gate уже, чем заявлено** (§10): downstream-edge gate блокирует только локальные рёбра, не
   полный граф — multi-hop conditional flows покрыты слабее, чем рекламируется.

## 7. Роль в пост-0092 credential/resource модели

После ADR-0092 credential-подсистема консолидирована в **один** крейт `nebula-credential`
(contract + runtime + `CredentialService` facade + builtin-типы; крейты `credential-runtime` /
`credential-builtin` / `testutil` / `vault` УДАЛЕНЫ). Это напрямую перекраивает engine с двух сторон.

**Credential (Plane B).** Engine **больше не владеет** резолвером / refresh / rotation-state —
всё переехало в `nebula_credential::runtime`. В engine остался ровно один мост:
- `EngineCredentialAccessor` (`credential_accessor.rs`) — deny-by-default мост от node-scoped
  durable binding manifest к opaque credential guard.

`credential/`-модуль с `default_in_memory_coordinator()` удалён (sole-management-writer):
последний прямой writer-путь вне `CredentialController` закрыт; test/desktop-композиция
(`crates/api/src/ports/credential_service_factory.rs`) теперь собирает `InMemoryRefreshClaimRepo` +
`RefreshCoordinator::new_with` сама.

Резолвер generic по конкретному типу `C` и вызывает `C::project(&state)` напрямую — type-erased
projection-registry не нужен (`StateProjectionRegistry` был vestigial, удалён в ADR-0088 D3;
capability + metadata теперь живут только на `nebula_credential::CredentialRegistry`). Conference-
коррекции (которые движутся **внутри** `nebula-credential`, не здесь): `policy(&State)` как routing
**снят** в пользу capability-сабтрейтов (`crates/credential/src/lifecycle.rs`); `CredentialSelector`
для owner-изоляции; узкий типизированный `RefreshTransport` seam; lease как first-class. **Phase-5
target design, implementation pending:**
[контракт](../../schema/docs/PHASE5_PROPERTY.md) сохраняет явные `Input` / `Properties` / `Config`
и существующие behavior families. Value-only `#[property(...)]` и отдельный `#[slot(...)]`
не меняют engine consumer `slot_bindings`, `FromWorkflowNode`, root-shape и exact-schema proof boundaries.
Slots остаются вне `HasSchema` и persisted parameter/config values. Target presentation не выдаёт
slot/tenant authority; semantic decoupling требует будущей versioned migration, при сохранении
консервативного полного schema equality, включая UI.

**Resource.** Per-slot rotation **fan-out** уехал в `nebula-resource`
(`credential_fanout/`, ex-engine). Engine остаётся:
- **bind-population (M12.4): credential-сторона закрыта 2026-09-13.** `CredentialSlotResolver`
  (`nebula_credential::CredentialSlotResolver`) подключён через `with_credential_resolver` и вызывается на
  execution-пути (`engine/frontier.rs:2322`); доходит он до `CredentialProjectionRuntime`
  (`crates/credential/src/runtime/projection/mod.rs`). Stored activation наполняет reverse index через
  `register_and_bind`, если resolver-backed reconciliation driver работает;
- `resource/registrar.rs` — seam активации kinds в `nebula_resource::Manager` (stored row → typed);
- `rotation.rs` — в дереве отсутствует (строка сохранена как историческая пометка; shim fan-out
  при возвращении ротации должен жить в `nebula-resource`, а не здесь);
- `scoped_resources.rs` / `LayeredResourceAccessor` — engine-сторона scoped→global precedence;
- `EngineResourceAccessor` — без allowlist (скоупинг у topology, не engine).

**Что остаётся истинным.** Consumer-binding модель: action/resource объявляют `#[credential]` /
`#[resource]` слоты и получают `CredentialHandle<C>`; `slot_bindings` отделены от parameters;
персистентность values-only (схема — из зарегистрированных типов через `HasSchema → nebula-metadata
→ API-каталог`). Все эти контракты engine **транзитом передаёт**, не владеет ими.

**Что меняется.** При коллапсе крейтов за sole-public `nebula-sdk` **shim-слои engine — первое, что
схлопывается**: `credential/mod.rs` re-export уже удалён; `rotation.rs` исчезает, как только
ротационный shim (если он вернётся) переедет на канонические пути
`nebula_credential::*` / `nebula_resource::*`.

## 8. Forward design / открытые вопросы

- **Удалить shim-слой (P1).** `credential/mod.rs` уже удалён. Остаётся: при возвращении
  `rotation.rs` — прямая миграция импортов на канонические пути и удаление shim'а: канон
  (`docs/PRODUCT_CANON.md`, таблица *is / is not*) не допускает compatibility shims.
- **Активация сохранённых ресурсов (2026-09-23).** `StoredResourceActivator`
  (`src/resource/activation.rs`, подключается `with_stored_resources`) лениво, по одной строке,
  регистрирует в `Manager` строки `ResourceStore`, которые называет манифест привязок durable-хода:
  проверка вида и объявленных credential-слотов → `CredentialSlotResolver` → `register_resource`
  с `row_id` в идентичности строки реестра. Одна активация на версию строки (single-flight),
  удалённая строка снимается из `Manager`, ошибка строки логируется и не валит ход. Узел получает
  идентичность своей строки поверх scope-снимка. Привязки узла хранятся по слотам (`SlotRows`), поэтому
  узел может держать два ресурса одного вида; отказ получает только запрос по виду, без слота.
  Узел, который просит неактивированный ресурс, получает причину (`RowRefusal`,
  `src/resource/bound_rows.rs`); если причина временная, повтор узла активирует строку заново.
  Обновлённый секрет ставится в работающую строку без перерегистрации.
  Operator topology and resilience settings reach typed registration; row/account identities
  scope rate limits. Credential material is reconciled from durable projection while a live
  driver is attached. No resource-definition outbox subscription is claimed here.
- **Stored resource bindings.** The worker wires `StoredResourceActivator`, plugin factories and
  `CredentialSlotResolver`. Execution activation resolves the row's declared slots and calls
  `register_and_bind` when the reconciliation driver is live. The driver reads durable credential
  projection; notifications are optional wake hints. No second credential writer is introduced.
  The worker starts and supervises this driver before consuming commands, reports typed startup
  failures, and cancels and joins it before resource-manager teardown. Unexpected completion
  stops the worker rather than leaving resource rows without reconciliation.
  Three first-party kinds use it, `http.api` of `nebula-plugin-http`, `ai.model` of
  `nebula-plugin-ai` and `postgres.database` of `nebula-plugin-postgres`; that alone does not
  justify promoting the resource crate to stable.
- **Схлопнуть двойной store seam — закрыто (ADR-0072).** Двойной seam схлопнут: остался только
  spec-16 storage-port (`ExecutionStore::acquire_lease` / `commit`, CAS на `version` +
  `FencingToken`); legacy `ExecutionRepo`-ветка удалена — без сконфигурированных store'ов движок
  работает без lease (`Ok(None)`). Бывшие якоря `engine.rs:1127/1231/1727` мертвы — `engine.rs`
  декомпозирован в `crates/engine/src/engine/`; см. item 5 §6 выше.
- **Legacy action-dispatch путь удалён (ADR-0098 D0, PR3).** Registry и runtime теперь
  factory-only; `legacy_register_*_with_metadata` и `ActionHandler`-fallback ликвидированы.
- **Переселить cross-layer мосты.** `credential_accessor.rs` / `resource_accessor.rs` архитектурно
  принадлежат `nebula-credential` / `nebula-resource` как extension points; перенос — кандидат-
  рефактор после закрытия gap'ов выше (README признаёт прямо).
- **Декомпозиция `engine.rs`.** ~9.8k строк load-bearing монолита — риск для maintainability и для
  per-crate-green инкрементов; выделение control-plane / frontier / retry в подмодули.
- **Обновить README и self-referential docs.** Снять `nebula-runtime`-как-sibling ссылки и
  `lib.rs` typo после поглощения runtime; синхронизировать `last-reviewed`.
- **Решено (sole-management-writer):** `credential/`-модуль удалён вместе с
  `default_in_memory_coordinator()`; Plane-B в engine сводится к accessor-мосту
  (`EngineCredentialAccessor`), координатор для тестовых композиций собирают сами потребители.
