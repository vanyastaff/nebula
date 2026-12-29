# nebula-resource — design

| Field | Value |
|-------|-------|
| **Status** | `frontier` — stored activation and credential reconciliation are implemented; two first-party resource kinds ship (`http.api` and `postgres.database`), and remaining admission limits are not complete |
| **Layer** | Domain (engine-owned resource lifecycle; depends on credential/schema/eventbus, consumed by action/engine/sdk/plugin) |
| **Redesign role** | **Touched — фронт текущего credential/resource redesign.** Уже принял ADR-0093 (teardown-контракт + topology bind-inversion) и шаг 5 ADR-0092 (перенос `credential_fanout/` из engine). Stored activation связывает credential slots до публикации строки, если работает reconciliation driver. С workspace поставляются два вида: `http.api` из `nebula-plugin-http` и `postgres.database` из `nebula-plugin-postgres`. |
| **Related** | ADR-0092 step 5, ADR-0093, PRODUCT_CANON L2-§11.4 (release best-effort on crash) / L2-§13.3 (attributable lifecycle) / §3.5 (что есть «Resource») |

---

## 1. Назначение и границы

`nebula-resource` позволяет многим запускам workflow пользоваться одним подключением к внешней системе (пул БД, HTTP-клиент, SDK-клиент), не владея им. Action живёт одну ноду одного запуска, поэтому сам он не может:

- **делить** подключение с другими запусками;
- **ограничивать** число одновременных обращений и запросов в секунду на все запуски сразу;
- **следить за credential**: принять новый секрет после ротации и остановить работу после отзыва;
- **отчитаться о вызове**: ушёл ли запрос и можно ли его повторить.

Всё это делает движок на уровне одной зарегистрированной строки. Паттерн — Bulkhead (Release It!): истощение одной строки не каскадит на остальные. Крейт задаёт, как ресурс живёт, а не какие ресурсы бывают. Action-код получает `ResourceHandle<R>` и сабмитит на нём units: каждая попытка чекаутит здоровый инстанс, эффекты журналируются engine (`src/call/row.rs`). `ResourceGuard<R>`, который дерефится в `R::Instance` и освобождается на drop, — host-only лиза (manager/engine/tests), с 0.27.0 не action route (`src/guard.rs`).

**Владеет:** acquire-петлёй (framework-owned, не у топологии), health-check / hot-reload / scope-bounded release, fenced idle-queue (`InstanceStore`), двухфазным credential-revoke (taint→drain), structural dedup/resolution key (`SlotIdentity`), generation-stamped слот-ячейками (`SlotCell`), per-slot ротационным fan-out (под feature `rotation`), типизированной ошибкой с retry-классификацией. Tenant authentication/authorization остаётся обязанностью host admission и не выводится из `SlotIdentity`.

**ЯВНО НЕ делает:** не хранит ключи и не шифрует (это `nebula-storage` / `nebula-crypto`); не определяет credential-типы и не выполняет refresh/rotation-state (это `nebula-credential`); не содержит long-running worker'ов и pull-подписок — `Daemon` / `EventSource` живут в `nebula_engine::daemon` (канон §3.5 резервирует «Resource» под pool/SDK-клиенты, README.md).

## 2. Публичная поверхность

| Элемент | Где |
|---------|-----|
| `Provider` — центральный трейт: assoc `Config`/`Instance`/`Topology`, `key()`, `create/check/destroy`, per-slot `on_credential_refresh` (ответ `CredentialRefresh`: `Applied` или `Replace`)/`on_credential_revoke` | `src/resource.rs` |
| `HasCredentialSlots` — epoch-fold по слотам, эмитится derive `Resource` | `src/resource.rs` |
| `ResourceConfig` (supertrait `HasSchema`, `validate`+`fingerprint`); `TeardownCx`/`TeardownReason` (ADR-0093); `CheckCost` | `src/resource.rs` |
| `Topology<R>` — открытый entry-centric трейт; framework владеет штатной петлёй и terminal teardown; topology получает borrowed stores как trusted in-process plugin и обязана соблюдать lifecycle contract | `src/topology/contract.rs` |
| `Topology::lease_capacity` — сколько лиз строка выдаёт одновременно; `Topology::single_instance` — у строки никогда не бывает двух инстансов сразу (`Bounded::exclusive`) | `src/topology/contract.rs` |
| `InstanceStore<S>` — fenced idle-queue; `RetainedStore<S>` + opaque `RetainedId` — non-cloneable framework owner для долгоживущих roots без public drain/remove-and-take | `src/topology/store.rs`; `src/runtime/retained_store.rs` |
| Встроенные топологии `Pooled<R>` / `Resident<R>` / `Bounded<R>` (capped/exclusive/unbounded) + hook-трейты `PoolProvider`/`ResidentProvider`/`BoundedProvider` | `src/runtime/pool.rs`, `resident.rs`, `bounded.rs`; `src/topology/pooled.rs`, `resident.rs`, `bounded.rs` |
| `Manager` — единая воронка `register(RegistrationSpec)`, acquire-dispatch, revoke (`TaintedSlot`/`RevokeTail`), shutdown | `src/manager/mod.rs` |
| `RegistrationSpec<R>` — plain struct (без builder): resource/config/scope/slot_identity/topology/recovery_gate | `src/manager/options.rs` |
| `SlotIdentity` (`Unbound`/`Structural`) — структурный ключ dedup/resolution, не tenant authority; `DedupKey` | `src/dedup.rs` |
| `SlotCell<S>` — публичная generation-stamped lock-free ячейка слота | `src/slot.rs` |
| `ResourceGuard<R>` — выданная `Manager` RAII-лиза topology entry; host-only (manager/engine/tests), с 0.27.0 не action route и не экспортируется SDK. Action держит `ResourceHandle<R>` (`ResourceRef<R>` и `HasResourcesExt` удалены) | `src/guard.rs`; `src/call/row.rs` |
| `Registry`, `LookupOutcome`, `ManagedResourceView` — type-erased хранилище, scope-aware read-only lookup; operational handle остаётся crate-private | `src/registry.rs` |
| `ReleaseQueue` — best-effort async drain (§11.4); `RecoveryGate`+`RecoveryTicket`/`GateState` — придерживает вызовы строки, пока сервис молчит; есть у каждой строки, настраивается в `ResiliencePolicy` | `src/release_queue/mod.rs`; `src/recovery/gate.rs` |
| `Error`/`ErrorKind`; `ResourceEvent`; `ResourceOpsMetrics`/`ResourceOpsSnapshot` | `src/error.rs`; `src/events.rs`; `src/metrics.rs` |
| `ResourceContext` + scope-хелперы; `AcquireOptions`; `ReloadOutcome`; `ResourcePhase`/`ResourceStatus` | `src/context.rs`; `src/options.rs`; `src/reload.rs`; `src/state.rs` |
| feature `rotation`: `ResourceFanoutDriver`, `ResourceFanoutIndex`, `Bind`, `RotationOutcome` | `src/credential_fanout/` |
| Derive (subcrate `macros/`): `Resource`, `ResourceConfig`, `ClassifyError` | `macros/src/lib.rs` |
| Реэкспорты чужого: `Credential`/`CredentialContext`/`CredentialId`, `HasSchema`/`Schema`/`ValidSchema`, `Subscriber`, `ResourceKey`/`ScopeLevel`/`resource_key!`; `prelude` | `src/lib.rs` |

## 3. Зависимости и зависимые

- **Deps:** `nebula-component`, `nebula-core`, `nebula-credential`, `nebula-eventbus`, `nebula-expression` (default-features=false, `cache`), `nebula-metrics`, `nebula-metadata`, `nebula-resource-macros` (path=`macros`), `nebula-schema`, `nebula-error`; рантайм `tokio`/`tokio-util`/`futures`/`async-trait`/`arc-swap`/`dashmap`/`smallvec`/`serde`/`serde_json`/`semver`/`thiserror`/`tracing`. Feature `rotation` без новых deps.
- **Dependents:** `nebula-action`, `nebula-engine` (прокидывает feature `rotation`), `nebula-sdk`, `nebula-plugin`.

## 4. Внутренняя архитектура

- `lib.rs` — фасад, реэкспорты, `prelude`.
- `resource.rs` — `Provider` (built on `nebula_component::Component`: key, `Config` and metadata live there), `ResourceConfig`, `HasCredentialSlots`, re-exported `key_of::<R>()`, immutable `ResourceDefinition` (admitted through `nebula_component::admit` from the shared key-free `Metadata`), recorded readmission evidence, `TeardownCx/Reason`, `CheckCost`.
- `manager/` — `mod` (`Manager`, каноническая doc двухфазного revoke-инварианта), `acquire`, `gate`, `options`, `registration`, `rotation`, `shutdown`.
- `topology/` — `contract` (открытый `Topology<R>`), `store` (`InstanceStore`), `pooled`/`resident`/`bounded` (hook-трейты + конфиги).
- `runtime/` — `pool`/`resident`/`bounded` (сами структуры топологий), `managed` (`ManagedResource`), `acquire_loop` (framework acquire loop), `lease_budget` (общий счёт лиз одной row identity), `sole_instance` (право на единственный открытый инстанс, передаётся вместе с ним), `destroy_batch` (параллельное закрытие инстансов строки).
- `slot.rs` — публичный generation-stamped `SlotCell`; master ресурса удерживается в `runtime/resident.rs`.
- `registry.rs` — type-erased `Registry`, `(key, scope, slot_identity)`-dedup.
- `credential_fanout/` `[feature rotation]` — driver + index ротационного fan-out.
- `guard.rs` / `hook_guard.rs` — RAII guard / внутренний hook-guard.
- `recovery/` — `RecoveryGate`; `release_queue/` — drain; `reload.rs` — `ReloadOutcome`.
- Прочие однотипные модули: `context.rs`, `options.rs`, `dedup.rs`, `error.rs`, `events.rs`, `metrics.rs`, `state.rs`, `topology_tag.rs`.
- `macros/` — subcrate `nebula-resource-macros` (`config.rs`, `field_slots.rs`, `slots.rs`).

**Поток данных (acquire):** `Manager::register(RegistrationSpec)` → дедуп по `(key, scope, slot_identity)` в `Registry` → framework-owned acquire loop в `ManagedResource` дёргает `Topology<R>` за тонкие хуки, тянет инстанс из fenced `InstanceStore` либо создаёт через `Provider::create` (со здоровьем по `Provider::check`) → выдаётся `ResourceGuard<R>` → drop возвращает инстанс в idle-queue или ставит в `ReleaseQueue` (best-effort §11.4). **Revoke:** двухфазный `TaintedSlot`→`RevokeTail` (taint→drain), закрывающий TOCTOU между выдачей гварда и инвалидацией credential.

## 5. Инварианты и контракты

- **Framework владеет штатной acquire-петлёй, revoke-fence и terminal ownership, но custom topology — доверенная граница.** Открытый `Topology<R>` намеренно НЕ возвращает `ResourceGuard<R>`. Idle entries он видит только через read-only `StoreView` (размер, ёмкость, порядок, revoke epoch и `read_idle` для чтения на месте) — без checkout, return, eviction, drain и fence, поэтому забрать idle entry из учёта фреймворка он не может. Для долгоживущих roots — borrowed, non-cloneable `RetainedStore` и opaque `RetainedId`; здесь type system по-прежнему не запрещает trusted plugin скрыть alias retained lease. `TaskLoss`/abandonment accounting видит только work, принятый framework-owned cleanup path, и не может наблюдать такую потерю внутри plugin-кода. Built-in topology соблюдают контракт; custom topology обязана не обходить его.
- **Лимит принадлежит row identity, а не объекту строки.** Замена с той же identity наследует `LeaseBudget`: лизы вытесненной строки продолжают считаться, units преемника ждут их освобождения, а units, ещё ожидающие на вытесненной строке, получают повторяемый `Backpressure`, когда подходит их очередь.
- **У `single_instance`-топологии открыт не более чем один инстанс.** Право на него (`InstanceClaim`) берётся до `create_entry`, переходит вместе с entry между acquire, лизой, idle store и задачей закрытия и освобождается после завершения `destroy`. Оно одно на row identity и наследуется при замене; следующий create ждёт его в пределах дедлайна acquire, warmup и refill не ждут и пропускают ход. Ожидание прерывается, когда строка закрыта или credential отозван. Удалённая и заново зарегистрированная строка начинает с нового права.
- **Инстанс со старым секретом не выдаётся.** Каждая встроенная топология, которая переиспользует инстанс, помнит, с какой эпохой credential-слотов он работает, и сверяет её перед выдачей. Отставший получает `on_credential_refresh`; ответ `Replace` или ошибка означает замену. Правило действует при checkout, поэтому не зависит от доставки события. Уже выданная лиза обновлением не прерывается, её закрывает только отзыв.
- **Чужой отказ не тратит чужое время.** Строки и инстансы одной строки закрываются параллельно в фиксированных пределах; проверка при checkout ограничена пятью секундами; acquire, потративший пять секунд на отвергнутые idle-инстансы, следующий не пробует, а создаёт новый, поэтому на проверках теряется не больше десяти секунд. Обновление credentials у отставшего idle-инстанса (`on_credential_refresh`) идёт отдельно, с пределом 30 секунд на слот.
- **Reload адресует ровно одну строку.** `reload_config` и `get_row` берут строку точного scope и не поднимаются к родительскому.
- **Release best-effort on crash (L2-§11.4).** Drop гварда никогда не паникует и не блокирует; недослитое уходит в `ReleaseQueue` (`src/release_queue/mod.rs`).
- **Attributable lifecycle (L2-§13.3).** Каждая операция несёт `ResourceContext`/scope; `ResourceEvent` + `ResourceOpsMetrics` дают трассируемость по умолчанию.
- **Resolved-binding isolation by construction.** `SlotIdentity::Structural` входит в dedup-ключ (`src/dedup.rs`, `src/registry.rs`), поэтому разные наборы resolved credential bindings не alias один runtime. Равные bindings и `Unbound` не доказывают равную tenant authority: решение о допустимом cross-tenant sharing принимает host/core admission policy, а не этот технический ключ.
- **Revoke без TOCTOU.** Двухфазный taint→drain (`src/manager/mod.rs`) гарантирует, что после revoke ни один уже выданный гвард не продолжит работать на отозванном credential.
- **Generation-stamped слоты.** `SlotCell<S>` lock-free и штампует поколение; master ресурса и credential-слот имеют разное владение.
- **Teardown-контракт (ADR-0093).** `destroy(Instance, TeardownCx)` — единственный consuming terminal hook; flush/stop/join принадлежат ему. Ошибка не возвращает instance и не запускает retry. Default — только синхронный Drop. Future может быть отброшена на любом await: owned tasks/handles требуют drop fallback. Deadline через `TeardownCx`/`TeardownReason` (`src/resource.rs`) независимо захвачен framework; изменение public fields его не продлевает. Cooperative timeout не прерывает blocking poll/Drop и не обещает cleanup после crash.

## 6. Известные напряжения / долг (честно)

**Batch D (2026-07-02) закрыл пункты 1-8 ниже** — README/docs/AGENTS.md/Cargo.toml
прогнаны против кода, `docs/{README,pooling,recovery}.md` переписаны prose-only,
`docs/adapters.md` удалён (см. `docs/README.md`'s "Documentation" table).
Формулировки оставлены как исторический след audit'а, не как открытый долг:

1. ~~**Устаревшее имя в миграционном рецепте.**~~ **Fixed.** README.md
   migration step 5 now says `#[derive(Resource)]` + `impl Provider`.
2. ~~**Несуществующий публичный тип в доках.**~~ **Fixed.** README.md names
   the public read-only `ManagedResourceView`; the operational
   `ManagedHandle` remains crate-private.
3. ~~**Примеры не компилируются.**~~ **Fixed.** The Telegram example and
   migration step 6 no longer show phantom `resilience`/`acquire` fields;
   `RegistrationSpec` literals match `src/manager/options.rs`.
4. ~~**Недосчёт топологий в doc-комменте.**~~ Already accurate — `src/lib.rs`
   states three topologies (Pooled/Resident/Bounded); this item was stale by
   the time Batch D landed.
5. ~~**Устаревшее «fan-out lands in a follow-up».**~~ **Fixed.** README.md
   now states the fan-out landed in this crate and links
   `docs/credential-rotation.md`.
6. ~~**Мёртвая тестовая команда.**~~ **Fixed.** AGENTS.md no longer mentions
   `--features test-util`; it points at `--features rotation` and the real
   rotation test files.
7. ~~**Дублирующий комментарий.**~~ **Fixed.** Cargo.toml's dev-dependency
   comment collapsed to one, pointing at the current
   `tests/resident_rotation_race.rs` / `tests/credential_slot_epoch_fold.rs`
   (not the long-deleted `tests/rotation.rs`).
8. ~~**README отстаёт от кода.**~~ **Fixed.** `last-reviewed` bumped to
   2026-07-02; "Public API (v4)" cross-checked against the current
   `Provider`/`RegistrationSpec`/topology shape.

**Batch E (2026-07-09)** — повторный прогон доков против кода: `Provider`-скетч
в README приведён к реальной сигнатуре (супертрейты `HasCredentialSlots + … +
Sized`, `destroy(…, cx: TeardownCx)`, дефолты у `check`/`destroy`);
`docs/events.md` дополнен пропущенным `MaintenanceEvicted` (счётчики 14→16);
в `src/lib.rs` убраны битые относительные ссылки `](../docs/*.md)` — rustdoc
резолвил их в `target/doc/docs/*`.

**Номера строк (`file.rs:NNN`) вычищены из §2 намеренно.** 22 из 29 указывали
мимо цели (часть — в пустые строки). Путь к файлу + имя символа в той же ячейке
не дрейфуют; номер строки дрейфует на каждом коммите. Не возвращать.

## 7. Роль в пост-0092 credential/resource модели

После ADR-0092 граница такова: `nebula-credential` — единый крейт (контракт + рантайм resolver/refresh/rotation-state + фасад `CredentialService` + builtin-типы); `nebula-crypto` — Cipher/Kdf; `nebula-engine` — только accessor-мост `EngineCredentialAccessor` (credential-модуль с `default_in_memory_coordinator` удалён: единственный management-writer — `CredentialController`); `nebula-storage` — durable-stores + decorators + `KeyProvider` + `RefreshClaimRepo`. **`nebula-resource` в этой модели владеет per-slot ротационным FAN-OUT** (`credential_fanout/`, перенесён из engine шагом 5 ADR-0092) **плюс `SlotCell` + `Manager` + topology.**

Швы (seam), которыми крейт стыкуется с credential-стеком:

- **Consumer-binding seam.** Resource объявляет `#[credential(key=…)]` слот-поля; framework заполняет их типизированными `CredentialGuard<Scheme>` через `&self` до вызова `create`; derive `Resource` эмитит `<field>_slot()` accessor и `HasCredentialSlots`. Слоты (`slot_bindings`) отделены от параметров; значения персистятся как values-only, схема приходит из зарегистрированных типов через `HasSchema` → `nebula-metadata` → API-каталог.
- **Rotation seam.** `nebula-credential` решает refresh/rotation-state; `nebula-resource` подписывается на событие и через `ResourceFanoutDriver`/`ResourceFanoutIndex` доставляет его до конкретных слотов живых инстансов, вызывая `Provider::on_credential_refresh(&self, slot, runtime)`. Маршрутизация по `policy(&State)` и owner-изоляция (`CredentialSelector`) — обязанность credential-крейта; resource доверяет уже-маршрутизированному событию.
- **Revoke seam.** `on_credential_revoke` + двухфазный taint→drain — точка, где отзыв credential инвалидирует ресурсные инстансы без TOCTOU.

**Что меняется:** fan-out окончательно переехал сюда из engine (engine оставляет только мосты); teardown-контракт и bind-inversion уже приняты. **Что остаётся:** `Provider`/`Topology<R>`/`Manager`/`SlotCell` — стабильный костяк; resource НЕ перетягивает к себе ни refresh-транспорт (узкий типизированный `RefreshTransport` — в credential), ни policy-маршрутизацию, ни key-storage.

## 8. Forward design / открытые вопросы

The worker starts resolver-backed credential reconciliation before command consumption
and supervises its task. Optional event buses accelerate durable scans; their closure
does not stop a resolver-backed driver. Shutdown joins the driver and its child work
before manager teardown. The first-party worker refuses a credential resolver without
both availability-observer forms, so its admission path cannot silently become interim.
This completes deployment wiring, not a catalog of first-party resource integrations:
three kinds ship, `http.api` of `nebula-plugin-http`, `ai.model` of `nebula-plugin-ai` and
`postgres.database` of `nebula-plugin-postgres`.

- **Сохранённые строки ресурсов активируются (2026-09-23).** Движок регистрирует строки, которые
  называет манифест выполнения, через `ResourceActivatorRegistry::register` с `RegisterRequest::row_id`;
  `SlotIdentity::from_row_bindings` включает id строки в ключ реестра, так что две строки одного вида
  в одном scope не заменяют друг друга. Путь без `rotation`: reverse index по-прежнему не наполняется.
- **Stored activation and credential reconciliation.** `StoredResourceActivator` resolves a stored row's credential slots and calls `register_and_bind` while a resolver-backed driver is live. Bindings are staged before publication and removed when the row retires. Durable credential projection drives reconciliation; optional events only wake it. New material goes into the running row in place, whether the fan-out or an activation resolved it: handles and leases stay, and an instance behind the live credential is brought up to date or replaced at checkout. A host without that driver opts out of the rotation index. The worker supplies the plugin factory allowlist, with `http.api` of `nebula-plugin-http` and `postgres.database` of `nebula-plugin-postgres`; this is generic integration support, not a shipped catalog of resource providers.
- **Чего не хватает для назначения из §1.** С workspace поставляются два вида, `http.api` и `postgres.database`; другой добавляет только плагин, который прилинкован к бинарникам. У активированных строк нет `RecoveryGate`. `reload_config` не вызывается из production-кода: изменённая строка перерегистрируется целиком. Статус строки описывает её фазу, а не доступность бэкенда.
- **Несинхронизированные breaking-коммиты.** На ветке `dreamy-kare-8698d4` лежат ещё 4 breaking-коммита redesign API, не влитые в этот worktree; их надо re-derive против пост-0093 состояния перед мержем (риск дрейфа `RegistrationSpec`/topology API).
- ~~**Долг по докам — это риск онбординга, а не косметика.**~~ **Closed by Batch D (2026-07-02)** — see §6 above.
- **Phase-5 target design, implementation pending** —
  [контракт](../../schema/docs/PHASE5_PROPERTY.md) сохраняет явный `Component::Config` как
  канонический data-тип с value-only `#[property(...)]`; отдельный `#[slot(credential, ...)]`
  описывает зависимости на resource вне `HasSchema` и persisted config values.
  Handwritten `impl Component` + `impl Provider`, `create(&self, config, ...)`, `Instance`, topology и
  `ResourceConfig: Clone` сохраняются; текущие `#[credential]` поля — implementation baseline.
  Общий `Metadata` без ключа и схемы и factory-only привязка ключа и схемы следуют
  [общему metadata-контракту](../../../docs/INTEGRATION_MODEL.md#shared-metadata-authoring-current-foundation-target-parity).
- ~~**Гигиена feature/тест-команд.**~~ **Closed by Batch D (2026-07-02)** — see §6, items 6-7 above.
