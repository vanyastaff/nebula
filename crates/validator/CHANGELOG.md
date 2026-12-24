# Changelog

All notable changes to `nebula-validator` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Compatibility obligations for the declarative rule surface — error codes, field-path
format, and the `Rule` wire encoding — are catalogued in
[`docs/migration.md`](docs/migration.md). Error codes are frozen by
`tests/fixtures/compat/error_registry_v1.json`.

## [Unreleased]

### Breaking Changes

- **Nested error trees are capped at `MAX_ERROR_TREE_DEPTH` (64).** `with_nested` and
  `with_nested_error` trim children below the ceiling and record the dropped count as a
  `nested_errors_omitted` param on the node where the cut happened. Previously an
  over-deep tree aborted the process: every traversal (`kind`, `total_error_count`,
  `flatten`, `to_json_value`, `Display`) and the derived `Clone`/`PartialEq`/`Debug`/`Drop`
  impls recurse once per level.
- **`severity` is snake_case in the serialized envelope.** `to_json_value()` rendered it
  through `Debug`, so the wire carried `"Warning"` next to a snake_case `kind`
  (`"violation"`). It now emits `"error"` / `"warning"` / `"info"` like every other
  enumerated key.
- **`CollectionNested` preserves the element diagnostic.** Element failures keep their
  original `code`, `field`, `params`, `severity`, and nested errors, and gain an `index`
  param. Fail-fast mode wraps the element error as a nested child. Previously the
  diagnostic was rebuilt with `ValidationError::new`, discarding all of that.
- **`PredicateContext::is_empty` now agrees with `len()`.** A scalar JSON root is a binding
  addressable as `FieldPath::root()`, so `from_json(json!(42)).len() == 1` and `is_empty()`
  is `false`. Empty containers still bind nothing.
- **Leaf deserialization is bounded.** `ValueRule`, `Predicate`, and `DeferredRule` now
  route `Deserialize` through the bounded `Rule` path, so they enforce the same depth,
  node, operand, JSON-node, JSON-depth, and text budgets. Over-budget wire that previously
  deserialized successfully is now rejected.
- **`WithCode` is a distinct type.** `WithCode::new(validator, "...")` sets the *code*, and
  `WithCode` no longer exposes `WithMessage`'s message-oriented constructor surface.
- **`combinators::prelude` and `foundation::prelude` were removed.** Use
  `nebula_validator::prelude` or import items from their module paths.
- **`ValidatorError` and `ValidatorResult` are gone; `nebula-error` is no longer a
  dependency.** Every fallible entry point — `validate`, `validate_any`, `validate_into`,
  `Validated::new` — returns `Result<_, ValidationError>`. `InvalidConfig` had no producer,
  and `ValidationFailed` was a transparent wrapper that only hid the real error. Per-module
  construction failures stay with their owner (`RangeConfigError`, `FieldPathError`,
  `RuleBuildError`, `regex::Error`).
- **Removed from the public API:** `ValidationMode::is_collect_all`,
  `ValidationErrors::into_result`, the `ValidationResult` / `ValidationResultMulti` aliases,
  the `Lazy` combinator (`src/combinators/lazy.rs`), and the previously public `FieldError`
  wrapper (now crate-private; `Field` continues to return a `ValidationError` with a composed
  `field` path).
- **The duplicate AND/OR collection families are gone.** `AndAll` was `AllOf` in fail-fast
  mode and `OrAny` was `AnyOf` under a second name and error code. Use `all_of` /
  `any_of` and select short-circuiting with `.with_mode(ValidationMode::FailFast)`. The
  `or_any_failed` code is removed from the registry.
- **The collection/deferred wrappers are gone.** `CollectionNested` was `Each<NestedValidate>`
  with a different error code and `OptionalNested` was `Optional<NestedValidate>`; both are
  removed, and the `collection_nested_failed` code with them. Compose `nested_validator()`
  with `Each` or `Optional` instead.
- **`ValidationError.field` is private.** The type guarantees the path is a canonical
  RFC 6901 pointer; a public field let safe external code store raw dot notation and emit an
  envelope whose `field` and `pointer` keys disagreed. Read it through `field_pointer()`.
- **`EvaluationOutcome` and `DiagnosticDisclosure` are `#[non_exhaustive]`.** Downstream
  matches need a wildcard arm. `nebula-schema` records an unknown `EvaluationOutcome`
  variant as a pending obligation rather than treating it as satisfied.

### Fixed

- **`#[derive(Validator)]` compiles in a module that does not import `Validate`.** The
  generated `SelfValidating::check` called the method by name.
- **`named_field` corrupted nested field paths.** Composing a parent name over an inner
  validator that had already recorded a path produced `/profile/~1email` — the two halves
  were joined with a dot and then RFC 6901-escaped, so the separator became part of the key
  name. Parent and child pointers now join as pointer segments (`/profile/email`).
- `Email` and `Url` no longer `unwrap()` a `LazyLock` regex. A pattern that fails to
  compile — a build-time regression guarded by `built_in_patterns_compile` — surfaces as an
  `unavailable` diagnostic instead of a panic.
- Removed `unwrap`/`expect` panic paths from `MultiField`, `CollectJsonFields`, and
  `Rule::all` single-error handling.
- `validators::DateTime` refuses a text in which a character outside ASCII spans the
  tenth byte. It used to panic on it.

### Added

- **`Relation`, `RelationKind` and `Rule::relation`.** `at_least_one`, `exactly_one` and
  `at_most_one` count the fields of the context that have a value, as `Predicate::Set`
  understands it. The wire form is `{"at_least_one": ["/email", "/phone"]}` and the error
  code is the same name; error registry 1.5.0. A reader from before this version refuses
  the rule. A `Condition` does not take it.
- **`RelationKind::Before` and `RelationKind::Ordered`.** They compare the values that are
  given, each with the next one: numbers by size, and texts of one `TextFormat` as what
  they stand for, so `"9"` comes before `"10"` and an instant is taken with its offset.
  Two values without a common order break the relation. Error registry 1.6.0.
- `TextFormat::has_order` and `RelationKind::compares_values`.
- `Rule::wire_keys` and `TextFormat::ALL` list every kind of rule and of format, for
  whoever translates rules into another language.
- **`ValueRule::MaxBytes` and `Rule::max_bytes`.** They limit a string in bytes of UTF-8,
  where `max_length` counts characters. The wire form is `{"max_bytes": 4096}` and the error
  code `max_bytes`; error registry 1.4.0.
- **`TextFormat`, `ValueRule::Format` and `Rule::format`.** They require one strict
  spelling of a string: a date, a time, an instant, a duration, an exact decimal, a
  64-bit integer or a UUID. The wire form is `{"format": "date"}` and the error code
  `invalid_format`. A reader from before this version refuses the rule.

- `FieldPath::SAME_ROW`, the segment `*`, stands for the list row that holds the
  reader. `PredicateContext::move_to` says where the rules evaluated next stand, and
  `FieldPath::seen_from` resolves a reference from there. A context without a place
  takes the segment literally, as before.
- `PredicateContext::with_withheld_paths` names the fields that hold a value the
  rules must not read, such as a secret. `Set` and `Empty` see that they are
  filled; every other predicate finds nothing there.
- `Rule::moved(from, to)` moves the predicate references under one path to
  another, and `FieldPath::strip_prefix` gives the rest of a path below a prefix.
- `Rule::rebased(prefix)` moves every predicate reference under a path, for a
  rule whose record becomes a member of a larger value.

- `MAX_ERROR_TREE_DEPTH` is exported from `nebula_validator::foundation`.
- `PredicateContext::from_json` documents its depth contract: the context counts
  bindings iteratively, but `serde_json::Value` still drops recursively, so an
  over-deep tree assembled programmatically is the assembler's responsibility.
- `ValidationError::rendered_message` is documented and covered by tests.
- `FieldValidateExt::for_field` is documented with a compile-checked example.
- Registry entry and governance coverage for the `multiple_field_errors` code
  (`error_registry_v1.json` version 1.3.0).
- `governance_policy_test::migration_authority_file_exists` checks that the registry's
  migration authority resolves to a real file.

### Documentation

- `docs/DESIGN.md` translated to English and refreshed against the current code.
- Removed documentation for the never-shipped `Cached` combinator and the removed
  `Logic` enum; rule examples rewritten for the typed sum-of-sums API.
- `docs/migration.md` no longer references deleted crates or test files that do not exist.

## [0.1.0] - 2026-05-05

Initial implementation: `Validate`/`ValidateExt`/`Validatable` traits, `AnyValidator`,
`ValidationError`/`ValidationErrors`, the declarative `Rule` arena and its engine, the
visibility/required policy engine, built-in validators, and `#[derive(Validator)]`.
