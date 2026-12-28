# Changelog

All notable changes to `nebula-schema` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added: Fields That Take a Saved Component

- `Property::use_of(key, takes)` declares a place for a connection, a login or
  whatever offers an ability. `UseTarget::component(key)` takes one type,
  `UseTarget::ability(key, version)` every type that offers it. A type declares the
  same for a derived record with `HasSchema::TAKES`.
- The choice is a `ComponentRef`, and stands in a value tree as `ValueTree::Use`.
  JSON data and expressions cannot make one, and a tree with one does not
  serialize: its owner stores the choice beside the data.
- Validation reports `use.value_given` for data in such a place, `use.no_place` for
  a choice where the schema takes none, and `use.other_component` for a component
  of another type. Schema construction reports `use.no_target`.
- `ValidValues::uses` lists the chosen components with their places.
- The form document has the input `use`, and the JSON Schema export the extension
  `x-nebula-use`.

### Changed: Wire Version 4

- `SCHEMA_WIRE_VERSION` is 4, because of the field kind `use`. Stored definitions
  of version 3 read as before.
- The enums `Property`, `ValueTree`, `Declared` and `SchemaIncompat` have one more
  variant each: `Use`, `Use`, `Use` and `ChosenComponent`.

### Fixed: A Whole Output in a JSON Field

- `explain_root_field_assignable` answers `Yes` for a `json` field and a root that
  declares no secret, as `explain_field_assignable` did for a field. Before, a
  record and a scalar were a type mismatch.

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
- `ValidSchema::declared_part` cuts a place where the schema stops declaring it,
  so that it can be shown without a key that somebody made up.

### Added: Conditions in a List Row

- A record with conditions or `depends_on` can be the item of a `Vec`, also a
  union and a list inside a row. Each row reads its own fields. Before, this
  failed with `schema.condition.list_item`, which is gone.
- A reference says "the same row" with the segment `*`, `/to/*/kind`, in
  `ValidSchema` and in the form document, whose `FORM_SCHEMA_VERSION` is 2.
- Schema construction reports `rule.outside_row` when a field, an option source
  or a root rule reads the row of a list it is not in.
- In a schema built by hand, a condition below a list of modes and a rule of the
  list item itself are evaluated. Before, they had no values to read unless the
  schema had another condition elsewhere.

### Added: A Change to a Stored Value

- `Patch<T>` as a field of a derived record says what to do with a stored value:
  `Keep`, `Clear` or `Set(T)`. The form shows an optional `mode` with the variants
  `set` and `clear`, and `#[property(..)]` describes the new value as for a `T`.
- `field(x)` of such a field is the new value in a comparison, `before` and
  `ordered`, and the change itself in `set`, `empty` and the counting rules.
- A root rule may address what a mode holds, `/auth/value/user`, and its choice,
  `/auth/mode`. Before, schema construction reported `dangling_reference`.
- Schema construction reports `secret.predicate_on_value` also for a secret inside
  a mode that a condition addresses under `value`, and `rule.impossible_value` for
  a mode in which no variant can hold the text. Neither ever saw such a value.

### Added: Shared Fields

- `#[serde(flatten)]` on a field of a derived record puts the fields, conditions,
  rules and option sources of that struct into the record. Before, it did not
  compile. A key that two of the structs read is a compile error, and a secret in a
  flattened struct is reported as `derive.flattened_secret`.

### Added: Conditions on the Fields of a Nested Struct

- `#[property(within(name(display(visible_when(C)), input(required_when(C))), ..))]`
  on a field that holds a struct, or an `Option`, `Patch` or `Vec` of one, says when
  the fields of that struct apply. `C` reads the outer record. Before, only the
  fields next to it could decide about a field. The stored schema and the form
  document have the conditions as any other, so neither changes its version.

### Added: Texts of Several Lines

- `#[property(display(widget = textarea))]` on a secret, such as a private key, and
  on a `Vec<String>`, where it is the input of each item. Before, neither
  compiled, and a form offered one line that drops the line breaks.

### Added: Rules Between Fields

- `#[schema(at_least_one(a, b))]`, `exactly_one(..)`, `at_most_one(..)` and
  `rule(C, message = "..")` on a record, or on an enum variant with named fields,
  say what must hold between its fields. The conditions of `#[property]` and of
  `rule` have `set(field(x))` and `empty(field(x))`.
- `before(start, end)` and `ordered(least, most)` compare the values of numbers,
  or of texts with one format. Schema construction reports `rule.no_order` for
  fields that cannot be compared.
- The rules of a record go with it into a field, a list row and the payload of a
  union. Before, a record with rules failed there with
  `derive.unsupported_nested_rules` or `union.newtype_root_rules`; both are gone.
- `FormSchema::rules` and `FormField::rules` carry them to the client as a
  `FormRule`: a condition and the author's message. `FormCondition` has
  `at_least_one`, `exactly_one`, `at_most_one`, `before` and `ordered`.
  `server_rules` is now set only for a rule that neither `constraints` nor `rules`
  describes.
- A rule that only asks whether fields have a value names the author's message
  also when one of them is a secret.
- Schema construction reports `rule.always_filled` for a group that counts a
  field which is always required.
- Schema construction reports `secret.predicate_on_value` also for a rule of a
  field that compares a secret, as it did for conditions and root rules. Such a
  rule never saw the secret.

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
- `SourceRequest::with_chosen` asks for the options of values that were chosen
  before, up to `MAX_CHOSEN_VALUES`. `OptionSource::find_chosen` looks them up; by
  default they are taken from the first page.
- `OptionSource::Access` and `FieldSource::Access` say what a source works with
  besides them: `()`, or a type that implements the new `SourceAccess`, such as
  `WithCredential` of `nebula-credential`. The form document names its credential
  type as `source.credential`, `ValidSchema::source_credential` tells whoever
  serves the request, which hands it over with `SourceRequest::with_grant`, and
  `ValidSchema::check_source_credentials` reports `loader.no_credential_slot` and
  `loader.ambiguous_credential_slot` at admission.
- `ValidSchema::check_loaders` reports `loader.not_registered` and the new
  `loader.duplicate_key`.
- `SelectField::value_type` declares the type of a value outside the options. The
  schema checks it, `form()` carries it, and the derive sets it for a field with
  `options(..)`.
- `explain_assignable` compares the values of two selects when the consumer
  declares a `value_type`.
- Schema construction reports `secret.loader_dependency` for a dependency on a
  secret.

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

### Added: Expressions at Any Depth

- An expression may stand at any place inside a `json` or `dynamic` field or an
  object without declared fields that allows expressions, and inside an input of
  any shape. Before, it was refused
  with `expression.forbidden`, because such a place has no declaration of its own.
- `ValidSchema::validate_partial` checks values of which some arrive later, and
  returns the checks that have to wait for them. A bad value is still an error.
- `ValidSchema::declaration_at` tells which property, if any, describes a place in
  the given values. `ValueTree::get_path_mut` is the mutable `get_path`.
- Preparation reports every value it refuses, not only the first.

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

### Fixed: Rules That Ask for a Secret

- `Set` and `Empty` on a secret, or on a value with a secret inside, know whether
  it is given. They used to see every secret as absent: a rule "token or login"
  refused an input with only a token, "not both" let both through, and
  `required_when` or `visible_when` on a secret never held. The secret itself
  stays unreadable for a condition, and an empty one counts as absent.

### Fixed: Numbers in Messages

- `ValidationError::message` of a rule without its own text has the numbers of
  the rule in it: `Value must be at most 3`. It was the template, `Value must be
  at most {max}`.

### Fixed: Conditions of Embedded Records

- A record embedded by `#[derive(Schema)]` in another record or in a union
  payload keeps its conditions pointed at its own fields. Before, they were read
  from the outer root: schema construction failed, or, when the outer record had
  a field with the same key, the wrong field decided.

### Removed: Definition Graph

- `ValidSchema` is the only model of a type. The second one is gone: the
  `definition` module, `SchemaGraphDocument`, `AdmittedSchemaGraph`,
  `InputContract`, `OutputContract`, `InputCodec`, `OutputCodec`,
  `SchemaDirection`, `RecordedSchemaContract`, `explain_graph_assignable`,
  `explain_graph_successor`, `ValidSchema::to_admitted_graph` and `from_graph`,
  the `PropertyType` trait and derive, and `#[schema_type(..)]`. So are the
  diagnostics that only it reported. No action, credential or resource used it.
- Migration: write `#[derive(Schema, Deserialize)]` in place of
  `#[schema_type(input)]`, and `HasSchema::schema()` with `ValidSchema::validate`
  in place of `InputContract`. Delete `PropertyType` impls written by hand.
- Four things that the graph could describe have no schema now: a type that
  contains itself, an array or an optional value as the whole input, a dictionary
  with typed values, and a field that serde reads under one name and writes under
  another (`emit_as` names the output key instead). `HasSchema` for `Vec<T>` and
  `Option<T>` only ever reported that, so it is removed too; as members of a
  struct both work as before.

### Breaking Changes: One Field Attribute

- `#[property(..)]` is the only attribute that `#[derive(Schema)]` and
  `#[derive(EnumSelect)]` read. `#[field(..)]` is an unknown attribute now.
  `#[validate(..)]` is the attribute of `nebula_validator::Validator`: a type that
  derives both states the rules of its form in `property(validate(..))`.
- Migration, `field` first:
  - `label`, `description`, `placeholder`, `hint`, `group` go into `display(..)`,
    and `multiline` is `display(widget = textarea)`;
  - `secret` and `default` go into `input(..)`; `no_expression` is
    `input(expressions = forbidden)` and `expression_required` is
    `input(expressions = required)`;
  - `enum_select` goes away, see below; `skip` is `#[serde(skip)]`;
  - `emit_as` has no key, because serde does not read a field under its output
    name; the builder method `emit_as(..)` stays;
  - `validate(required)` goes away on a field that is not an `Option`, which is
    required anyway, and is `input(required)` on an `Option`; the other rules go
    into `property(validate(..))`.
- `#[derive(EnumSelect)]` implements `HasSchema` too, with the new
  `HasSchema::CHOICES`. A field of such a type is a select without any attribute,
  a `Vec` of it a select with several answers, and so are a newtype over it and
  the payload of an enum variant. A type that derives `Schema` and `EnumSelect`
  has two `HasSchema` impls: keep `EnumSelect`. A type with a `HasSelectOptions`
  impl by hand needs a `HasSchema` impl that sets `CHOICES`.
- The value of an option is the one serde writes for the variant, so an enum
  without `rename_all` has the variant's name and no longer its snake_case form.
  Add `#[serde(rename_all = "snake_case")]` to keep the old values. An enum with
  `tag`, `untagged`, an alias or a converting serde option is refused, because
  the schema would accept other values than serde.
- `display(widget = radio)` on a `Vec` is refused: it takes one answer.
- Negative numbers are literals in `default = -5` and `range(-10..=10)`.

### Breaking Changes: Serde Options of a Derived Schema

- `#[derive(Schema)]` refuses a serde option that changes the value on the wire
  and names it: `with`, `serialize_with`, `deserialize_with`, `getter`, `from`,
  `try_from`, `into`, `remote`, `other`. Implement `HasSchema` by hand for such a
  type.
- Bare `#[serde(default)]` (field or container) is refused. Drop it on `Option<T>`
  fields, where serde already reads a missing key as `None`; otherwise pair a
  literal schema default with a named serde default, for example
  `#[property(input(default = []))]` plus `#[serde(default = "Vec::new")]`, or
  `#[property(input(default = ""))]` plus `#[serde(default = "String::new")]`. `schema()`
  calls that function and reports `derive.default_mismatch` unless it yields the
  literal default.
- `skip_serializing_if` accepts only `Option::is_none`.
- A type that contains itself is a compile error. So is a newtype over `Option` or
  `Vec`, which has no schema.
- `validate(min_items)` is not part of the authoring grammar; use
  `#[property(validate(items(min = n, max = n)))]`.

### Fixed: Whole Numbers in Integer Fields

- An integer field takes `5.0` as `5`, as a scalar root did. Before, a field
  filled by an expression such as `{{ 10 / 2 }}` passed validation and then failed
  to decode, without the address of the field.

### Added: Output Admission

- `ValidSchema::ensure_public_output_domain` refuses protected output
  declarations, including optional and inactive branches, before an action
  runs.
- `ValidSchema::validate_output_data` validates literal output against an
  admitted outbound schema, skipping aliases, transforms, defaults and
  expression-required enforcement. It returns `ValidatedOutput`, an output-only
  proof with no typed decode that cannot stand in for `ResolvedValues`.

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
  only a redacted cause. Derived `input(secret)` leaves must explicitly implement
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
