---

name: nebula-schema

role: Typed property schema and phase-indexed data with schema-bound proofs
status: frontier
last-reviewed: 2026-09-15
canon-invariants: [L1-3.5, L1-4.5]
related: [nebula-validator, nebula-expression, nebula-action, nebula-resource, nebula-credential]
---

# nebula-schema

## Purpose

Core infrastructure for typed configuration shared by Actions, Credentials, and
Resources. The crate owns schema definitions, semantic properties, a canonical
value tree, and the checked transitions from authoring input to resolved runtime
data. It replaces the deleted `nebula-parameter` crate.

`nebula-sdk` is the sole curated, supported Rust product surface. This README
describes `nebula-schema` as an internal technical boundary, not a separately
supported downstream API.

## Role

`ValidSchema` is the one model of a type: a record, a union or one value. A type
that contains itself has none, and neither does a bare `Vec` or `Option`; use
`serde_json::Value` for such a part.

The proof pipeline has two distinct kinds of state: the expression capability
of a tree and the schema checks certified by its wrapper.

```text
SchemaBuilder::build() -> Result<ValidSchema, ValidationReport>
ValidSchema::validate(AuthoredValue) -> Result<ValidValues, ValidationReport>
ValidValues::resolve(context).await -> Result<ResolvedValues, ValidationReport>
                  or resolve_data() -> Result<ResolvedValues, ValidationReport>
```

`validate` consumes input, folds aliases, applies transforms once, promotes
declared string secrets, and retains admitted `CompiledProgram`s. `ValidValues`
holds a schema snapshot and explicit `PendingValidation` obligations; it is not
yet a runtime proof. Resolution consumes that token and checks full rules and
conditional policies before producing `ResolvedValues`.

Current schemas carry `policy_version: 2`. Visibility describes presentation and
does not suppress requiredness or value checks. A definition without that marker
is historical v1 evidence: it retains its original serialization, but cannot
validate new input or be silently promoted into the current contract.

`resolve_data` is the synchronous, no-engine path. It rejects any compiled
expression with `expression.forbidden`; it does not skip final validation.

## Value model

| Type | Meaning |
|------|---------|
| `ValueTree<E>` | `Literal(ScalarValue)`, `Object(IndexMap<String, Self>)`, `List(Vec<Self>)`, `Expression(E)`, or `Secret(SecretValue)` |
| `AuthoredValue` | `ValueTree<Expression>`: explicit authoring sources |
| `CompiledValue` | `ValueTree<CompiledProgram>`: retained programs in prepared input |
| `ResolvedValue` | `ValueTree<Infallible>`: expressions are uninhabited |

`ScalarValue::try_from(json)` rejects objects and arrays; `as_json` and
`into_json` expose only its scalar. Every container has one tree representation.
A mode value is an ordinary object with `mode` and optional `value` properties,
interpreted according to a `ModeField`, not a separate tree variant.

- `ValueTree::from_data(json)` is literal-only ingestion. Template-looking
  strings and objects containing `$expr` stay data.
- `AuthoredValue::from_template_json(json)` explicitly enables authoring
  shorthand: template strings and exact `{"$expr": "source"}` objects, using
  AUTO compilation so lone envelopes retain their JSON type.
- `Expression::template(source)` explicitly authors text interpolation, always
  producing a string, including lone `{{ 7 }}`. `Expression::new(source)` uses
  AUTO; `Expression::with_syntax(source, ProgramSyntax::Expression)` selects raw
  expression grammar. `syntax()` is immutable and retained in `CompiledProgram`.
- `insert(key, tree)` returns `Result<Option<Self>, ValidationError>` and
  requires an object receiver. `insert_data` performs literal-only conversion.
- `get(key)` looks up an exact property name; `get_path(&ValuePath)` navigates
  an RFC6901 JSON Pointer. Data keys may be empty, numeric, Unicode, or contain
  dots, slashes, tildes, and brackets.

`PropertyRef` (currently the same carrier as schema `FieldPath`) identifies
declarations and indexed schema locations such as `items[0].name`. `FieldKey`
still names one declaration. Neither restricts JSON property names. Data
diagnostics use `ValuePath`: `""` is the root, `/` is the empty key, and
`/a~1b/~0` addresses keys `a/b` then `~`. Numeric segments index a list only
when the current node is a list.

## Construction APIs

- `#[property(...)]` is the only attribute of a field in `#[derive(Schema)]`.
  `display(...)` maps labels, descriptions, placeholders, hints,
  groups, widgets and hidden-state annotations; `input(...)` maps requiredness,
  expression policy and secret protection. `widget = textarea` gives several lines to
  a text, to each item of a `Vec<String>` and to a secret, such as a private key;
  `validate(...)` maps non-empty,
  length, range, pattern, URL and email rules, `format = date` and the other
  [text formats](docs/FORM_SCHEMA.md#dates-times-and-exact-numbers), plus `items(min = ..., max = ...)`,
  `unique` and `unique_by(key)` for lists, and
  `file(accept = ..., max_size = ...)` for files, and `each(...)` for the items of a list. `max_bytes = ...`
  limits a text in bytes. Primitive numeric fields and list items retain their
  Rust type's bounds before typed decoding. These attributes describe data
  properties only. Slots, bindings, tenant authority, file scanning and runtime
  capability checks remain outside `ValidSchema`.
- A newtype and a `#[serde(transparent)]` struct have the schema of their payload.
- A serde option that changes the value on the wire (`with`, `from`) is a compile
  error. `#[serde(default = "five")]` needs the same literal in
  `input(default = 5)`; `schema()` calls the function and reports
  `derive.default_mismatch` when the two differ.
- What the Rust type or serde says already has no key of its own: serde names and
  skips a field, `Option<T>` makes it optional, and a type that derives
  `EnumSelect` makes it a select (`Vec` of the type: a select with several
  answers). The value of an option is what serde writes for the variant.
- `#[serde(flatten)]` puts the fields and rules of another derived struct into this
  one. A key that both read is a compile error; see `docs/FORM_SCHEMA.md`.
- `Patch<T>` is a change to a stored value: keep it, clear it or write a new one.
  The attributes of the field describe the new value; see `docs/FORM_SCHEMA.md`.
- `#[property(options(source = S, depends_on(field, ...)))]` offers options that
  `S: OptionSource` loads at run time. They are suggestions and never decide
  whether a value is valid. `ValidSchema::load_field_options` serves a form's
  request and `ValidSchema::check_loaders` lets admission refuse a schema whose
  source nobody registered. `S::Access` says what the source works with:
  nothing, or the credential of a slot, which `ValidSchema::check_source_credentials`
  requires at admission; see `docs/FORM_SCHEMA.md`.
- `#[property(fields(source = S, depends_on(field, ...)))]` on a map declares a
  record whose fields `S: FieldSource` describes at run time, such as the columns
  of a chosen table. `ValidSchema::load_record_fields` serves them in the form's
  own format.
- `#[property(within(name(display(visible_when(C)))))]` on a field that holds a
  struct puts a condition of this record on a field of that one, such as an option
  that only some models take. A name that the struct does not have is a compile
  error; see `docs/FORM_SCHEMA.md`.
- `ValidSchema::root_shape()` is the authoritative `RootShape`: `Any`,
  `Scalar(ScalarSchema)`, `Record(RecordShape)`, or `Union(UnionShape)`.
  Kind, declarations, and root rules are derived views, not independent state.
  Unit types and unit structs describe JSON `null`; empty braced structs describe
  objects. Primitive schemas retain their concrete type and numeric bounds.
  Integral JSON numbers are normalized losslessly before typed integer decoding,
  in a scalar root and in every integer property: `{{ 10 / 2 }}` is `5`.
- `ValidSchema::scalar(ScalarSchema)` builds a checked scalar root without a
  synthetic field key. Scalar roots admit data only, and their rules still run
  through the same staged validation pipeline.
- `Schema::builder()`, `SchemaBuilder::property`, and
  `SchemaBuilder::properties` accumulate draft semantic properties; `build()`
  runs structural lint and returns `Result<ValidSchema, ValidationReport>`.
  `Schema::lint()` reports errors and advisory warnings without producing proof.
- `HasSchema::schema()` and `schema_of::<T>()` return
  `Result<ValidSchema, ValidationReport>`. Derived implementations cache either
  the checked schema or its construction report, not a panic fallback.
- `Property` builders require a checked `FieldKey`; use `field_key!("name")`
  for static names or the fallible dynamic constructors for runtime keys.
- `Transformer::regex(pattern, group)` returns `Result<Transformer, ValidationError>`.
  The `Regex(RegexCapture)` variant contains a compiled pattern and checked
  capture index. Construction and serde reject malformed patterns or unavailable
  groups; `apply` stays string-only and preserves unmatched input.
- `ExpressionContext::evaluate` receives `&CompiledProgram` and returns
  `EvalFuture`. `EngineExpressionContext` delegates to `nebula-expression`.
  Evaluator output is decoded as literal data, never reparsed as authoring syntax.

## Wire and identity

Tree serde uses the authored v2 envelope, independently of JSON views and
canonical byte encodings:

```json
{
  "version": 2,
  "data": {"message": null, "literal": {"$expr": "ordinary data"}},
  "expressions": [{"path": "/message", "syntax": "template", "source": "{{ $input.message }}"}]
}
```

Each expression entry requires `path`, `syntax`, and `source`; syntax is exactly
`auto`, `expression`, or `template`, with no missing-field default. The path
identifies an existing null placeholder. Only
`AuthoredValue` deserializes; decoding does not compile expressions or mint a
proof. Serialization is available for all three phases, but any explicit secret
causes rejection. The decoder rejects unknown or duplicate fields, duplicate
data keys, unsupported versions, invalid or overlapping pointers, and missing
or non-null placeholders. Logical value depth is bounded at 64.

`to_json` is a secret-redacted view, not a lossless authoring wire format;
authored and compiled views still contain expression sources. Schema-bound
`to_wire_json` applies output aliases and omits secrets. Neither view certifies
that values may be persisted or logged.

Tree canonical bytes use `VALUE_CANON_VERSION = 2`. Expression equality,
content IDs, and keyed commitments include both authored syntax and exact source;
AUTO, raw EXPRESSION, and TEMPLATE remain distinct even when their results agree.
The separate
`canonical_json_v1(&json)` preserves the existing raw-JSON v1 bytes used by
durable identities. It does not interpret expression syntax or redact data;
callers must exclude secrets. Tree content IDs reject secrets unless the caller
explicitly requests a keyed commitment. Historical record, union, and unknown
schema encodings retain their v1 bytes. `SCHEMA_WIRE_VERSION` identifies the
current writer; historical evidence is not upgraded during decoding.
Scalar roots add a separately versioned descriptor under `kind: "scalar"`;
persisted plans require an explicitly supporting compiler/schema envelope.
Old empty record snapshots remain records, never implicitly become `null`.

## Contract

- **L1-3.5:** schema owns the typed-configuration contract, not integration runtime
  state or persistence authority.
- **L1-4.5:** a tree phase alone is not validation proof. `ValidValues` and
  `ResolvedValues` have private custody and cannot be minted by deserialization
  or a runtime flag.
- Expressions require permission at their exact declared field. Inside a `json`
  or `dynamic` field or an object without declared fields that permits them, and
  inside an input of any shape, they may stand at any depth; undeclared fields elsewhere have no permission.
  Required expressions reject literal input with `expression.required`. A
  prohibition on an ancestor cannot be reopened by a child declaration.
- Rules and conditional policies cross into `nebula-validator` through
  `validate_rules_with_ctx` and `resolve_field_policies`. Validator-native rule
  codes are preserved; data paths use RFC6901.
- Property and root checks share a prepared predicate context. Schema secrets,
  explicit secret nodes, and expression sources are unavailable there, but `Set`
  and `Empty` know that a secret is given, on its own path and on the containers
  around it; pending
  expression paths are supplied separately. Containers remain addressable and
  predicate arrays remain opaque leaves. An expression defers a rule over
  paths only while it can change the answer, and every rule over the whole value.
- Built-in value rules inspect actual protected values through a private,
  temporary zeroizing projection; redaction markers never satisfy a value rule.
  Predicate context remains scrubbed, and deferred rules such as `unique_by` cannot
  receive protected input. Secret-bearing declarations protect aggregate rules
  even for malformed, absent, or inactive values. Errors and source chains remain
  redacted.
- Schema-bound loader dispatch creates bounded, alias-aware redacted snapshots,
  including nested secrets, wrong secret-bearing container shapes, and unknown
  mode payloads. Raw `LoaderContext` construction alone is not schema redaction.
  A field's option source receives only the values that the field depends on.
- Declared secrets are protected during preparation, before a `ValidValues`
  escapes. Secret and expression diagnostics redact payloads, including retained
  parser, evaluator, regex, and typed-decoder error chains.
- `ResolvedValues::into_typed<T>()` refuses secret-bearing trees.
  `into_typed_exposing_secrets<T>()` is an explicit trusted disclosure boundary;
  it borrows protected text directly during deserialization instead of constructing
  a plaintext `serde_json::Value::String`. Its sensitive projection recursively
  applies schema output aliases and mode payload schemas before root union tagging.
  A derived `input(secret)` property must use a leaf type implementing the
  explicit `SecretInput: DeserializeOwned + ZeroizeOnDrop` contract; `Option<T>` and
  `Patch<T>` are supported when `T: SecretInput`, while bare `String` is rejected. `get_secret`,
  `expose`, and `SecretWire` are likewise explicit access, not ordinary JSON
  serialization.

## Forms

`ValidSchema::form()` projects an admitted schema into a renderable form:
ordered fields with labels, groups, widgets, defaults, checkable constraints,
the conditions under which a field is shown or required, and the rules between
fields. The API serves it
for credential types, actions and resource types. The document and the client's
obligations are described in [docs/FORM_SCHEMA.md](docs/FORM_SCHEMA.md).

A `FormDesign` is a form that comes as data: the author of a workflow lists the
fields in a parameter (`FormDesign::property`), `schema()` makes a schema of them,
`read()` checks what somebody filled in, and `proposal()` keeps the part of
unchecked data that fits. `core.ask` puts such a form to a person.

## JSON Schema export

With the optional `schemars` feature, `ValidSchema::json_schema()` returns
`Result<schemars::Schema, JsonSchemaExportError>` for Draft 2020-12. Shape and
rules use standard keywords; versioned `x-nebula-*` extensions carry expression
policies, requiredness, visibility, root rules, aliases, projections, file
hints, choice metadata, and mode defaults. The extension registry lives in
[docs/JSON_SCHEMA_EXTENSIONS.md](docs/JSON_SCHEMA_EXTENSIONS.md), and snapshot
tests freeze the exported keys and values.
Exported JSON Schema does not replace the proof pipeline.

Unknown property kinds remain losslessly readable as descriptive evidence.
They cannot produce a value proof or an unconstrained JSON Schema export,
including when the unknown declaration is absent or belongs to an inactive mode.
An explicit `serde_json::Value` schema remains the intentional, less introspectable
JSON escape hatch. Phase-indexed value trees do not implement `HasSchema`.

## Input coverage

These are internal semantic capabilities, not a list of widgets or a claim that
every family already has complete derive support.

| Family | Current contract |
|---|---|
| Text | String shape, checked patterns, length, URL and email rules, and the text formats date, time, date and time, duration, decimal, 64-bit integer and UUID. An input hint alone, a temporal one included, checks nothing. |
| Numbers and boolean | Integer/number/boolean shapes and checked numeric bounds. Currency and step-oriented widgets carry no financial semantics. |
| Choice and modes | Static single/multiple selection, mode payloads, root externally/adjacently tagged unions. An enum field of a derived struct is a mode when the enum is tagged with `#[serde(tag = "mode", content = "value")]`; another tagging fails construction. An enum inside a newtype variant is still refused. |
| Collections | Property-level lists, item rules, uniqueness and nested objects. `#[property(validate(items(min = 1, max = 8), unique))]` constrains supplied lists without changing optional absence. A dictionary with typed values and an array as the whole input have no declaration. |
| Secrets | Protected value storage, redacted diagnostics, explicit trusted decoding through `SecretInput`. A password widget alone provides no protection. |
| Defaults and conditions | Existing defaults are annotations, not automatic input materialization; construction checks cover only supported field kinds and literal rules. Conditions use checked validator rules; `#[property]` declares them with `visible_when` and `required_when` on `Option<T>` fields of the same record, in a list of the same row. |
| Rules between fields | `#[schema(..)]` on a record: `at_least_one`, `exactly_one`, `at_most_one`, `before`, `ordered` and `rule(C, message = "..")`, also below a field, in a list row and in the payload of a union. |
| Files | A `FileField` holds a [`File`](src/file.rs): a name, a content type, and up to 512 KiB of content or an `http(s)` URL. `#[derive(Schema)]` makes one from a `File` member. A plain URL string is accepted; a path is not. `accept` and `max_size`, in a derived schema `validate(file(accept = ".pdf,image/*", max_size = 65_536))`, limit the type and the size. A file that passes as a PNG, JPEG, GIF, WebP, PDF, ZIP, gzip or Office document has to begin like one; other formats are taken at their word. Nothing reads the content behind a URL. There is no storage for larger files yet. |
| Saved components | `Property::use_of(key, UseTarget::component("postgres.database"))` or `UseTarget::ability("http.sign", 1)` takes a connection or a login at any depth. The choice is a `ComponentRef` in the value tree, never JSON data, and no expression can make one. In a derived record a member type declares it with `HasSchema::TAKES`. |
| Domain references | Identity, resource and network contracts beyond the existing URL/email rules need explicit admitted types. Input hints and unknown kind names never substitute for them. |

## Non-goals

- Not a validation rules engine: `nebula-validator` owns predicates and rules.
- Not an expression evaluator: `nebula-expression` owns compilation and execution.
- Not a credential store, encryption service, or KDF; cryptographic primitives
  belong to `nebula-crypto` and disclosure/persistence policy belongs to consumers.
- Not a UI form renderer: schema carries hints as data.

## Maturity

The internal API remains `frontier` while the complete property contract is being
implemented. The proof pipeline and the new admission guards have focused tests;
that evidence does not complete the input-family coverage above or the slot
contracts. Issue #995
must not be closed by relabeling a partial implementation as stable. Supported
downstream contracts remain curated through `nebula-sdk`.

## Related

- [Design](docs/DESIGN.md) and [changelog](CHANGELOG.md).
- [Workspace agent guide](../../AGENTS.md) and [integration model](../../docs/INTEGRATION_MODEL.md).
- [Validator](../validator/README.md) and [expression](../expression/README.md) ownership.
