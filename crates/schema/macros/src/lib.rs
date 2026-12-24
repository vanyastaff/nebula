//! Compile-time macros for nebula-schema.

#![cfg_attr(not(test), warn(unused_crate_dependencies))]

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{DeriveInput, LitStr, parse_macro_input};

mod attrs;
mod derive_enum;
mod derive_enum_union;
mod derive_schema;
mod named_conditions;
mod serde_default;
mod type_infer;

/// Canonical schema path; the shared final expansion pass resolves it for the
/// invoking crate.
pub(crate) fn crate_path() -> TokenStream2 {
    quote!(::nebula_schema)
}

/// Build a `FieldKey` (from `nebula-schema`) from a string literal, using the same rules as
/// `FieldKey::new` at **compile time** (non-empty, max 64 chars, ASCII identifier: leading letter
/// or `_`, then letters, digits, or `_`).
///
/// ```text
/// let k = field_key!("alpha");   // OK
/// let k = field_key!("1bad");    // compile error
/// ```
///
/// This crate is `proc-macro = true`, so it cannot depend on `nebula-schema`
/// and the snippet above cannot be a runnable doctest here. For a compiling
/// example see `nebula_schema::FieldKey` and the `field_key!` re-export in the
/// parent `nebula-schema` crate.
#[proc_macro]
pub fn field_key(input: TokenStream) -> TokenStream {
    let lit = parse_macro_input!(input as LitStr);
    let value = lit.value();

    if let Err(msg) = validate_field_key(&value) {
        return syn::Error::new(lit.span(), format!("invalid FieldKey literal: {msg}"))
            .to_compile_error()
            .into();
    }

    let crate_path = crate_path();

    let out = quote! {{
        const __NEBULA_KEY: #crate_path::__private::LiteralFieldKey =
            match #crate_path::__private::LiteralFieldKey::parse(#lit) {
                ::core::option::Option::Some(key) => key,
                ::core::option::Option::None => {
                    ::core::panic!("schema macro and runtime key validation disagree")
                }
            };
        #crate_path::__private::field_key_from_validated_literal(__NEBULA_KEY)
    }};
    nebula_macro_support::paths::resolve_generated_crate_paths(out).into()
}

/// Derive `HasSchema` (from `nebula-schema`).
///
/// A single-field newtype has the schema of its payload. Generic types are
/// refused, and so is a struct that contains itself.
///
/// On a **struct** the schema is a record of typed fields. On an **enum** it is a
/// tagged union (`SchemaKind::Union`) — one variant per enum variant, honoring
/// serde's enum tagging (external by default, or adjacent via
/// `#[serde(tag = "..", content = "..")]`); internally-tagged and untagged enums,
/// and tuple variants with more than one field, are rejected. An enum used as a
/// struct field becomes a mode field and must be tagged with
/// `#[serde(tag = "mode", content = "value")]`. (A choice without payloads derives
/// `EnumSelect` instead.)
///
/// Supported attributes:
/// - `#[property(...)]` — the only attribute of a field:
///   - `display(label, description, placeholder, hint, group, widget, hidden,
///     visible_when(C))`;
///   - `input(required, required_when(C), secret, default = literal,
///     expressions = allowed | forbidden | required)`;
///   - `validate(non_empty, length(..), range(..), pattern, url, email,
///     format, items(..), unique, unique_by(..), each(..), file(..), max_bytes)`;
///   - `options(source = Type, depends_on(field, ..))`, where `Type` implements
///     `OptionSource`, or `fields(source = Type, depends_on(field, ..))` for a map
///     whose fields come from a `FieldSource`;
///   - `within(name(display(visible_when(C)), input(required_when(C))), ..)` on a
///     field that holds a struct: conditions of this record on the fields of that
///     one. They hold together with the field's own ones.
///
///   `C` is a condition over the record's own fields, for example
///   `eq(field(mode), "custom")`, `set(field(address))` or `condition(name)`.
/// - A field whose type derives `EnumSelect` is a select, and a `Vec` of that type
///   is a select with several answers; neither needs an attribute.
/// - A `Patch<T>` field is a change to a stored value: an optional choice between
///   a new value and none. The attribute describes the new value as it does for a
///   `T`; `label`, `description`, `group`, `hidden`, `required` and the conditions
///   describe the choice. A condition or an ordering rule over such a field reads
///   the new value, and `set`, `empty` and the counting rules ask if there is a
///   change.
/// - `#[schema(...)]` — struct-level options: `reserved("a", "b")` → keys that may not be used by any field (reusing a removed field's key would
///   misread older documents), rejected at expansion if a field's resolved key or
///   a `#[serde(alias = ..)]` collides.
///   `condition(name, C)` declares a checked named condition in the containing
///   record; `field(identifier)` resolves the canonical inbound serde key.
///   Duplicate, undefined, recursive, and oversized named expansions are rejected.
///   What must hold between the fields is a rule of the record: `at_least_one(a, b)`,
///   `exactly_one(a, b)` and `at_most_one(a, b)` count the fields that have a
///   value, `before(start, end)` and `ordered(least, most)` compare numbers or
///   texts of one format, and `rule(C, message = "..")` takes any condition.
///   `message = ".."` is the text for the person, last in the list; only `rule`
///   has no default.
///   Conditions and rules also go on an enum variant with named fields.
/// - `#[serde(...)]` — read for key alignment so the schema key equals the wire
///   key: `rename` / `rename_all` rename the field or variant, `skip` /
///   `skip_deserializing` drop it, `tag` / `content` select adjacent enum tagging.
///   `default = "f"` needs the same literal in `input(default = ..)`, and `schema()`
///   reports `derive.default_mismatch` when they differ. `flatten` puts the fields
///   and rules of a struct that derives `Schema` into this one; a key that both read
///   does not compile, and `schema()` reports `derive.flattened_secret` for a secret
///   in it. An option that changes the shape on the wire, such as `with`, is rejected.
#[proc_macro_derive(Schema, attributes(property, schema, serde))]
pub fn derive_schema(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let tokens = derive_schema::expand(input).unwrap_or_else(|error| error.to_compile_error());
    nebula_macro_support::paths::resolve_generated_crate_paths(tokens).into()
}

/// Derive `HasSelectOptions` and `HasSchema` (from `nebula-schema`) for an enum
/// whose variants have no payload.
///
/// A field of this type is a select, and a `Vec` of it a select with several
/// answers. The value of an option is what serde writes for the variant (`rename`
/// / `rename_all`, else the variant's name); `#[serde(skip)]` drops a variant.
/// `#[property(display(label = "...", description = "..."))]` on a variant says
/// how it is shown.
#[proc_macro_derive(EnumSelect, attributes(property, serde))]
pub fn derive_enum_select(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let tokens = derive_enum::expand(input).unwrap_or_else(|error| error.to_compile_error());
    nebula_macro_support::paths::resolve_generated_crate_paths(tokens).into()
}

/// Validate a candidate schema field key against the `FieldKey` rules
/// (non-empty, ≤64 chars, leading ASCII letter or `_`, then ASCII alphanumerics
/// or `_`). Shared by the `field_key!` macro and the `Schema` / `EnumSelect`
/// derives so the rules live in exactly one place (mirror of
/// `nebula_schema::FieldKey::new`).
pub(crate) fn validate_field_key(value: &str) -> Result<(), &'static str> {
    if value.is_empty() {
        return Err("key cannot be empty");
    }
    if value.chars().count() > 64 {
        return Err("key max 64 chars");
    }
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return Err("key cannot be empty");
    };
    if !first.is_ascii_alphabetic() && first != '_' {
        return Err("key must start with letter or underscore");
    }
    for ch in chars {
        if !ch.is_ascii_alphanumeric() && ch != '_' {
            return Err("key must be ASCII alphanumeric or underscore");
        }
    }
    Ok(())
}
