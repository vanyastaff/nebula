//! `nebula-schema` — schema definition system for Nebula workflow surfaces.
//!
//! This crate provides:
//! - Typed property definitions through the `Property` enum and per-family builders.
//! - `Schema` builder with structural lint passes via `Schema::lint`.
//! - Schema-time validation via `ValidSchema::validate` returning a `ValidValues` proof-token.
//! - Consuming expression resolution or data-only completion returning `ResolvedValues`.
//! - Distinct authoring, compiled, and resolved value trees with schema-bound proofs.
//! - Strongly-typed error and path types.
//!
//! JSON data enters through [`AuthoredValue::from_data`], which never interprets
//! template syntax. [`AuthoredValue::from_template_json`] is an explicit authoring
//! shorthand. Validation folds aliases, applies transformations once, protects
//! declared secrets, and retains compiled programs. Pending checks are exposed
//! through [`ValidValues::pending`]; only full completion yields runtime proof.
//! [`ValidValues::resolve_data`] performs that completion without executing code.
//! [`ValuePath`] addresses arbitrary data keys using RFC6901; [`FieldPath`]
//! addresses schema declarations, not runtime JSON.
//!
//! # Quick start
//!
//! ```rust
//! use nebula_schema::{Property, AuthoredValue, Schema, field_key};
//! use serde_json::json;
//!
//! let schema = Schema::builder()
//!     .property(Property::string(field_key!("name")).required())
//!     .property(Property::number(field_key!("age")))
//!     .build()
//!     .expect("schema is valid");
//!
//! let values = AuthoredValue::from_data(json!({"name": "Alice", "age": 30})).unwrap();
//! let valid = schema.validate(values).expect("values are valid");
//!
//! assert_eq!(valid.warnings().len(), 0);
//! ```
//!
//! # Conditional fields
//!
//! Use `active_when` to express "field X only appears and is only required
//! when predicate P holds" — the shorthand avoids repeating the same
//! predicate in `visible_when` and `required_when`.
//!
//! ```rust
//! use nebula_schema::prelude::*;
//! use serde_json::json;
//!
//! let schema = Schema::builder()
//!     .property(
//!         Property::select(field_key!("auth_type"))
//!             .option("api_key", "API key")
//!             .option("oauth2", "OAuth2")
//!             .required(),
//!     )
//!     .property(
//!         Property::secret(field_key!("api_key")).active_when(
//!             Rule::predicate(Predicate::eq("auth_type", json!("api_key")).unwrap()).unwrap(),
//!         ),
//!     )
//!     .property(
//!         Property::string(field_key!("client_id")).active_when(
//!             Rule::predicate(Predicate::eq("auth_type", json!("oauth2")).unwrap()).unwrap(),
//!         ),
//!     )
//!     .build()
//!     .expect("schema is valid");
//! assert_eq!(schema.properties().len(), 3);
//! ```
//!
//! # Rules between fields
//!
//! `#[schema(..)]` on a record says what must hold between its fields. The rules
//! go with the record wherever it is a field, a list row or the payload of a
//! union, and the form carries them for its client.
//!
//! ```rust
//! use nebula_schema::{AuthoredValue, HasSchema, Schema};
//! use serde::Deserialize;
//! use serde_json::json;
//!
//! #[derive(Schema, Deserialize)]
//! #[schema(
//!     exactly_one(file, url, message = "Give a file or a link"),
//!     rule(any(empty(field(url)), set(field(title))), message = "A link needs a title")
//! )]
//! struct Attachment {
//!     file: Option<String>,
//!     url: Option<String>,
//!     title: Option<String>,
//! }
//!
//! let schema = Attachment::schema().unwrap();
//! let check = |value| schema.validate(AuthoredValue::from_data(value).unwrap());
//! assert!(check(json!({"file": "a.txt"})).is_ok());
//! let report = check(json!({"file": "a.txt", "url": "https://a.example", "title": "A"}));
//! assert_eq!(
//!     report.unwrap_err().errors().next().unwrap().message(),
//!     "Give a file or a link"
//! );
//! ```
//!
//! A schema built by hand has them in
//! [`SchemaBuilder::root_rule`](crate::SchemaBuilder::root_rule), where any
//! [`Rule`] over the whole value can stand:
//!
//! ```rust
//! use nebula_schema::{Property, AuthoredValue, Schema, Predicate, Rule, field_key};
//! use serde_json::json;
//!
//! let schema = Schema::builder()
//!     .property(Property::string(field_key!("tier")))
//!     .root_rule(Rule::predicate(Predicate::eq("tier", json!("pro")).unwrap()).unwrap())
//!     .build()
//!     .unwrap();
//!
//! assert!(
//!     schema
//!         .validate(AuthoredValue::from_data(json!({"tier": "free"})).unwrap())
//!         .is_err()
//! );
//! assert!(
//!     schema
//!         .validate(AuthoredValue::from_data(json!({"tier": "pro"})).unwrap())
//!         .is_ok()
//! );
//! ```
//!
//! # `#[derive(Schema)]` and `HasSchema`
//!
//! ```rust
//! use nebula_schema::{AuthoredValue, HasSchema, Schema};
//! use serde::Deserialize;
//! use serde_json::json;
//!
//! #[derive(Schema, Deserialize)]
//! struct Example {
//!     name: String,
//! }
//!
//! let schema = Example::schema().unwrap();
//! let values = AuthoredValue::from_data(json!({"name": "n"})).unwrap();
//! assert!(schema.validate(values).is_ok());
//! ```
//!
//! `#[property(..)]` is the only attribute of a field, and most of a field needs
//! none: its type says whether it is a text, a number, a list or a choice, and
//! serde says its key. An enum that derives [`EnumSelect`] is a select, a `Vec`
//! of it a select with several answers.
//!
//! ```rust
//! use nebula_schema::{AuthoredValue, EnumSelect, HasSchema, Property, Schema};
//! use serde::Deserialize;
//! use serde_json::json;
//!
//! #[derive(EnumSelect, Deserialize)]
//! #[serde(rename_all = "snake_case")]
//! enum Plan {
//!     #[property(display(label = "Free of charge"))]
//!     Free,
//!     Team,
//! }
//!
//! #[derive(Schema, Deserialize)]
//! struct Signup {
//!     #[property(display(label = "E-mail"), validate(email))]
//!     contact: String,
//!     plan: Plan,
//! }
//!
//! let schema = Signup::schema().unwrap();
//! assert!(matches!(schema.properties()[1], Property::Select(_)));
//! let values = json!({"contact": "a@example.com", "plan": "gold"});
//! assert!(schema.validate(AuthoredValue::from_data(values).unwrap()).is_err());
//! ```
//!
//! `#[schema(reserved("old_key"))]` forbids any field from using a key — reusing
//! a removed field's key would misread documents written before the removal
//! (Protobuf-style reservation). It is enforced at compile time on this struct's
//! definition (it is not recorded in the built schema). A collision is a compile
//! error:
//!
//! ```compile_fail
//! use nebula_schema::Schema;
//!
//! #[derive(Schema)]
//! #[schema(reserved("name"))]
//! struct Bad {
//!     name: String, // error: field key `name` is reserved
//! }
//! ```
//!
//! # Property aliases
//!
//! `#[serde(alias = "..")]` keys become **read-aliases**: serde deserializes them
//! and the schema accepts them as input, folding each onto the canonical key (so
//! schema and wire stay in sync — there is no schema-only `read_alias` attribute,
//! which would accept a key serde rejects). A field that is written under another
//! key than the one it is read from is built by hand with `emit_as(..)`.
//!
//! ```rust
//! use nebula_schema::{AuthoredValue, HasSchema, Schema};
//! use serde::Deserialize;
//! use serde_json::json;
//!
//! #[derive(Schema, Deserialize)]
//! struct Payload {
//!     #[serde(alias = "userName")]
//!     user_name: String,
//! }
//!
//! let schema = Payload::schema().unwrap();
//! // Accepted under the serde alias, folded onto the canonical key.
//! let valid = schema
//!     .validate(AuthoredValue::from_data(json!({"userName": "alice"})).unwrap())
//!     .unwrap();
//! assert_eq!(valid.to_wire_json()["user_name"], json!("alice"));
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(unreachable_pub)]
// Hard-deny `#[async_trait::async_trait]` on this crate. Project rule
// (see `ARCHITECTURE.md` anti-patterns + `clippy.toml`) — Rust 1.75+
// supports `async fn` in traits directly; the schema crate ships a
// `BoxFuture`-style `EvalFuture` alias for object-safe usage instead.
#![deny(clippy::disallowed_macros)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

// Allow `nebula_schema::Foo` to resolve from inside the crate too (lib unit
// tests, examples_include, internal docs). The proc-macro `field_key!` emits
// absolute `nebula_schema::FieldKey::new(..)` paths so the same call site
// works from external crates, integration tests, doctests, and lib tests.
extern crate self as nebula_schema;

/// Property alias container — extra accepted input keys (read-aliases) and the optional output key remap (`emit_as`).
pub mod alias;
/// Typed-closure builder DSL (leaf aliases + Object/List/Group composite builders).
pub mod builder;
/// Opt-in keyed commitment of secret material for content-addressing.
pub mod commitment;
/// Schema-compatibility check: structural width-subtyping (TypeDAG T1).
pub mod compat;
mod component_use;
/// Builds the validator predicate context (visibility/required) from schema fields + values.
pub mod context;
/// Directional schema newtypes (`InputSchema`/`OutputSchema`) — polarity-typed.
pub mod directed;
/// Embedding admitted records into larger schemas without losing conditions.
pub(crate) mod embed;
/// Error types for schema operations.
pub mod error;
/// Expression wrapper and [`ExpressionContext`] trait.
pub mod expression;
/// Typed property definitions and wrappers.
pub mod field;
/// Internal schema tree traversal helpers.
pub(crate) mod field_tree;
/// The value of a file field.
pub mod file;
mod file_accept;
/// Renderable form descriptions projected from admitted schemas.
pub mod form;
/// A form that the author of a workflow puts together, as data.
pub mod form_design;
/// Traits linking Rust types to schema definitions.
pub mod has_schema;
/// UI hints for string input rendering.
pub mod input_hint;
/// JSON Schema export (`schemars` feature).
#[cfg(feature = "schemars")]
pub mod json_schema;
/// Strongly typed declaration identifiers.
pub mod key;
/// Static schema lint diagnostics.
pub mod lint;
/// Runtime loader registry and async loader types.
pub mod loader;
/// Visibility/required mode configuration.
pub mod mode;
/// Select-option models.
pub mod option;
mod patch;
/// Typed references to schema declarations.
pub mod path;
/// Common imports for schema-definition code.
pub mod prelude;

/// Pure schema-path / rule-reference parsing for lints and error merging.
pub(crate) mod rule_ref;
/// Top-level schema aggregate.
pub mod schema;
/// Secret value types and `SecretWire`.
pub mod secret;
/// Value transformer definitions.
pub mod transformer;
/// Validated schema proof-tokens.
pub mod validated;
/// Runtime value wrappers and wire-format helpers.
pub mod value;
/// Typed widget hints by property family.
pub mod widget;

pub use alias::FieldAliases;
pub use builder::{
    BooleanBuilder, CodeBuilder, GroupBuilder, ListBuilder, NumberBuilder, ObjectBuilder,
    PropertyCollector, SecretBuilder, SelectBuilder, StringBuilder,
};
pub use commitment::{CommitmentId, CommitmentKey};
pub use compat::{
    Assignability, SchemaIncompat, UnknownReason, explain_assignable, explain_field_assignable,
    explain_root_field_assignable,
};
mod repeated_rows;
mod source_request;
pub use component_use::{ComponentRef, UseTarget};
pub use directed::{DirectedSchema, Input, InputSchema, Output, OutputSchema, Polarity};
pub use error::{
    STANDARD_CODES, Severity, ValidationError, ValidationErrorBuilder, ValidationReport,
};
pub use expression::{
    CompiledProgram, EngineExpressionContext, EvalFuture, Expression, ExpressionContext,
    ProgramSyntax,
};
/// Discriminated property: one of several payload shapes (auth scheme, body kind, etc.).
///
/// # JSON wire format
///
/// A mode value is a JSON object with:
///
/// - **`mode`**: the variant’s string key.
/// - **`value`** (optional): the payload for that variant.
///
/// When `value` is present, it matches the property you pass to [`ModeField::variant`]. The
/// shape depends on that child property:
///
/// - If the child is an [`ObjectField`], `value` is a JSON object whose keys are the nested
///   properties (each key must be a valid [`FieldKey`] string).
/// - If the child is a [`ListField`], `value` is a **JSON array** of list items. There is no
///   outer wrapper key around the list: each array element is validated with the `item`
///   schema, and that schema's outer `Property` key (if the item is an `ObjectField`) is not
///   re-emitted as an extra wrapper in the wire.
/// - For scalar leaf families, `value` is the JSON the property type expects, for example
///   [`StringField`], [`SecretField`], [`CodeField`], [`NumberField`], [`BooleanField`],
///   [`SelectField`], and [`FileField`] (per-field options, such as `multiple`, apply as
///   usual).
///
/// Integrators and UI authors should treat a JSON object with `"mode"` and optional `"value"`
/// keys as the standard envelope, with the `value` kind determined by the selected variant’s
/// payload field type.
///
/// # Empty / no-payload variants
///
/// Variants with no user-facing data can use [`ModeField::variant_empty`], which stores a
/// hidden string placeholder under a stable key ([`ModeField::EMPTY_PLACEHOLDER_KEY`]). When
/// `value` is omitted, validators still accept the input if the only payload fields are hidden
/// and non-required.
pub use field::ModeField;
pub use field::{
    BooleanField, CodeField, DynamicField, FileField, JsonField, ListField, ModeVariant,
    NoticeField, NoticeSeverity, NumberField, ObjectField, Property, SecretField, SelectField,
    StringField, UnknownField, UseField,
};
pub use file::{File, FileError, FileSource, MAX_INLINE_FILE_BYTES};
pub use form::{
    FORM_SCHEMA_VERSION, FormCondition, FormConstraints, FormExportError, FormField, FormFormat,
    FormInput, FormOptionSource, FormPolicy, FormRoot, FormRule, FormSchema, FormVariant,
};
/// Typed reference to a declared property location.
///
/// This is a schema-declaration address, not a runtime JSON value path.
pub type PropertyRef = FieldPath;
pub use form_design::{DesignedField, DesignedKind, DesignedOption, FormDesign};
pub use has_schema::{HasSchema, HasSelectOptions, loaders_of, schema_of};
pub use input_hint::InputHint;
#[cfg(feature = "schemars")]
pub use json_schema::JsonSchemaExportError;
pub use key::FieldKey;
pub use loader::{
    FieldSource, Loader, LoaderContext, LoaderFuture, LoaderRegistry, LoaderResult,
    MAX_CHOSEN_VALUES, MAX_LOADER_ITEM_DEPTH, MAX_LOADER_ITEMS, MAX_LOADER_PAGE_BYTES,
    OptionLoader, OptionSource, RecordLoader, RedactedLoaderContext, SourceAccess, SourceField,
    SourceGrant,
};
pub use mode::{ExpressionMode, RequiredMode, VisibilityMode};
pub use nebula_schema_macros::{EnumSelect, Schema, field_key};
/// Re-exported for `#[derive(Schema)]` expansion and schema authors who build
/// [`Rule`] / [`Predicate`] without importing `nebula-validator` directly.
pub use nebula_validator::{DeferredReason, Predicate, Rule, TextFormat};
pub use option::SelectOption;
pub use patch::Patch;
pub use path::{FieldPath, PathSegment};
pub use schema::{Schema, SchemaBuilder};
pub use secret::{
    SECRET_REDACTED, SecretBytes, SecretInput, SecretString, SecretValue, SecretWire,
};
pub use source_request::SourceRequest;
pub use transformer::{RegexCapture, Transformer};
pub use validated::{
    Declaration, Declared, DisclosedData, FieldHandle, PathResolveError, PathWalk,
    PendingValidation, RecordShape, ResolvedLookup, ResolvedValues, RootShape, ScalarKind,
    ScalarSchema, SchemaFlags, SchemaKind, SerdeTagging, UnionShape, ValidSchema, ValidValues,
    ValidatedOutput, WithheldData, WithheldReason, is_opaque_field_node,
};
pub use value::{
    AuthoredValue, CompiledValue, ContentId, EXPRESSION_KEY, MAX_EXPRESSION_ENTRIES,
    MAX_EXPRESSION_TEXT_BYTES, MAX_VALUE_DEPTH, MAX_VALUE_NODES, MAX_VALUE_TEXT_BYTES,
    ResolvedValue, ScalarValue, VALUE_CANON_VERSION, ValuePath, ValueTree, canonical_json_v1,
};
pub use widget::{
    BooleanWidget, CodeWidget, ListWidget, NumberWidget, ObjectWidget, SecretWidget, SelectWidget,
    StringWidget,
};

/// Current schema-definition writer version, independent of plugin envelopes.
/// Historical definitions retain their original bytes when reserialized.
///
/// Version 3 adds the `json` field kind and the value type of a select, and
/// drops the `computed` field kind. Version 4 adds the `use` field kind.
pub const SCHEMA_WIRE_VERSION: u16 = 4;

#[doc(hidden)]
pub mod __private {
    //! Re-exports used by `nebula-schema-macros`-generated code.
    //!
    //! Not part of the stable API. Do not depend on these from user code.
    //!
    //! `serde_json` is re-exported here so derive output can reach it via
    //! `nebula_schema::__private::serde_json` instead of a bare `::serde_json`
    //! path — the latter only resolves if the deriving crate happens to have an
    //! unrenamed `serde_json` dependency of its own.
    pub use crate::embed::{
        embedded_record, embedded_text, embedded_union, flatten_into, list_item_record,
        list_item_union, narrowed_field, patch_field, union_payload,
    };
    pub use crate::has_schema::{Presence, RecordField, RecordKeys, choice_schema};
    pub use crate::key::LiteralFieldKey;
    pub use nebula_validator as validator;
    pub use {serde_json, tracing};

    /// Build a [`FieldKey`](crate::FieldKey) from a string literal already
    /// checked by `nebula-schema-macros`.
    ///
    /// Not part of the stable authoring surface. Normal code must use
    /// [`crate::FieldKey::new`] or [`crate::field_key!`].
    #[must_use]
    pub fn field_key_from_validated_literal(value: LiteralFieldKey) -> crate::FieldKey {
        crate::FieldKey::from_validated_literal(value)
    }

    /// Build a union newtype-variant's payload field from the payload type's
    /// schema, enforcing that the schema is a
    /// [`Record`](crate::SchemaKind::Record).
    ///
    /// `#[derive(Schema)]` on an enum cannot tell at macro-expansion time whether a
    /// newtype variant's payload type is a struct (a record) or itself an enum (a
    /// union) or `serde_json::Value` (the gradual `Any`) — the macro's type
    /// classification is purely syntactic. Splicing the top-level fields of a
    /// non-record schema would declare keys serde never emits (a union schema's
    /// synthetic root key) or a closed empty object (`Any`'s zero fields), breaking
    /// the schema↔wire-key invariant. This guard returns a typed construction
    /// report through `schema()`, naming the offending variant.
    ///
    /// # Errors
    ///
    /// Returns a [`ValidationReport`](crate::error::ValidationReport) when
    /// `payload`'s kind is not [`Record`](crate::SchemaKind::Record) (e.g. a
    /// newtype over an enum, over `serde_json::Value`, or over any other
    /// `Any`-typed payload) or when its semantics are unsupported.
    /// The derive routes this through the same schema-build error path as a
    /// failed `ValidSchema::union`, so the failure
    /// surfaces at `schema()` construction — it does not panic from library code.
    #[tracing::instrument(name = "schema.union.newtype_payload", level = "trace", skip_all,
        fields(kind = ?payload.kind(), has_root_rules = !payload.root_rules().is_empty()))]
    pub fn union_newtype_payload(
        union_root: &crate::FieldKey,
        wire_key: crate::FieldKey,
        payload: crate::ValidSchema,
        enum_name: &str,
        variant: &str,
    ) -> ::core::result::Result<crate::Property, crate::error::ValidationReport> {
        payload.ensure_current_semantics()?;
        let crate::RootShape::Record(record) = payload.root_shape() else {
            return ::core::result::Result::Err(crate::error::ValidationReport::from(
                crate::error::ValidationError::builder("union.newtype_not_record")
                    .message(format!(
                        "#[derive(Schema)] on enum `{enum_name}`: newtype variant `{variant}` \
                         wraps a type whose schema is `{:?}`, not a record — a payload that is \
                         itself a union (another enum), `serde_json::Value`, or otherwise \
                         shape-unknown cannot be modeled as a variant payload (its keys would not \
                         match the wire). Wrap the value in a plain `#[derive(Schema)]` struct.",
                        payload.kind(),
                    ))
                    .build(),
            ));
        };
        union_payload(union_root, crate::embed::record_object(&wire_key, record))
            .map(::core::convert::Into::into)
    }
}
