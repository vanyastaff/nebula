# Changelog

All notable changes to `nebula-schema` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added: Checks Before a Run

- `ValidSchema::validate` checks a rule over the paths of an object even when one
  of its values is an expression, and leaves it pending only while the expression
  can change the answer. Before, one expression anywhere left every rule of the
  object pending, so a missing value was reported only after the expression had
  run. Such a check is now `PendingValidation::Rule` with
  `DeferredReason::PredicateContext`; a rule over the whole object is still
  `PendingValidation::Value`.
- `ValidSchema::first_undeclared_path_outside_open_objects` is
  `first_undeclared_path` for data whose object properties without declared
  fields take any key.
- `ValidSchema::prepare_data` returns data as its consumer gets it, without
  validating it.

### Added: Forms

- `ValidSchema::form()` returns a `FormSchema`: ordered fields with labels,
  groups, widgets, defaults, checkable constraints, and conditions a client can
  evaluate. It is versioned by `FORM_SCHEMA_VERSION`, independently of
  `SCHEMA_WIRE_VERSION`. See `docs/FORM_SCHEMA.md`.
- `#[property(display(visible_when(C)))]` and
  `#[property(input(required_when(C)))]` on `Option<T>` fields.
- `Property::label`, `description`, `placeholder` and `group` accessors.
- `NoticeField::severity` builder; the severity could only be set by assignment.
- `FormSchema::literal_only()` for owners that never evaluate expressions.

### Added: Enum Fields

- `#[derive(Schema)]` turns a struct field whose type is a payload-carrying enum
  into a mode field, also inside `Option` and `Vec`. The enum must be tagged with
  `#[serde(tag = "mode", content = "value")]`, the shape a mode submits; another
  tagging fails with `derive.unsupported_nested_tagging`. Before, every such
  field failed with `derive.unsupported_nested_root`.

### Added: Options from a Source

- `#[property(options(source = S, depends_on(field, ..)))]` on string and integer
  fields, and on `Option` and `Vec` of one. `S` implements the new `OptionSource`;
  the derive registers it in the new `HasSchema::register_loaders`, and
  `loaders_of::<T>()` collects the loaders of a type.
- `ValidSchema::load_field_options` answers a form's `SourceRequest`. The
  loader receives only the declared dependencies of the field.
- `ValidSchema::check_loaders` reports `loader.not_registered` and the new
  `loader.duplicate_key`.
- `SelectField::value_type` declares the type of a value outside the options. The
  schema checks it, `form()` carries it, and the derive sets it for a field with
  `options(..)`.
- `explain_assignable` compares the values of two selects when the consumer
  declares a `value_type`.
- Schema construction reports `secret.loader_dependency` for a dependency on a
  secret, and `schema.condition.list_item` for one inside a list row.

### Added: Records Described at Run Time

- `#[property(fields(source = S, depends_on(field, ..)))]` on a map with string
  keys declares a `dynamic` field, a record whose fields the new `FieldSource`
  returns as `SourceField`s. `Property::dynamic(key).source::<S>()` does the same
  in a schema built by hand.
- `ValidSchema::load_record_fields` answers a form's `SourceRequest` with
  `FormField`s.
- `serde_json::Map<String, Value>` can be a field of a derived schema.

### Added: Rules

- `#[property(validate(max_bytes = ..))]`, `StringField::max_bytes` and
  `Rule::max_bytes` limit a text in bytes of UTF-8. The form gets
  `constraints.max_bytes` and the JSON Schema `x-nebula-max-bytes`.
- `#[property(validate(each(..)))]` sets rules for each item of a list.
- `#[property(validate(format = ..))]` and `StringField::format` require one
  strict spelling: `date`, `time`, `date_time`, `duration`, `decimal`, `int64` or
  `uuid`. The form gets `constraints.format` and the matching input, the JSON
  Schema `format`, with a `pattern` where generic validators need one.
- `chrono::NaiveDate`, `NaiveTime`, `DateTime<Utc>` and `DateTime<FixedOffset>`
  can be members of a derived schema, also inside `Option` and `Vec`, and bring
  their format. More generally, a member may be of any type whose own schema is a
  text; before, it failed with `derive.unsupported_nested_root`.
- Schema construction reports two mistakes that built before: a condition that
  compares a field with a value the field never holds (`rule.impossible_value`),
  and two options of a select with one value (`option.duplicate`).

### Added: Key-Value Lists

- `#[property(display(widget = key_value))]` on a `Vec` selects
  `ListWidget::KeyValue`. The item must have two fields, the key and the value;
  schema construction reports `widget.key_value_item` otherwise.
- `#[property(validate(unique_by(key)))]` adds `Rule::unique_by`, and the form
  shows it as `constraints.unique_by`. A key that the item does not declare, or
  any key of an item that is text, a number, a boolean, code or a file, is a
  `dangling_reference`.

### Added: Files

- `File` is the value of a `file` field: a name, a content type, and up to
  `MAX_INLINE_FILE_BYTES` (512 KiB) of content or an `http(s)` URL. On the wire it
  is `{"$type": "file", "name": .., "mime_type": .., "size": .., "data": <base64>}`,
  or the same with `url` in place of `size` and `data`. A plain URL string is read
  as a file too.
- `#[derive(Schema)]` turns a `File` member into a `file` field, also inside
  `Option` and `Vec` and as the payload of an enum variant. As the whole input or
  output, `File` has an open root.
- Text is `Assignability::Unknown` for a `file` field, because it may be a link.
- `#[property(validate(file(accept = .., max_size = ..)))]` sets the limits of a
  `File` member, or of each file in a list.

### Changed: File Fields

- A `file` field refuses a string that is not an `http(s)` URL, such as a path,
  with `type_mismatch` and the reason. Before, it took any string and nothing read
  it. A list of files reports each wrong item at its own path.
- The JSON Schema export describes the file object instead of a string, and
  states the type that a rule on the field needs: a pattern refuses the object
  form in the export too, as it does on the server.

- `accept` and `max_size` were hints; the server now checks them. A file is refused
  with `file.max_size`, `file.type`, or `file.content` when it does not begin like
  the common format that its name or type states. A link is refused only for the
  type that it states.
- An `accept` list is written as in an HTML file input, and a malformed one fails
  construction with `file.invalid_accept`.

### Removed: Computed Fields

- `Property::computed`, `ComputedField`, `ComputedReturn` and the `computed` field
  kind. Nothing used them and the declared return type was never checked. Any
  field with `.expression_mode(ExpressionMode::Required)` takes only an
  expression, and its value is checked. A stored `computed` field is read as
  `Property::Unknown`.

### Added: JSON Fields

- `Property::json` declares a field that takes any JSON value, and `form()`
  describes it as `{"type": "json"}`. `#[derive(Schema)]` uses it for
  `serde_json::Value`; it used `Property::dynamic`, which is meant for fields that
  a loader describes.
- A producer of any shape is assignable to a `json` consumer. For `dynamic` this
  stays unknown.
- `SCHEMA_WIRE_VERSION` is 3: a definition can now hold the `json` kind and the
  `value_type` of a select, and an export can name the `json` kind.

### Changed: Records with a Loader

- A `DynamicField` with a loader accepts only an object, and any value inside it
  may be an expression. Without a loader it still accepts any JSON value.
- Record loaders return `LoaderResult<SourceField>`. They returned
  `LoaderResult<Value>`, which said nothing about how to enter a value.

### Changed: Selects with a Loader

- A `SelectField` with a loader accepts values outside its declared options.
  Before, the options that the loader returned were rejected too, because
  validation knew only the declared ones.
- The loader dependencies of an embedded record move with it, as its conditions
  do.
- `next_cursor` counts towards `MAX_LOADER_PAGE_BYTES`.

### Fixed: Secret Values in the JSON Schema Export

- `ValidSchema::json_schema()` no longer writes the `one_of` values of a property
  that is a secret or contains one. Validation still applies the rule.

### Fixed: Conditions of Embedded Records

- A record embedded by `#[derive(Schema)]` in another record or in a union
  payload keeps its conditions pointed at its own fields. Before, they were read
  from the outer root: schema construction failed, or, when the outer record had
  a field with the same key, the wrong field decided. A record with conditions
  used as a `Vec<T>` item is now refused with `schema.condition.list_item`.

### Breaking Changes: Derive Serde Projection

- `#[derive(Schema)]` also emits `PropertyType` and projects the type's serde
  attributes into the directional definition graph. A serde option without a
  checked projection is a compile error naming the option; use a reviewed
  `PropertyType`/codec adapter instead of silencing it.
- Bare `#[serde(default)]` (field or container) is refused: optional presence
  is not a codec witness. Migration: drop it on `Option<T>` fields (serde
  already decodes a missing `Option` as `None`); otherwise pair a literal schema
  default with a named serde default, for example
  `#[property(input(default = []))]` plus `#[serde(default = "Vec::new")]`, or
  `#[field(default = "")]` plus `#[serde(default = "String::new")]`. The
  derived inbound definition calls that provider and refuses the graph with
  `schema.codec.default_mismatch` unless it yields the literal default.
- A struct variant's own `#[serde(rename_all = ..)]` (including its
  `serialize`/`deserialize` form) renames that variant's payload fields in the
  graph, as serde does; the container rule still renames variants only.
- `skip_serializing_if` accepts only `Option::is_none` on an actual `Option<T>`.
  Internally tagged enums (`tag` without `content`) and serde attributes on
  newtype payloads need a reviewed codec adapter.
- `#[schema_type(input | output | both)]` owns the serde derives and codec
  fidelity declarations; structural `PropertyType` alone grants neither codec
  provenance nor execution admission. Types read through `HasSchema` stay on
  `#[derive(Schema)]` until their consumers read directional contracts,
  because `ValidSchema::from_graph` refuses optional, defaulted and closed
  records.
- `validate(min_items)` is not part of the authoring grammar; use
  `#[property(validate(items(min = n, max = n)))]`.

### Added: Directional Schema Contracts

- `InputContract` and `OutputContract` bind an admitted definition graph to one
  direction. `InputContract::for_type::<T: InputCodec>()` /
  `OutputContract::for_type::<T: OutputCodec>()` admit a type-owned codec;
  `from_graph` admits an `AdmittedSchemaGraph`. Input contracts prepare
  (`validate`, `validate_symbolic`, `validate_data`), resolve and decode
  (`into_typed`) through custody-checked proofs; `OutputContract::validate_data`
  checks literal outbound data without repairing it.
- `RecordedSchemaContract` is durable directional evidence (`record()` on either
  contract). Deserializing it grants no authority: `readmit_input` and
  `readmit_output` re-admit it under the current epoch and reject the wrong
  polarity or any altered commitment.
- `explain_graph_assignable(producer, consumer)` and
  `explain_graph_successor(successor, previous)` compare admitted graphs and
  return `Yes`, `No` or `Unknown`, like the legacy schema relations.
- `ValidSchema::to_admitted_graph` bridges a legacy schema to the graph layer,
  refusing declarations the graph cannot express exactly.
- `ValidSchema::ensure_public_output_domain` and
  `AdmittedSchemaGraph::ensure_public_output_domain` refuse protected output
  declarations, including optional and inactive branches, before an action
  runs.
- `ValidSchema::validate_output_data` validates literal output against an
  admitted outbound schema, skipping aliases, transforms, defaults and
  expression-required enforcement. It returns `ValidatedOutput`, an output-only
  proof with no typed decode that cannot stand in for `ResolvedValues`.
- New diagnostics: `SchemaIncompat::GraphConstraintMismatch { code }` for a
  graph constraint that excludes producer values, and
  `UnknownReason::UnprovenGraphConstraint { code }` for a constraint that
  needs runtime evidence or exhausted the comparison budget. Both carry a
  stable, payload-free category only.
- Graph null semantics follow serde: the outermost occurrence that admits null
  decides it, so `Option<Newtype>` accepts and emits `null` and admits a
  `default = null` although the newtype's wrapped occurrence rejects null.
  Every other alias constraint still intersects.
- Graph input preparation charges materialized defaults, and resolution
  charges every expression result, against one overall value budget before
  the data is allocated (`value.limit_exceeded`). Unique graph arrays are
  checked in expected linear time.

### Breaking Changes: Property Admission

- Fresh schemas carry `policy_version: 2`. Hidden properties remain subject to
  requiredness and value validation. Missing policy markers retain historical
  v1 bytes as evidence, but no longer authorize new input or catalog admission.
  Recreate definitions through their owning typed factory; do not edit stored
  version markers to promote historical records.
- `#[property(display(...), input(...), validate(...))]` lowers to checked
  schema declarations. Conflicting or repeated settings, malformed flags,
  inapplicable rules and ignored secret annotations fail compilation.
- Numeric property and list-item schemas retain their Rust primitive bounds,
  including exact `u64::MAX` and finite `f32` bounds. List properties support
  `validate(items(min = 1, max = 8), unique)` through existing list constraints.
- Phase-indexed `ValueTree<E>` no longer implements `HasSchema`. Use a concrete
  associated DTO with `#[derive(Schema)]`; choose `serde_json::Value` only for an
  intentionally opaque JSON contract.
- `$root.foo` rule references fail with `reference.legacy_root` and the JSON
  Pointer rewrite `/foo`.
- Unknown property kinds remain readable for lossless evidence and conservative
  compatibility analysis. New value admission returns
  `schema.unsupported_property_kind`; JSON Schema export returns
  `JsonSchemaExportError::UnsupportedPropertyKind` instead of an unconstrained
  schema, even for absent properties and inactive variants. Catalog admission
  rejects those definitions too; loader and predicate snapshots refuse unknown
  protection policies before exposing values.
- JSON Schema extension snapshots now cover payload shapes. File `accept` and
  `max_size` extensions are documented as hints: the current opaque-reference
  field does not verify file contents or storage admission.

### Breaking Changes: Data Foundation

- **Root shapes are explicit.** `RootShape` is the sole structural contract;
  scalar roots have checked type/range descriptors rather than synthetic fields
  or `Any` fallbacks. `schema_of::<()>()` and unit-struct derives now describe
  JSON `null`; `ValidSchema::empty()` continues to describe an empty object.
  Primitive schemas retain their known types and bounds. Existing serialized
  empty records are not reinterpreted as unit schemas.
- **Assignability retains uncertainty.** `explain_assignable(&OutputSchema,
  &InputSchema)` and `OutputSchema::explain_successor_of` return `Yes`, `No`, or
  `Unknown`. The binary `is_assignable_schema` and
  `is_compatible_successor_of` APIs are removed. Only `Yes` is a static proof;
  accepting `Unknown` must be an explicit consumer policy. Empty records are
  not universal consumers, and unknown producers do not prove concrete types.
- **One phase-indexed value tree.** `ValueTree<E>` replaces `FieldValue` and
  `FieldValues`, without compatibility aliases. `AuthoredValue` contains
  `Expression`, `CompiledValue` contains retained `CompiledProgram`s, and
  `ResolvedValue` uses `Infallible` to make expressions uninhabited. `Literal`
  contains checked `ScalarValue`, never a JSON object or array; mode envelopes
  are ordinary `Object` nodes with `mode` and optional `value` properties.
- **Data keys and paths are separate from schema identifiers.** Object keys
  are arbitrary strings. `get` is exact-key lookup, `get_path` uses RFC6901
  `ValuePath`, and `insert` returns a checked result. `FieldKey` and `FieldPath`
  remain declaration identifiers. Data diagnostics and pending obligations now
  use JSON Pointers, including empty keys and escaped slash/tilde segments.
- **Literal ingestion and authoring are distinct.** `from_data` never interprets
  templates or `$expr` objects. `from_template_json` explicitly enables authoring
  shorthand using AUTO compilation. Evaluator output is always literal data and
  is never reparsed. `Expression::template(source)` explicitly selects always-string
  interpolation; `Expression::with_syntax(source, ProgramSyntax)` selects AUTO,
  raw EXPRESSION, or TEMPLATE. `syntax()` preserves intent in retained programs.
- **Authored serde is wire v2.** The exact `{version, data, expressions}` envelope
  keeps `{path, syntax, source}` entries in a separate RFC6901 table targeting null
  placeholders, for example `{"path":"/message","syntax":"template","source":"{{ 7 }}"}`.
  Syntax is required (`auto`, `expression`, or `template`), without a default.
  Strict decoding rejects duplicate/unknown fields and data keys,
  unsupported versions, invalid/overlapping slots, and excess depth. Only authored
  values deserialize; serialization rejects explicit secrets in every phase.
  Redacted JSON views and schema output projections are not this wire format.
- **Canonical identities remain separately versioned.** Tree canonical bytes
  use version 2; expression equality, content IDs, and keyed commitments include
  authored syntax and exact source. `canonical_json_v1` preserves the existing raw-JSON v1 bytes for
  durable identities; it does not redact or interpret data. Historical schema
  encodings remain version 1; new scalar descriptors require explicit support
  in persisted plan envelopes. No durable v1 identity migration is implied.
- **Validation consumes and prepares authored input.**
  `ValidSchema::validate(AuthoredValue)` folds every read alias, applies transforms
  once, promotes declared string secrets before returning, and retains admitted
  compiled programs. `ValidValues` is bound to its schema snapshot and carries
  explicit `PendingValidation` obligations, not a complete runtime proof.
- **Resolution consumes proof and checks full runtime policy.**
  `ExpressionContext::evaluate` accepts `&CompiledProgram`, replacing
  `ExpressionAst`. Newly evaluated subtrees are prepared once without reapplying
  transforms to literal siblings. `resolve_data` completes data-only input with
  no engine, rejects programs, and still checks full rules and conditional policies.
- **Typed extraction has an explicit secret boundary.** `into_typed<T>` refuses
  secret-bearing values. `into_typed_exposing_secrets<T>` explicitly transfers
  plaintext to a trusted target while preserving union wire tagging, without an
  intermediate plaintext `serde_json::Value::String`; sensitive projection applies
  aliases and nested field/mode schemas recursively, and target decode failures retain
  only a redacted cause. Derived `#[field(secret)]` leaves must explicitly implement
  `SecretInput: DeserializeOwned + ZeroizeOnDrop`, including the inner leaf of
  `Option<T>`; bare `String` and unmarked wrappers fail to compile. Predicate and
  schema-bound loader contexts scrub nested secrets, alias inputs, unknown mode
  payloads, and expression sources; predicate arrays retain leaf opacity.
- **Schema discovery is fallible.** `HasSchema::schema` and `schema_of::<T>()`
  return `Result<ValidSchema, ValidationReport>`. Derived implementations cache
  success or construction failure instead of panicking on an invalid schema.
- **Regex transformers are checked configuration.** Use
  `Transformer::regex(pattern, group) -> Result<Transformer, ValidationError>` or
  `RegexCapture::new`; `Regex(RegexCapture)` replaces the public string/cache
  fields. Construction and serde reject invalid patterns and capture indices,
  with `transformer.invalid_pattern` and `transformer.invalid_capture_group`.
  String-only application, valid unmatched-input behavior, and serialized
  transformer metadata are preserved; invalid-pattern no-op warnings are removed.
- **Diagnostics retain private typed causes.** `ValidationError` has a boxed
  payload exposed through `code`, `path`, `severity`, `params`, and `message`
  getters. Expression, regex, and typed-decoding diagnostics redact payloads
  through the public source chain rather than exposing upstream error text.
- **Rules never validate a redaction marker as secret data.** Built-in value
  checks use a private zeroizing projection; predicates continue to receive
  scrubbed context. Protected composite errors retain codes and data paths but
  redact messages, params, and source chains. Secret uniqueness uses an
  ephemeral keyed index rather than pairwise comparisons.

### Historical Entries

The entries below describe earlier changes and their then-current APIs and
results. The data-foundation contract above supersedes earlier API guidance.

The 2026-04-28 quality-fixes pass (`refactor(schema)!:` + Phase 2-4 commits)
covers the full set of issues raised in the nebula-schema code review.

### ⚠ Breaking Changes

- **Assignability is direction-typed (ADR-0100 C15).**  `is_assignable_schema`
  and `explain_assignable` changed signature from `(&ValidSchema, &ValidSchema)`
  to `(&OutputSchema, &InputSchema)`, so transposing producer and consumer is now
  a compile error.  Callers wrap a `ValidSchema` with `OutputSchema::new` /
  `InputSchema::new` (or `.into()`).  Output-vs-output *evolution* moved to the
  new `OutputSchema::is_compatible_successor_of`.  `NodeIoSchemas` (in
  `nebula-workflow`) now carries `InputSchema` / `OutputSchema` instead of bare
  `ValidSchema`.  The newtypes are `#[repr(transparent)]` and serde-transparent —
  **the wire format is unchanged**.

- **KDF removed from the schema layer.**  `KdfParams`, `KdfError`, the
  `MIN_KDF_*` / `MAX_KDF_*` / `DEFAULT_KDF_OUTPUT_BYTES` constants,
  `KdfParams::hash_password`, and `SecretField::kdf(...)` are deleted, along
  with the `argon2` and `thiserror` dependencies.  Key derivation /
  password hashing is a credential-layer concern: `nebula-credential` already
  owns the AES-256-GCM + Argon2id pipeline (with per-record salting and AAD).
  The schema copy was a weaker (static-salt, no AEAD), zero-consumer duplicate
  whose synchronous Argon2 call ran on the async executor inside
  `ValidValues::resolve` (a worker-blocking hazard under load).  Secret string
  literals are still promoted to a zeroizing `SecretValue::String` during
  `resolve`; configure hashing on the credential side instead.
  `SecretValue::Bytes` / `SecretBytes` / `SecretWire` are unchanged (binary
  tokens and externally-hashed material still round-trip).

- **`ExpressionContext::evaluate` signature changed (T01).**  The trait no
  longer uses `#[async_trait::async_trait]`; impls now write
  ```rust
  fn evaluate<'a>(&'a self, ast: &'a ExpressionAst) -> EvalFuture<'a> {
      Box::pin(async move { ... })
  }
  ```
  where `EvalFuture<'a>` is a new public type alias for the boxed future.
  Drops the `async-trait` runtime dependency on the schema crate.

- **`Field::*::new` requires a pre-validated `FieldKey` (T02).**  Static
  keys: `Field::string(field_key!("name"))`.  Runtime keys: `Field::try_string(s)?`
  (new fallible alias, returns `ValidationError` instead of panicking).
  Same change applied to all 13 `Field::*` constructors plus the `FieldCollector`
  closure-DSL methods (`.string()`, `.secret()`, `.number()`, …) and the
  `ObjectBuilder::new` / `ListBuilder::new` constructors.  `~217` call sites
  migrated workspace-wide.

- **`FieldValues::set_raw` removed (T03).**  Use `try_set_raw(...)?` for
  fallible runtime input or `try_set_raw(...).expect("...")` in tests /
  migrations with literal keys.

- **`Loader<T>: PartialEq` removed (T05).**  The previous `always-true` impl
  violated the `PartialEq` contract.  Loaders are not value-comparable; if
  identity comparison is required, use `Arc::ptr_eq` on the inner handle.

### Added

- **`recursion_limit` STANDARD_CODE (T07).**  `FieldValues::from_json` and
  `try_set_raw` reject deeply-nested user JSON with the new
  `recursion_limit` code (`MAX_VALUE_DEPTH = 64`).  Closes a stack-overflow
  vector against adversarial wire payloads.

- **`MAX_SCHEMA_DEPTH` schema-tree depth cap.**  New public const
  (`= 64`, the schema-tree analogue of `MAX_VALUE_DEPTH`).
  `validate_index_limits` now rejects schemas nested beyond it with
  `schema.depth_limit` **before** the recursive lint passes run, so an
  over-deep schema (including one deserialized through `serde_json::from_value`,
  which has no streaming-parser recursion cap) cannot drive the lint/validate
  recursion into a stack overflow.  Replaces the previous implicit `u8::MAX`
  bound with an explicit, conservative one; schemas deeper than 64 were already
  unusable (their values cannot validate past `MAX_VALUE_DEPTH`).

- **`secret.default_forbidden` STANDARD_CODE (T18).**  Lint pass now
  hard-rejects `Field::Secret { default: Some(_) }`.  Symmetric with
  `SecretString::Deserialize` (which always errors) — secrets must
  originate from the resolve pipeline, never from wire JSON.

- **`audit-secret-expose` Cargo feature (T11).**  Off by default;
  `SecretString::expose` / `SecretBytes::expose` log at `tracing::trace!`
  by default (with `#[track_caller]` location), escalating to
  `tracing::debug!` when the feature is enabled.  Lets compliance/audit
  builds opt in to a per-call audit trail without flooding default logs.

- **`tracing::instrument` spans on every hot-path entry point (T10).**
  Covers `ValidSchema::validate`, `ValidValues::resolve`,
  `ValidSchema::json_schema`, `LoaderRegistry::load_options` /
  `load_records`, and `lint::lint_tree`.
  All emit structured fields (field counts, mode flags, error counts).

- **Per-crate `clippy.toml` (T17).**  `crates/schema/clippy.toml` bans
  `async_trait::async_trait` for this crate; `#![deny(clippy::disallowed_macros)]`
  in `lib.rs` escalates to error.  Other crates inherit the workspace
  default.

- **Compile-time `#[derive(Schema)]` conflict detection (T04).**  Three
  new compile-fail tests catch known invalid attribute combinations at
  expansion time instead of runtime: `secret + default`,
  `secret + multiline`, `no_expression + expression_required`.  Generated
  code also emits a `tracing::error!` event with the structured
  `ValidationReport` before any remaining runtime panic so failures are
  visible in logs even when the panic is caught.

### Fixed

- **`first_duplicate_index` no longer falls back to a Debug-formatted
  bucket key (T13).**  `serde_json::Value::to_string` is infallible for
  valid JSON; the previous fallback could produce false-positive
  `items.unique` reports for values whose Debug shapes happened to match.

- **`ExpressionMode` JSON Schema export is symmetric (T14).**  Every
  property now carries `x-nebula-resolved-value-schema` regardless of
  Forbidden / Allowed / Required mode.  UI consumers no longer need to
  branch on mode to find the post-resolution value schema.

- **`FieldKey` "mode"/"value" interned via `LazyLock` (T08).**  Removes ~6
  per-call `FieldKey::new("mode" / "value").expect(..)` allocations on
  every validate / resolve / promote-secrets recursion through a
  `Field::Mode` variant.

- **`SecretBytes::Drop` no longer double-zeroizes (T09).**  `Zeroizing<Vec<u8>>`
  already zeroes the heap buffer in its blanket Drop; the manual impl
  was redundant.

- **`resolve()` skips post-resolve revalidate when nothing changed (T12).**
  Schemas with no expression-bearing fields no longer pay the cost of
  a second full schema walk.  ~50 % wall-clock saving on the static-only
  fast path.

- **Doc rot.**  README pointers to deleted `docs/INTEGRATION_MODEL.md`,
  `docs/MATURITY.md`, `docs/PRODUCT_CANON.md`, the `docs/adr/0001-..0003-...`
  set, and `docs/adr/0034-..` (in `secret.rs`) replaced with inline
  pointers and references to the workspace `ARCHITECTURE.md`.
  `cargo doc -p nebula-schema --no-deps` is now warning-free.

### Deferred

- **T15 — moving `crates/schema/examples/` into a root-level `examples/`
  workspace member.**  Discovery during execution surfaced ~10 sibling
  crates with the same per-crate `examples/` shape; this is a
  workspace-wide migration that warrants its own plan rather than being
  done piecemeal in a `nebula-schema` PR.
