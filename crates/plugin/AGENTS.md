# nebula-plugin — Agent orientation
> Local guide for `crates/plugin/`. Read [root AGENTS.md](../../AGENTS.md) first;
> this guide adds crate-specific rules. Design and status: [README.md](README.md).

**Purpose:** In-process plugin registration and immutable compilation — `Plugin`, `ResolvedPlugin`, mutable/frozen registries, and the pure Graph-v1 compiler. The engine owns runtime admission and dispatch.
**Layer:** Business — depends only downward (root AGENTS.md -> Layered Dependency Map).

## Commands

- Derive macro lives in the sibling crate `crates/plugin/macros/` (`nebula-plugin-macros`) — re-exported as `#[derive(Plugin)]`.

## Key files

- `src/lib.rs` — crate facade + public re-exports; module map.
- `src/plugin.rs` — the `Plugin` base trait (`actions()`/`credentials()`/`resources()`/`on_load`/`on_unload`).
- `src/resolved_plugin.rs` — `ResolvedPlugin`: eager component caches; enforces `{plugin.key()}.` namespace invariant (built-in credential types aside, by concrete type) + within-plugin dup rejection at construction (ADR-0027).
- `src/registry.rs` — `PluginRegistry`: `PluginKey → Arc<ResolvedPlugin>`; `all_*` / `resolve_*` accessors.
- `src/flavor.rs` — default-public canonical `PluginSet` and `WorkerFlavorRevision` derivation.
- `src/flavor_context.rs` — canonically ordered execution-facing view of a frozen registry.
- `src/manifest.rs` — re-export of `nebula-metadata::PluginManifest`, not a second manifest definition.
- `src/compiler.rs`, `src/compiler_validation.rs`, `src/plan.rs` — pure Graph-v1 compilation and checked recorded plans; `src/compatibility.rs` checks a plan against the exact frozen registry; `src/succession.rs` decides whether a plan may take the place of the one that another build activated.
- `src/node_upgrade.rs` — moves a node to the version line of its action that the registry has. It writes only into the node of a stored document (`NodeUpgrade::write_to`) and notes versions there (`write_form_versions`, `NodeActionVersions::note_in`). Nothing about upgrades goes into a recorded plan or its hash.
- `src/plugin_toml.rs` — existing marker parser; parsing is not signing, authentication, or process-isolation support.

## Conventions & never-do

- `impl Plugin` is the single runtime source of truth for what's registered. Do NOT duplicate `fn actions()`/`fn credentials()`/`fn resources()` in `plugin.toml` (spec theater).
- `PluginManifest` does NOT compose `BaseDefinition<K>` — a plugin is a container, not a schematized leaf.
- Registries are in-memory; persistence belongs behind storage ports. The existing `plugin.toml` parser must not grow a second runtime component list or imply signature enforcement. Process/WASM isolation is a non-goal (ADR-0091, canon §12.6).
- Compilation performs no persistence, tenant authorization, or binding resolution. First-party activation and exact execution consume frozen plans, but compiler success alone does not grant runtime admission.
- `PluginSetId` is an independent pin for the normalized registered surface
  (plugin/component/dependency keys and logical semver). The ID alone is not proof of schemas,
  runtime behavior, artifact authenticity, authorization, or a complete frozen registry.
  Artifact digest and runtime contract version are trusted composition-root inputs.
- Flavor fingerprint domains are persisted protocol versions: never change v1 field order, structural semver tags, normalization, or framing in place. Introduce a new domain version and golden vectors.
- Recorded plan hash domains use `nebula_schema::canonical_json_v1(&raw_json)`, not the authored tree's serde or canonical encoding. Keep existing v1/v2 plan identity goldens unchanged.
- Compiler epochs are closed: current 8/hash3 is the first whose nodes record `NodeParameters` (`data` and `sources`) and whose manifest names workflow format 3; older epochs record tagged parameters and format 2 (`PlanEpoch::records_value_sources`). 7/hash3 requires schema envelope v3 with schema policy v2 and is the first epoch whose action kind grammar includes `Agent` (an ungated agent only). 6/hash3 is the first whose effect grammar includes `Journaled`; 6/hash3 and 5/hash3 records stay checked plans with the same schema rules but reject an `Agent` kind as non-canonical, and 5/hash3 also rejects a `Journaled` effect. Every new grammar variant takes a new epoch; never relabel a record into an epoch whose grammar it does not match. Readers decode `RecordedPlanEpochV1` and `check` it before the body so an unknown epoch is refused before its grammar is decoded. Historical 1/hash1, 3/hash2 and 4/hash2 or hash3 records remain readable evidence, not current checked plans. Their markerless Record/Any/Union envelopes stay v1 and Scalar envelopes stay v2. Never upgrade historical bytes, relabel a legacy empty Record as unit/null, or derive old epoch guards from the latest schema writer constant.
- `takes_flow_payload` is the one rule for the payload of a flow edge, shared by the compiler and the recorded-plan check: only a node without parameters must fit the previous output, because the engine makes that output its whole input (`resolver.rs` in `nebula-engine`). It takes no epoch, since it describes the engine and not the grammar of a record. Change it together with the engine and with `validate_workflow_with_resolver_mode` in `nebula-workflow`. A build from before the rule refuses a plan that needs it as `connections.schema`.
- `has_main_port` is the one rule for the source port of an edge, shared by the compiler and the recorded-plan check. It names the ports of a dynamic output from a literal list only. The engine routes by the port an action returns (`evaluate_edge`), so an edge from a port that never fires would skip its target without a word: refuse a port nobody can name yet. Labels are read after `ValidSchema::prepare_data`, as the action gets them. Only the compiler refuses an edge from `error` when the source also has a main port with this name: plans recorded before that rule must stay readable.
- A node root rule that waits for a value of a source is left to the engine, like a pending property check: the engine validates the complete input before the action runs, and an open obligation fails the node. A rule over the whole object is refused next to a source, and so is every root rule without parameters, because the check here never sees the value they stand for. A rule may ask whether a secret is there, never what it says. Do not admit an input by dropping the engine's check; presentation visibility does not create a contextual input requirement.
- Recorded data becomes `AuthoredValue` through `from_data`; only a recorded source becomes a program. `RecordedNodeV1::node_parameters` gives both grammars as `NodeParameters`, and readers use nothing else. Pass owned trees to schema validation, and propagate fallible metadata/schema construction before freezing a registry.
- Cross-plugin type references need a Cargo dependency; the runtime load/version edge also needs a `PluginManifest` dependency. Freeze validates the manifest graph. Neither dependency source substitutes for the other.

## Change checks

| Change | Relevant evidence |
|--------|-------------------|
| Registry snapshots and dependencies | [resolved_plugin](tests/resolved_plugin.rs), [frozen_registry](tests/frozen_registry.rs). |
| Compilation and persisted identities | [graph_plan](tests/graph_plan.rs), [plan_succession](tests/plan_succession.rs), [node_upgrade](tests/node_upgrade.rs), [effect_contract](tests/effect_contract.rs), [worker_flavor_record](tests/worker_flavor_record.rs). |
| Derive or marker parsing | [derive_plugin](tests/derive_plugin.rs), SDK [derive_external_contract](../sdk/tests/derive_external_contract.rs), or [plugin_toml_parse](tests/plugin_toml_parse.rs), according to the changed surface. |

## See also

- `README.md` — full design · canon §3.5/§7.1/§13.1 · ADR-0018, ADR-0027 (in the ADR history) · [docs/INTEGRATION_MODEL.md](../../docs/INTEGRATION_MODEL.md) §7.
