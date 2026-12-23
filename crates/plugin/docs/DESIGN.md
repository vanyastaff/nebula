# nebula-plugin — design

| Field | Value |
|-------|-------|
| **Status** | Partial — mutable registry active; default-public frozen identity is consumed by activation, persisted catalogs, server materialization and exact-flavor dispatch; stable freeze acceptance remains open (§9) |
| **Layer** | Composition / registration unit (in-process; над `nebula-action`/`nebula-credential`/`nebula-resource`) |
| **Redesign role** | **Затронут косвенно** — чистый потребитель/индексатор credential- и resource-фасадов; собственной credential/resource-логики не содержит, но dyn-поверхность обоих каскадирует сюда. |
| **Related** | ADR-0091 (out-of-process retired, in-process Plugin Distribution Unit), ADR-0027 (`ResolvedPlugin`, namespace-инвариант, registry-аксессоры), ADR-0092 (credential consolidation), PRODUCT_CANON §3.5 / §7.1 / §13.1 |

---

## 1. Назначение и границы

`nebula-plugin` — это **in-process Plugin Distribution Unit** (ADR-0091): трейт
`Plugin` объединяет actions / credentials / resources под одной версионированной
идентичностью, чтобы движок мог каталогизировать их без переизобретения
per-integration регистрации. Плагин — это единица **регистрации**, а не единица
размера: полноценная интеграционная крейта и микро-плагин используют один контракт.

**Владеет:** трейтом `Plugin` (object-safe контейнер runnable trait-объектов);
`ResolvedPlugin` (eager-кэш компонентов с инвариантом неймспейса `{plugin.key()}.`;
исключение: встроенные типы credential вроде `api_key` не имеют неймспейса, их вносит
один плагин на registry, остальные объявляют зависимость от него);
in-memory `PluginRegistry` (`PluginKey -> Arc<ResolvedPlugin>`); таксономией
`PluginError` / `ComponentKind`; immutable `FrozenPluginRegistry`, `PluginSet` и
`WorkerFlavorRevision`; derive-макросом `#[derive(Plugin)]`
(подкрейт `nebula-plugin-macros`); парсером `plugin.toml`.

**Явно НЕ делает:** не исполняет компоненты и не содержит credential/resource-логики
— только хранит и индексирует их trait-объекты; не выполняет process/WASM-изоляцию
(out-of-process retired, ADR-0091 / canon §12.6); не персистит (registry чисто
in-memory, durability — в `nebula-storage`); не отвечает за thread-safety
(`PluginRegistry` без внутреннего лока — `RwLock` навешивает вызывающий, `PluginRegistry` в registry.rs).
По решению sole-public-sdk (публичен только `nebula-sdk`) крейт **internal** — его
поверхность можно ломать без внешнего semver-обязательства.

## 2. Публичная поверхность

| Item | Where |
|------|-------|
| `trait Plugin` (object-safe): `manifest()`, `key()`/`version()` форвардят в manifest | `src/plugin.rs:27` |
| `Plugin::actions() -> Vec<Arc<dyn ActionFactory>>` | `src/plugin.rs:39` |
| `Plugin::credentials() -> Vec<Arc<dyn AnyCredential>>` | `src/plugin.rs:47` |
| `Plugin::resources() -> Vec<Arc<dyn ResourceFactory>>` | `src/plugin.rs:61` |
| `Plugin::on_load` / `on_unload` (default no-op) | `src/plugin.rs:74 / 81` |
| `ResolvedPlugin` + `from(impl Plugin)` (вызывает списки ровно один раз, валидирует префикс + within-plugin дубли) | `src/resolved_plugin.rs` (`ResolvedPlugin`, `ResolvedPlugin::from`) |
| `ResolvedPlugin::action()/credential()/resource()` — O(1) lookup | `src/resolved_plugin.rs` (`action`/`credential`/`resource`) |
| `ResolvedPlugin::actions()/credentials()/resources()` — итераторы | `src/resolved_plugin.rs` (`actions`/`credentials`/`resources`) |
| `PluginRegistry` + `register` (fail при дубле key) | `src/registry.rs` (`PluginRegistry`, `PluginRegistry::register`) |
| `PluginRegistry::get/contains/remove/clear/iter/len` | `src/registry.rs` (`impl PluginRegistry`) |
| `PluginRegistry::freeze` / `FrozenPluginRegistry` | `src/registry.rs` |
| `PluginSet` / `PluginContractDescriptor` / `WorkerFlavorRevision` | `src/flavor.rs` |
| `WorkerFlavorContext` | `src/flavor_context.rs` |
| `all_actions/all_credentials/all_resources` (плоские, для bulk-регистрации движком на старте) | `src/registry.rs` (`PluginRegistry::all_*`) |
| `resolve_action/credential/resource` по полному ключу (O(plugins); интроспекция/каталог) | `src/registry.rs` (`PluginRegistry::resolve_*`) |
| `PluginError` (`derive(Classify)`, коды `PLUGIN:*`) + `ComponentKind` | `src/error.rs:28 / 7` |
| `PluginManifest` / `PluginManifestBuilder` / `ManifestError` — re-export | `src/manifest.rs:10` (канон — `nebula-metadata`) |
| `PluginKey` — re-export из `nebula-core` | `src/lib.rs:46` |
| `#[derive(Plugin)]` (атрибуты `key/name/description/version/group`, генерирует `manifest()`) | `macros/src/lib.rs:41` |
| `plugin_toml::parse_plugin_toml(&Path) -> PluginTomlManifest` (читает `[nebula].sdk` VersionReq + опц. `[plugin].id`-guard) | `src/plugin_toml.rs:107` |
| `PluginTomlManifest` / `PluginTomlError` | `src/plugin_toml.rs:19 / 32` |

`PluginError` варианты: `NotFound`, `AlreadyExists`, `InvalidManifest(#[from] ManifestError)`,
`NamespaceMismatch`, `DuplicateComponent`. `lib.rs` несёт `#![forbid(unsafe_code)]`,
`#![warn(missing_docs)]`.

## 3. Зависимости и зависимые

- **Deps (workspace):** `nebula-plugin-macros` (path=macros), `nebula-core`,
  `nebula-error` (derive), `nebula-metadata`, `nebula-action`, `nebula-credential`,
  `nebula-resource`. **Внешние:** `semver`, `serde`, `thiserror`, `toml="1"`.
  `sha2`. **Dev:** `nebula-schema`, `nebula-workflow`, `insta`, `rstest`, `tempfile`.
- **Зависимые:** `nebula-engine` (engine/Cargo.toml:30), `nebula-api` (api/Cargo.toml:30),
  `nebula-sdk` (sdk/Cargo.toml:22). Движок — главный потребитель `all_*`
  (bulk-регистрация на старте); api — `resolve_*` (интроспекция/каталог).

## 4. Внутренняя архитектура

- `src/lib.rs` — фасад + re-exports.
- `src/plugin.rs` — базовый трейт `Plugin`.
- `src/resolved_plugin.rs` — `ResolvedPlugin` + три `build_*_index` (одно прохождение
  списков `Plugin`, проверка namespace-префикса и within-plugin дублей, построение
  eager-карт для O(1) lookup).
- `src/registry.rs` — `PluginRegistry` (карта `PluginKey -> Arc<ResolvedPlugin>`);
  плоские `all_*` фолдят по всем плагинам, `resolve_*` ищут по полному ключу.
- `src/flavor.rs` / `src/flavor_context.rs` — canonical plugin-set/flavor identity и
  execution-facing view; `PluginRegistry::freeze` закрывает mutable assembly epoch.
- `src/error.rs` — `PluginError` / `ComponentKind` + ручной `PartialEq`.
- `src/manifest.rs` — чистый re-export shim из `nebula-metadata`.
- `src/plugin_toml.rs` — единственный `pub mod` (НЕ re-export в корень); парсер `plugin.toml`.
- `macros/` (`nebula-plugin-macros`) — derive `Plugin`.

Поток данных: автор пишет `impl Plugin` (или `#[derive(Plugin)]`) →
`ResolvedPlugin::from` фиксирует компоненты один раз и валидирует инварианты →
`PluginRegistry::register(Arc<ResolvedPlugin>)` → движок читает `all_*`,
интроспекция читает `resolve_*`.

## 5. Инварианты и контракты

- **Phase-5 target, implementation pending.** The
  [revised authoring contract](../../schema/docs/PHASE5_PROPERTY.md#durable-compilation)
  requires a new compiler epoch for scheme-based slot requirements, binding conditions
  and policy-v2 schema records. Plugin compilation owns frozen provider candidate sets,
  dependency-closure checks, producer-outbound/consumer-inbound connection checks and
  exact recorded-plan comparison. It remains pure and grants no tenant authority.
  Existing epochs, schema envelopes and hash goldens keep their original interpretation.
- **Checked definitions.** Component metadata and `HasSchema` construction return typed
  failures. Registry snapshots and intrinsic compiler schemas propagate these errors instead
  of substituting empty definitions; subsequent validation consumes owned `AuthoredValue` trees.
- **Recorded value identity.** Literal JSON uses `AuthoredValue::from_data`; only explicit
  expression/template record variants become programs. Persisted graph-v1/v2 hash domains keep
  their original framing and `canonical_json_v1` bytes, independently of tree serde/canonical
  encoding. Existing recorded-plan golden IDs must not be updated during this migration.
- **Scalar contract epoch.** Compiler 4/hash 2 uses the existing record-v1 framing and JSON-v1
  hash projection. Legacy Record/Any/Union schema envelopes remain v1; scalar envelopes are v2
  with the schema-owned descriptor v1. Compiler 1 and 3 remain legacy-schema-only decoders.
  Exact registry checks continue accepting compiler 3 when its contracts match, but never
  reinterpret a recorded empty Record as the null schema now emitted for unit types.
- **Node root rules.** The compiler and the record checker refuse parameters that already
  break a root rule. A rule that waits for a source is not proven here: the engine
  validates the complete input before the action runs. Empty-map passthrough inputs, rules
  over the whole object and rules that read a computed secret remain rejected. Compiler 1 and 3 keep rejecting node root rules.
- **Source ports.** An edge leaves the intrinsic error port or a main port the source node
  has: a declared flow port, or a port of a dynamic output whose list is plain data.
  The compiler refuses an edge from `error` when the source has a main port of that name too.
- **Namespace-инвариант (canon §13.1, ADR-0027).** Каждый ключ компонента начинается
  с `{plugin.key()}.`; нарушение → `NamespaceMismatch`. Проверяется в
  `ResolvedPlugin::from` **до** попадания в registry — by-construction, не by-convention.
- **No within-plugin duplicates.** Дубль ключа внутри плагина → `DuplicateComponent`
  (с `ComponentKind`), ловится при построении индексов.
- **Single source of truth (canon §7.1 / §13.1).** `impl Plugin` — единственный
  runtime-источник того, что регистрируется; нет вторичного манифеста, дублирующего
  `fn actions/credentials/resources`. Списки вызываются ровно один раз
  (`ResolvedPlugin::from` в resolved_plugin.rs).
- **Registry-дедупликация по key.** `register` падает при дубле `PluginKey`
  (`AlreadyExists`) в `PluginRegistry::register`.
- **Единственный владелец ключа компонента в frozen registry.** Namespace-проверка каждого
  плагина пропускает один и тот же ключ, если неймспейсы плагинов пересекаются
  (`acme` и `acme.storage` оба допускают `acme.storage.run`). Mutable `register` это не ловит;
  `freeze` отказывает с `RegistryFreezeError::DuplicateComponentKey`
  (`PLUGIN_FREEZE:DUPLICATE_COMPONENT_KEY`) и называет обоих владельцев; при нескольких
  коллизиях выбирается наименьшая (вид, затем ключ). Поэтому `resolve_*` на frozen registry не зависит
  от порядка итерации `HashMap`.
- **Cross-plugin dependency rule (in-process, ADR-0091).** Типы чужого плагина
  доступны только через `Cargo.toml [dependencies]`; замкнутость зависимостей
  обеспечивает компилятор на этапе линковки.
- **Thread-safety — НЕ инвариант крейта.** `PluginRegistry` без внутреннего лока;
  синхронизация — на вызывающем.
- **Frozen identity — Partial.** API default-public; activation, persisted catalogs,
  server materialization и exact-flavor dispatch уже потребляют frozen epoch (см. §6.2).
  Stable freeze требует Phase-5 end-to-end доказательства (см. §9). `PluginSetId` — independent
  pin, не proof schema/runtime behavior, authorization или полного frozen registry.

## 6. Известные напряжения / долг

Сверено с деревом 2026-10-05. Пункты 1–4, 6 и 7 закрыты, пункт 5 принят с обоснованием.

1. **`plugin_toml` vs in-process модель — закрыто.** Решение: парсер остаётся в крейте
   (маркер `plugin.toml` читается без компиляции плагина для pre-compile tooling), а не
   уезжает в отдельный крейт: у него нет runtime-потребителей, он небольшой и покрыт
   `tests/plugin_toml_parse.rs`. Doc-комментарии `src/plugin_toml.rs` и README переписаны под
   in-process реальность (ADR-0091): нет spawn процесса, IPC и wire-протокола; парсинг —
   не подпись и не аутентификация (canon §12.6). Ни один крейт больше не заявляет non-goal,
   который реализует.
2. **Frozen epoch — «ещё не operational» устарело.** Замороженный реестр уже потребляется
   downstream-крейтами: `FrozenPluginRegistry` / `WorkerFlavorRevision` используются activation, persisted
   plan/flavor каталогами, server-материализацией и exact-flavor dispatch
   (`crates/engine/src/daemon/routing.rs`, `control_consumer.rs`, `execution_sink.rs`;
   контрактные тесты в `crates/api/tests/activation_diagnostic_contract*`). Строка статуса в
   `docs/MATURITY.md` не меняется здесь: переход в `stable` требует end-to-end доказательства
   на Phase-5 плагине и зависит от других задач (см. §9).
3. **README vs сигнатуры — закрыто (устаревший пункт).** README перечисляет
   `actions() -> Vec<Arc<dyn ActionFactory>>`, `credentials() -> Vec<Arc<dyn AnyCredential>>`,
   `resources() -> Vec<Arc<dyn ResourceFactory>>`, что совпадает с `src/plugin.rs`.
4. **Обрубленные doc-комментарии — закрыто.** Оборванные заголовки `src/plugin_toml.rs:1` и
   `src/manifest.rs:1` восстановлены; `src/plugin.rs` и `src/resolved_plugin.rs` уже были
   исправлены ранее.
5. **Двойная поверхность ключа credential — закрыто.** Ключ компонента объявляется один раз
   (`Component::KEY` у credential и resource), а допущенное определение получает его при admission,
   поэтому `AnyCredential::key()` и ключ определения не могут разойтись. Сверка в
   `ResolvedPlugin::from` и ошибки `ComponentKeyMismatch` / `InvalidComponentKey` удалены:
   невалидный литерал ключа теперь ошибка компиляции.
6. **`lib.rs` и `PluginManifest` — закрыто.** Модульная документация теперь говорит, что тип
   канонически живёт в `nebula-metadata` и лишь re-export'ится здесь.
7. **Глобальная уникальность ключей компонентов — закрыто.** Пересекающиеся неймспейсы
   плагинов позволяли двум плагинам выставить один полный ключ, и `resolve_*` выбирал
   владельца по порядку `HashMap`. `freeze` теперь отказывает с `DuplicateComponentKey`
   (см. §5; `tests/frozen_registry.rs`).

## 7. Роль в пост-0092 credential/resource модели

`nebula-plugin` — **потребитель обоих фасадов**, без собственной credential/resource-логики.
Он завязан на три dyn-поверхности нижних слоёв и просто хранит/индексирует их trait-объекты,
поэтому любой сдвиг этих поверхностей каскадирует сюда механически.

- **Credential seam.** `Plugin::credentials()` отдаёт `Vec<Arc<dyn AnyCredential>>`
  (`src/plugin.rs:47`); индексы `ResolvedPlugin` ключуют их по типизированному metadata-ключу.
  Пост-ADR-0092 `nebula-credential` стал единым крейтом (contract + runtime + facade +
  builtin; `credential-runtime`/`builtin`/`testutil`/`vault` удалены). Для plugin это
  меняет **источник** dyn-типа, но не контракт регистрации: `AnyCredential` остаётся
  индексируемым trait-объектом. Если rewrite двинет dyn-поверхность (scheme-enum /
  Protocol-модель, судьба `AnyCredential::key()`), правки локализованы в
  `plugin.rs` / `resolved_plugin.rs` / `registry.rs` (`all_credentials`/`resolve_credential`).
- **Key-поверхность.** Ключ индекса берётся из допущенного определения
  (`CredentialDefinition::base().key()`), которое registry штампует значением `Credential::KEY`.
  Отдельной сверки с `AnyCredential::key()` нет: `AnyCredential` запечатан, и обе поверхности
  читают одну константу.
- **Resource seam.** `Plugin::resources()` отдаёт `Vec<Arc<dyn ResourceFactory>>`
  (`src/plugin.rs:61`). Plugin сохраняет factory и её проверенный metadata/dependency/type
  snapshot; он не активирует ресурсы и не участвует в bind-population. Физический lifecycle
  и per-slot rotation остаются у владельца `nebula-resource`.
- **Что остаётся неизменным.** Namespace-инвариант, single-source-of-truth-регистрация,
  registry-дедуп и in-process cross-plugin closure (ADR-0091) ортогональны
  credential/resource-rewrite. Plugin остаётся **каталогизатором**: компоненты декларируют
  слоты (`#[credential]`/`#[resource]`) и получают `CredentialGuard<Scheme>` на уровне
  action/resource, но это происходит **ниже** plugin — он лишь поставляет типы в каталог
  (values-only persistence, schema из зарегистрированных типов через `HasSchema` →
  `nebula-metadata` → API-каталог). Façade-уровня credential (policy(&State)-routing,
  CredentialSelector, RefreshTransport, lease) plugin не видит и видеть не должен.
- **Selector provenance.** Current compiler records defaults as owner-local slot-key names and
  explicit node overrides as credential-ID or resource-ID selectors. Prefixes do not determine
  meaning. Older wire records remain decodable and surface `Legacy` provenance; the new provenance
  participates in the `nebula.executable-plan.graph.v3` content identity.

## 8. Forward design / открытые вопросы

1. **Подтвердить Phase-5 end-to-end frozen acceptance.** Production consumption уже есть (§6.2).
   Статус может уйти из `partial` только после end-to-end доказательства на Phase-5 плагине:
   compiler, admission, persisted routing и exact-flavor dispatch (критерии — §9).
2. **Судьба `plugin_toml` — решено (§6.1).** Парсер остаётся в крейте как маркер для
   pre-compile tooling; документация приведена в соответствие in-process модели.
3. **Финализировать key-поверхность вслед за credential-rewrite.** Когда
   `nebula-credential` схлопнёт двойную key-поверхность, убрать сверку `AnyCredential::key()` с
   metadata-ключом в `ResolvedPlugin::from` и зафиксировать единственный канонический ключ.
4. **Обрубленные doc-комментарии — очищены (§6.4).** Не оставлять plan-id в коде.
5. **Риск каскада dyn-поверхностей.** Поскольку три метода `Plugin` буквально возвращают
   `Arc<dyn ...>` нижних крейтов, любой breaking-change их трейт-объектов ломает компиляцию
   здесь. Это приемлемо (крейт internal, sole-public-sdk), но `ResolvedPlugin`/`PluginRegistry`
   тесты должны идти в одном PR с credential/resource dyn-сдвигами.

## 9. Frozen acceptance evidence

`docs/MATURITY.md` keeps the frozen path `partial` until one composed path has retained results
at a single revision. Registry and compiler tests prove individual contracts; they do not prove
that path.

Already proven by tests in this crate:

- `ResolvedPlugin::from` namespace and within-plugin duplicate refusals, and credential
  key-surface agreement (`tests/resolved_plugin.rs`).
- `all_*` / `resolve_*` ownership across several registered plugins, on both the mutable and the
  frozen registry (`tests/resolved_plugin.rs`).
- A plan over a built-in credential type compiles through a declared dependency on the
  plugin that contributes it, and is refused without one
  (`tests/builtin_credentials.rs`).
- Freeze refusal of a component key exposed by plugins with overlapping namespaces, with a
  positive control for distinct keys (`tests/frozen_registry.rs`).

Still required before the row reads `stable` (tracked in issue 1014):

- One SDK-only consumer declares a Phase-5 action, credential, and resource and contributes all
  three through `#[derive(Plugin)]`. This depends on the Phase-5 derives (issues 997 and 998) and
  the SDK-only fixture (issue 1001).
- That plugin resolves, freezes, compiles, and dispatches end to end on SQLite: the frozen plan is
  admitted, owner-scoped bindings resolve, and the action runs with its resource and projected
  credential.
- Persisted plan/flavor records round-trip through their versioned readers, and loading against a
  changed component version or flavor fails closed.

Signing and `PluginCapabilities` enforcement stay planned (canon §12.6). Plugins are trusted,
statically linked, in-process code; this acceptance adds no process or WASM isolation.
