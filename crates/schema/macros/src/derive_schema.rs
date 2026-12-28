//! Implementation of `#[derive(Schema)]`.
//!
//! Generates a fallible `HasSchema` implementation whose schema or construction
//! report is computed once and cached behind a `OnceLock`.

use proc_macro2::{Literal, Span, TokenStream as TokenStream2};
use quote::{quote, quote_spanned};
use syn::{
    Data, DataStruct, DeriveInput, Expr, Field, Fields, Ident, Token, Type, ext::IdentExt,
    punctuated::Punctuated, spanned::Spanned,
};

use crate::{
    attrs::{
        DefaultLit, FieldAttrs, FileLimits, NestedCondition, PropertyExpressionMode,
        PropertyWidget, RangeUpperBound, RenameRule, SchemaStructAttrs, SerdeAttrs, ValidateAttrs,
        check_skipped_attributes, reject_field_attributes,
    },
    named_conditions::FieldConditionScope,
    serde_default,
    type_infer::{FieldKind, classify, patched_type, secret_leaf_type},
};

/// One read-alias tagged with the canonical key of the field that declares it,
/// so the compile-time collision checks mirror the runtime
/// `lint_alias_collisions_in_scope`.
struct AliasUse {
    value: String,
    owner_key: String,
    span: Span,
}

pub(crate) struct FieldContext<'a> {
    pub(crate) name: &'a Ident,
    pub(crate) ty: &'a Type,
    pub(crate) key: &'a str,
}

pub(crate) fn expand(input: DeriveInput) -> syn::Result<TokenStream2> {
    reject_field_attributes(&input.attrs, "schema containers")?;
    let crate_path = crate::crate_path();
    let ty_name = &input.ident;
    refuse_type_parameters(&input.generics, "Schema")?;

    ensure_not_recursive(&input)?;

    let fields = match &input.data {
        Data::Struct(DataStruct {
            fields: Fields::Named(named),
            ..
        }) => &named.named,
        Data::Struct(DataStruct {
            fields: Fields::Unit,
            ..
        }) => return expand_unit(&input),
        Data::Struct(DataStruct {
            fields: Fields::Unnamed(unnamed),
            ..
        }) => match unnamed.unnamed.first() {
            Some(payload) if unnamed.unnamed.len() == 1 => return expand_newtype(&input, payload),
            _ => {
                return Err(syn::Error::new_spanned(
                    ty_name,
                    "#[derive(Schema)] supports structs with named fields, newtypes and unit structs",
                ));
            },
        },
        // `#[derive(Schema)]` on an enum means "this enum IS a schema" — a tagged
        // union (`SchemaKind::Union`), one variant per enum variant. (A choice
        // among names without payloads is `#[derive(EnumSelect)]` instead: that is
        // a `SelectField`, not a union.)
        // Borrowing `&input` here while the match borrows `&input.data` is fine:
        // both are shared borrows.
        Data::Enum(_) => return crate::derive_enum_union::expand(&input),
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                ty_name,
                "#[derive(Schema)] does not support `union` types",
            ));
        },
    };

    let schema_attrs = SchemaStructAttrs::from_attrs(&input.attrs)?;
    let container_serde = SerdeAttrs::from_attrs(&input.attrs)?;
    if container_serde.transparent {
        return match fields.first() {
            Some(payload) if fields.len() == 1 => expand_newtype(&input, payload),
            _ => Err(syn::Error::new_spanned(
                ty_name,
                "#[serde(transparent)] needs exactly one field here",
            )),
        };
    }
    ensure_plain_container(&input, &container_serde)?;

    let mut condition_scope = FieldConditionScope::new(&schema_attrs);
    declare_condition_fields(&mut condition_scope, fields, container_serde.rename_all)?;
    condition_scope.check_declarations()?;
    let rules = condition_scope.lower_rules(&schema_attrs.rules)?;

    let mut members = Vec::with_capacity(fields.len());
    let mut flattened: Vec<&Type> = Vec::new();
    let mut default_checks = Vec::new();
    let mut loaders = Vec::new();
    let mut field_keys: Vec<(String, Span)> = Vec::with_capacity(fields.len());
    let mut record_fields = Vec::with_capacity(fields.len());
    // Read-aliases (from `#[serde(alias)]`), each tagged with the owning field's
    // canonical key so a reserved-key collision can name the alias as the culprit.
    let mut read_aliases: Vec<AliasUse> = Vec::new();
    for f in fields {
        let field_name = f
            .ident
            .as_ref()
            .ok_or_else(|| syn::Error::new_spanned(f, "anonymous struct field"))?;
        let field_attr = FieldAttrs::from_attrs(&f.attrs)?;
        let serde = SerdeAttrs::from_attrs(&f.attrs)?;
        serde.ensure_supported()?;
        // A field serde skips never reaches the wire, so it has no schema entry.
        if serde.skip {
            check_skipped_attributes(&f.attrs)?;
            continue;
        }
        if let Some(span) = serde.flatten_span {
            ensure_flattenable(f, &serde, span)?;
            let ty = &f.ty;
            members.push(quote! {
                let __flattened = <#ty as #crate_path::HasSchema>::schema()?;
                let __schema = #crate_path::__private::flatten_into(__schema, &__flattened)?;
            });
            loaders.push(quote! {
                <#ty as #crate_path::HasSchema>::register_loaders(__registry);
            });
            flattened.push(ty);
            continue;
        }
        default_checks.extend(serde_default::agreement(f, &serde, &field_attr)?);
        let validate = ValidateAttrs::from_attrs(&f.attrs)?;
        let kind = classify(&f.ty);
        let key_str = resolve_field_key(field_name, &serde, container_serde.rename_all)?;
        field_keys.push((key_str.clone(), field_name.span()));
        record_fields.push(record_field(
            field_name,
            &key_str,
            &presence(&kind, &field_attr, &validate),
        ));
        // Read-aliases are exactly the `#[serde(alias)]` keys — serde deserializes
        // them into this field, so the schema accepting them keeps schema and wire
        // in sync. (A schema-only alias serde would not deserialize is the very
        // desync the serde-aware derive exists to prevent, so `#[property]` has no
        // key for one.) serde tolerates the same alias repeated on one
        // field (`#[serde(alias="x", alias="x")]`), so dedup per field — emitting a
        // duplicate read-alias would make the runtime `scope_duplicate` lint reject
        // the generated schema. Each is validated as a `FieldKey` here so an
        // invalid alias is a spanned compile error.
        let mut field_read_aliases: Vec<String> = Vec::with_capacity(serde.aliases.len());
        for alias in &serde.aliases {
            if field_read_aliases.iter().any(|seen| seen == alias) {
                continue;
            }
            check_field_key(alias, field_name.span())?;
            field_read_aliases.push(alias.clone());
            read_aliases.push(AliasUse {
                value: alias.clone(),
                owner_key: key_str.clone(),
                span: field_name.span(),
            });
        }
        let expr = build_field_expr(
            FieldContext {
                name: field_name,
                ty: &f.ty,
                key: &key_str,
            },
            &kind,
            &field_attr,
            &validate,
            &field_read_aliases,
            &condition_scope,
            &crate_path,
        )?;
        members.push(quote! { let __schema = __schema.property(#expr); });
        loaders.extend(loader_registration(&kind, &field_attr, &crate_path));
    }

    enforce_reserved_keys(&schema_attrs.reserved, &field_keys, &read_aliases)?;
    enforce_alias_constraints(&field_keys, &read_aliases)?;
    let used = field_keys
        .iter()
        .map(|(key, _)| key.clone())
        .chain(read_aliases.iter().map(|alias| alias.value.clone()))
        .map(|key| (key, false));
    let reserved = schema_attrs.reserved.iter().map(|key| (key.value(), true));
    let own_keys: Vec<(String, bool)> = used.chain(reserved).collect();
    let separate_keys = separate_keys(&own_keys, &flattened);
    let own_keys = own_keys
        .iter()
        .map(|(key, reserved)| quote!((#key, #reserved)));
    let keys = flattened.iter().map(|ty| flattened_keys(ty));

    Ok(cached_schema_impl(
        &input,
        quote! {
            #separate_keys
            #( #default_checks )*
            let __schema = #crate_path::Schema::builder();
            #( #members )*
            __schema #( .root_rule(#rules) )*.build()
        },
        Some(quote! {{
            const __FLATTENED: &[#crate_path::__private::RecordKeys] = &[#(#keys),*];
            #crate_path::__private::RecordKeys::new(
                &[#(#own_keys),*],
                &[#(#record_fields),*],
                __FLATTENED,
            )
        }}),
        &loaders,
    ))
}

/// The `Presence` of a field, which decides what `within(..)` may add to it.
fn presence(kind: &FieldKind, field_attr: &FieldAttrs, validate: &ValidateAttrs) -> TokenStream2 {
    let crate_path = crate::crate_path();
    let presence = if !kind.is_optional() || validate.required || field_attr.hidden {
        quote! { Fixed }
    } else if field_attr.required_when.is_some() {
        quote! { RequiredWhen }
    } else {
        quote! { Optional }
    };
    quote! { #crate_path::__private::Presence::#presence }
}

/// The entry of a field in the `KEYS` of its record.
fn record_field(name: &Ident, key: &str, presence: &TokenStream2) -> TokenStream2 {
    let crate_path = crate::crate_path();
    let name = name.unraw().to_string();
    quote! {
        #crate_path::__private::RecordField {
            name: #name,
            key: #key,
            presence: #presence,
        }
    }
}

/// Refuse a flattened field whose attributes or type say something that a group
/// of fields cannot have.
fn ensure_flattenable(field: &Field, serde: &SerdeAttrs, span: Span) -> syn::Result<()> {
    reject_field_attributes(
        &field.attrs,
        "a flattened field; put them on the fields of its struct",
    )?;
    if serde.rename.is_some() || !serde.aliases.is_empty() || serde.default.is_some() {
        return Err(syn::Error::new(
            span,
            "a flattened field has no key, so it takes no `rename`, `alias` or `default`",
        ));
    }
    if matches!(classify(&field.ty), FieldKind::UserDefined(_)) {
        return Ok(());
    }
    Err(syn::Error::new_spanned(
        &field.ty,
        "#[serde(flatten)] needs a struct that derives `Schema`",
    ))
}

/// The keys of a flattened type, or a compile error if it is not a derived record.
fn flattened_keys(ty: &Type) -> TokenStream2 {
    let crate_path = crate::crate_path();
    quote_spanned! {ty.span()=>
        match <#ty as #crate_path::HasSchema>::KEYS {
            ::core::option::Option::Some(__keys) => __keys,
            ::core::option::Option::None => ::core::panic!(
                "#[serde(flatten)] needs a struct with named fields that derives `Schema`"
            ),
        }
    }
}

/// Compile-time checks that no key has two meanings where records are flattened
/// into one. Only the compiler knows the keys of another type.
fn separate_keys(own: &[(String, bool)], flattened: &[&Type]) -> TokenStream2 {
    let checks = flattened.iter().enumerate().map(|(index, ty)| {
        let keys = flattened_keys(ty);
        let own = own.iter().map(|(key, reserved)| {
            let message = if *reserved {
                format!("the record reserves the key `{key}`; rename the flattened field")
            } else {
                format!("the flattened struct reads or reserves the key `{key}` too; rename one")
            };
            quote!(::core::assert!(!__keys.takes(#key, #reserved), #message);)
        });
        let others = flattened[..index].iter().map(|other| flattened_keys(other));
        quote_spanned! {ty.span()=>
            const _: () = {
                let __keys = #keys;
                #(#own)*
                #( ::core::assert!(
                    !__keys.overlaps(&#others),
                    "two flattened structs read or reserve one key; rename one of the two fields"
                ); )*
            };
        }
    });
    quote! { #(#checks)* }
}

/// Refuse generic type and const parameters; a lifetime is fine, because a schema
/// does not depend on one.
///
/// The generated `schema()` caches its result in one `static OnceLock`, which all
/// monomorphizations of a generic type share: the first `T` would populate it and
/// every other `T` would get that wrong schema (a silent wire-key drift).
pub(crate) fn refuse_type_parameters(generics: &syn::Generics, derive: &str) -> syn::Result<()> {
    if let Some(param) = generics.type_params().next() {
        return Err(syn::Error::new_spanned(
            param,
            format!(
                "#[derive({derive})] does not support generic type parameters: the generated \
                 `schema()` caches one `OnceLock` shared across every monomorphization, so all but \
                 the first `T` would get the wrong schema. Implement `HasSchema` by hand for generic \
                 types."
            ),
        ));
    }
    if let Some(param) = generics.const_params().next() {
        return Err(syn::Error::new_spanned(
            param,
            format!(
                "#[derive({derive})] does not support const generic parameters: the generated \
                 `schema()` caches one `OnceLock` shared across every monomorphization. Implement \
                 `HasSchema` by hand instead."
            ),
        ));
    }
    Ok(())
}

/// Register every inbound field, so that a condition can refer to a field that is
/// declared later.
pub(crate) fn declare_condition_fields(
    scope: &mut FieldConditionScope<'_>,
    fields: &Punctuated<Field, Token![,]>,
    rename_all: Option<RenameRule>,
) -> syn::Result<()> {
    for field in fields {
        let Some(name) = &field.ident else { continue };
        if is_skipped(field)? {
            continue;
        }
        let serde = SerdeAttrs::from_attrs(&field.attrs)?;
        if serde.flatten_span.is_some() {
            scope.declare_flattened(name);
            continue;
        }
        let key = resolve_field_key(name, &serde, rename_all)?;
        scope.declare(name, &key, patched_type(&field.ty).is_some());
    }
    Ok(())
}

/// Register what a field needs at run time: its own option source, or the
/// sources of the type it embeds.
pub(crate) fn loader_registration(
    kind: &FieldKind,
    field_attr: &FieldAttrs,
    crate_path: &TokenStream2,
) -> Option<TokenStream2> {
    if let Some(options) = &field_attr.options {
        let source = &options.source;
        return Some(quote! { __registry.add_option_source::<#source>(); });
    }
    if let Some(fields) = &field_attr.fields {
        let source = &fields.source;
        return Some(quote! { __registry.add_field_source::<#source>(); });
    }
    let ty = named_type(kind.inner(), field_attr)?;
    Some(quote! { <#ty as #crate_path::HasSchema>::register_loaders(__registry); })
}

/// `HasSchema` with the complete checked construction result behind a cache.
pub(crate) fn cached_schema_impl(
    input: &DeriveInput,
    build: TokenStream2,
    keys: Option<TokenStream2>,
    loaders: &[TokenStream2],
) -> TokenStream2 {
    let crate_path = crate::crate_path();
    let ty_name = &input.ident;
    let (impl_g, ty_g, where_g) = input.generics.split_for_impl();
    let register_loaders = (!loaders.is_empty()).then(|| {
        quote! {
            fn register_loaders(__registry: &mut #crate_path::LoaderRegistry) {
                #(#loaders)*
            }
        }
    });
    let keys = keys.map(|keys| {
        quote! {
            const KEYS: ::core::option::Option<#crate_path::__private::RecordKeys> =
                ::core::option::Option::Some(#keys);
        }
    });
    let schema = cached_schema_body(&ty_name.to_string(), build);
    quote! {
        #[automatically_derived]
        impl #impl_g #crate_path::HasSchema for #ty_name #ty_g #where_g {
            #keys

            #register_loaders

            #schema
        }
    }
}

/// The function `HasSchema::schema`, which builds once per type.
pub(crate) fn cached_schema_body(type_name: &str, build: TokenStream2) -> TokenStream2 {
    let crate_path = crate::crate_path();
    quote! {
        fn schema() -> ::core::result::Result<
            #crate_path::ValidSchema,
            #crate_path::ValidationReport,
        > {
            static __CACHE: ::std::sync::OnceLock<::core::result::Result<
                #crate_path::ValidSchema,
                #crate_path::ValidationReport,
            >> = ::std::sync::OnceLock::new();
            __CACHE
                .get_or_init(|| {
                    let __span = #crate_path::__private::tracing::debug_span!(
                        target: "nebula_schema::derive",
                        "schema.construct",
                        type_name = #type_name,
                    ).entered();
                    let __build = || -> ::core::result::Result<
                        #crate_path::ValidSchema,
                        #crate_path::ValidationReport,
                    > { #build };
                    __build().inspect_err(|report| {
                        #crate_path::__private::tracing::error!(
                            target: "nebula_schema::derive",
                            type_name = #type_name,
                            error_count = report.errors().count(),
                            "derived schema construction failed"
                        );
                    })
                })
                .clone()
        }
    }
}

fn expand_unit(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let crate_path = crate::crate_path();
    let schema_attrs = SchemaStructAttrs::from_attrs(&input.attrs)?;
    enforce_reserved_keys(&schema_attrs.reserved, &[], &[])?;
    ensure_no_conditions(&schema_attrs)?;
    ensure_plain_container(input, &SerdeAttrs::from_attrs(&input.attrs)?)?;
    Ok(cached_schema_impl(
        input,
        quote! {
            #crate_path::ValidSchema::scalar(#crate_path::ScalarSchema::null())
        },
        None,
        &[],
    ))
}

/// A newtype is written by serde as its payload, so it has the payload's schema.
fn expand_newtype(input: &DeriveInput, payload: &Field) -> syn::Result<TokenStream2> {
    let crate_path = crate::crate_path();
    reject_field_attributes(&payload.attrs, "newtype payloads")?;
    if let Some(attribute) = payload
        .attrs
        .iter()
        .find(|attribute| attribute.path().is_ident("serde"))
    {
        return Err(syn::Error::new_spanned(
            attribute,
            "the schema of a newtype is the one of its payload, so serde options do not apply here",
        ));
    }
    let schema_attrs = SchemaStructAttrs::from_attrs(&input.attrs)?;
    if let Some(reserved) = schema_attrs.reserved.first() {
        return Err(syn::Error::new_spanned(
            reserved,
            "a newtype has no keys of its own to reserve",
        ));
    }
    ensure_no_conditions(&schema_attrs)?;
    ensure_plain_container(input, &SerdeAttrs::from_attrs(&input.attrs)?)?;
    let ty = &payload.ty;
    if matches!(
        classify(ty),
        FieldKind::Optional(_) | FieldKind::Patch(_) | FieldKind::List(_)
    ) {
        return Err(syn::Error::new_spanned(
            ty,
            "a schema describes a record, an enum or one value, so a newtype over Option, Patch or \
             Vec has none; put the member into a struct with named fields",
        ));
    }
    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics #crate_path::HasSchema for #name #type_generics #where_clause {
            const IS_FILE: bool = <#ty as #crate_path::HasSchema>::IS_FILE;
            const CHOICES: ::core::option::Option<
                fn() -> ::std::vec::Vec<#crate_path::SelectOption>,
            > = <#ty as #crate_path::HasSchema>::CHOICES;
            const TAKES: ::core::option::Option<#crate_path::UseTarget> =
                <#ty as #crate_path::HasSchema>::TAKES;
            const KEYS: ::core::option::Option<#crate_path::__private::RecordKeys> =
                <#ty as #crate_path::HasSchema>::KEYS;

            fn schema() -> ::core::result::Result<
                #crate_path::ValidSchema,
                #crate_path::ValidationReport,
            > {
                <#ty as #crate_path::HasSchema>::schema()
            }

            fn register_loaders(__registry: &mut #crate_path::LoaderRegistry) {
                <#ty as #crate_path::HasSchema>::register_loaders(__registry);
            }
        }
    })
}

/// Refuse a serde representation that a struct's schema does not have.
fn ensure_plain_container(input: &DeriveInput, serde: &SerdeAttrs) -> syn::Result<()> {
    if serde.tag.is_some() || serde.content.is_some() || serde.untagged {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "a tagged representation belongs to an enum; on a struct it adds a key that the \
             schema does not have",
        ));
    }
    if let Some(default) = &serde.default {
        return Err(syn::Error::new(
            default.span(),
            "a serde default of the whole struct is not in the schema; make the fields \
             Option<T> or give each one its default",
        ));
    }
    serde.ensure_supported()
}

/// Named conditions and rules speak about the fields of a record.
fn ensure_no_conditions(attributes: &SchemaStructAttrs) -> syn::Result<()> {
    if let Some((name, _)) = attributes.conditions.first() {
        return Err(syn::Error::new_spanned(
            name,
            "a named condition needs a struct with named fields",
        ));
    }
    if let Some(rule) = attributes.rules.first() {
        return Err(syn::Error::new_spanned(
            rule.name(),
            "a rule between fields needs a struct with named fields",
        ));
    }
    Ok(())
}

/// Refuse a type that contains itself: its schema would have no end.
fn ensure_not_recursive(input: &DeriveInput) -> syn::Result<()> {
    let members: Vec<&Field> = match &input.data {
        Data::Struct(data) => data.fields.iter().collect(),
        Data::Enum(data) => data
            .variants
            .iter()
            .flat_map(|variant| &variant.fields)
            .collect(),
        Data::Union(_) => Vec::new(),
    };
    for member in members {
        if refers_to(&member.ty, &input.ident) && !is_skipped(member)? {
            return Err(syn::Error::new_spanned(
                &member.ty,
                "a schema cannot contain itself; use serde_json::Value for the nested part, or \
                 implement HasSchema by hand",
            ));
        }
    }
    Ok(())
}

/// Whether the field is absent from the wire, and so from the schema.
fn is_skipped(field: &Field) -> syn::Result<bool> {
    Ok(SerdeAttrs::from_attrs(&field.attrs)?.skip)
}

/// Whether the type names its owner, directly or as a type argument.
fn refers_to(ty: &Type, owner: &Ident) -> bool {
    match ty {
        Type::Path(path) => path.path.segments.iter().any(|segment| {
            segment.ident == *owner && path.path.segments.len() == 1
                || segment.ident == "Self"
                || matches!(&segment.arguments, syn::PathArguments::AngleBracketed(arguments)
                if arguments.args.iter().any(|argument| {
                    matches!(argument, syn::GenericArgument::Type(ty) if refers_to(ty, owner))
                }))
        }),
        Type::Array(array) => refers_to(&array.elem, owner),
        Type::Tuple(tuple) => tuple.elems.iter().any(|ty| refers_to(ty, owner)),
        Type::Paren(inner) => refers_to(&inner.elem, owner),
        Type::Group(inner) => refers_to(&inner.elem, owner),
        _ => false,
    }
}

/// Where a nested record or union lands; its conditions follow it differently.
#[derive(Clone, Copy)]
enum NestedPosition<'a> {
    Member,
    /// In the list declared at this key.
    ItemOf(&'a TokenStream2),
}

/// What a field says about the value of the type it holds.
struct Nested<'a> {
    /// Name of the value's builder while the field's own settings are applied.
    binding: Ident,
    file_limits: Option<&'a FileLimits>,
    /// Arguments of `narrowed_field`, one group for each entry of `within(..)`.
    narrowed: Vec<TokenStream2>,
}

impl<'a> Nested<'a> {
    fn new(
        field_name: &Ident,
        ty: Option<&Type>,
        field_attr: &FieldAttrs,
        validate: &'a ValidateAttrs,
        conditions: &FieldConditionScope<'_>,
    ) -> syn::Result<Self> {
        let narrowed = match ty {
            _ if field_attr.within.is_empty() => Vec::new(),
            Some(ty) => field_attr
                .within
                .iter()
                .map(|entry| narrowed_field(ty, entry, conditions))
                .collect::<syn::Result<_>>()?,
            None => {
                return Err(syn::Error::new_spanned(
                    field_name,
                    "`within(..)` applies to a struct that derives `Schema`, and to `Option`, \
                     `Patch` or `Vec` of one",
                ));
            },
        };
        Ok(Self {
            binding: Ident::new("__nebula_nested", Span::mixed_site()),
            file_limits: validate.file.as_ref(),
            narrowed,
        })
    }
}

/// The key of a nested field and the conditions that this record adds to it.
///
/// The conditions read this record, whose fields are declared here. Those of the
/// nested struct are not, so the generated code looks the name up in its `KEYS`.
fn narrowed_field(
    ty: &Type,
    entry: &NestedCondition,
    conditions: &FieldConditionScope<'_>,
) -> syn::Result<TokenStream2> {
    let crate_path = crate::crate_path();
    let lower = |condition: &Option<Expr>| {
        condition.as_ref().map_or_else(
            || Ok(quote! { ::core::option::Option::None }),
            |condition| {
                let rule = conditions.lower(condition)?;
                Ok::<_, syn::Error>(quote! { ::core::option::Option::Some(#rule) })
            },
        )
    };
    let visible = lower(&entry.visible_when)?;
    let required = lower(&entry.required_when)?;
    let name = entry.field.unraw().to_string();
    let unknown = format!("the struct has no field `{name}` of its own");
    let fixed = format!(
        "`{name}` is always required or always hidden, and a condition cannot change that; \
         it needs a visible `Option<T>` or `Patch<T>`"
    );
    let unguarded = format!(
        "`{name}` has a `required_when(..)` of its own and would be required while it is hidden; \
         say `input(required_when(..))` here too"
    );
    let hidden_while_required = entry.visible_when.is_some() && entry.required_when.is_none();
    let refuse_unguarded = hidden_while_required.then(|| {
        quote_spanned! {entry.field.span()=>
            #crate_path::__private::Presence::RequiredWhen => ::core::panic!(#unguarded),
        }
    });
    let key = quote_spanned! {entry.field.span()=> {
        const __KEY: &::core::primitive::str = {
            let ::core::option::Option::Some(__keys) = <#ty as #crate_path::HasSchema>::KEYS
            else {
                ::core::panic!(
                    "`within(..)` needs a struct with named fields that derives `Schema`"
                )
            };
            let ::core::option::Option::Some(__field) = __keys.field(#name) else {
                ::core::panic!(#unknown)
            };
            match __field.presence {
                #crate_path::__private::Presence::Fixed => ::core::panic!(#fixed),
                #refuse_unguarded
                _ => __field.key,
            }
        };
        __KEY
    }};
    Ok(quote! { #key, #visible, #required })
}

fn nested_field_expr(
    ty: &Type,
    key: &TokenStream2,
    nested: &Nested<'_>,
    field_property: &TokenStream2,
    position: NestedPosition<'_>,
    crate_path: &TokenStream2,
) -> TokenStream2 {
    let Nested {
        binding,
        file_limits,
        narrowed,
    } = nested;
    let file_check = file_limits.map(|_| {
        quote_spanned! {ty.span()=>
            const _: () = ::core::assert!(
                <#ty as #crate_path::HasSchema>::IS_FILE,
                "`validate(file(..))` applies only to a `File`, an `Option` or a `Vec` of one"
            );
        }
    });
    let limits = file_limits.map(|FileLimits { accept, max_size }| {
        let accept = accept.iter();
        let max_size = max_size.iter();
        quote! { #(.accept(#accept))* #(.max_size(#max_size))* }
    });
    let (object, mode) = match position {
        NestedPosition::Member => (
            quote! { #crate_path::__private::embedded_record(&nested_key, record)? },
            quote! { #crate_path::__private::embedded_union(&nested_key, union)? },
        ),
        NestedPosition::ItemOf(list) => (
            quote! { #crate_path::__private::list_item_record(&#list, &nested_key, record)? },
            quote! { #crate_path::__private::list_item_union(&#list, &nested_key, union)? },
        ),
    };
    quote! {{
        #file_check
        let nested_key = #key;
        if <#ty as #crate_path::HasSchema>::IS_FILE {
            let #binding = #crate_path::Property::file(nested_key)#limits;
            #field_property
        } else if let ::core::option::Option::Some(takes) =
            <#ty as #crate_path::HasSchema>::TAKES
        {
            let #binding = #crate_path::Property::use_of(nested_key, takes);
            #field_property
        } else {
            let nested_schema = <#ty as #crate_path::HasSchema>::schema()?;
            nested_schema.ensure_current_semantics()?;
            match nested_schema.root_shape() {
                #crate_path::RootShape::Any => {
                    let #binding = #crate_path::Property::json(nested_key);
                    #field_property
                }
                #crate_path::RootShape::Record(record) => {
                    let #binding = #object;
                    #( let #binding =
                        #crate_path::__private::narrowed_field(#binding, #narrowed)?; )*
                    #field_property
                }
                #crate_path::RootShape::Union(union) => {
                    let #binding = #mode;
                    #field_property
                }
                #crate_path::RootShape::Scalar(scalar) => {
                    let #binding = #crate_path::__private::embedded_text(nested_key, scalar)?;
                    #field_property
                }
            }
        }
    }}
}

/// Resolve a struct field's schema key, honoring serde so the key always matches
/// the wire key: an explicit `#[serde(rename = "..")]` wins, otherwise the
/// container's `#[serde(rename_all = ..)]` is applied to the raw-stripped ident
/// (`r#type` → `type`, as serde does), otherwise the ident itself (also serde's
/// default). The result is validated against the `FieldKey` rules at expansion,
/// so an invalid key — e.g. a `kebab-case` rename, which `FieldKey` forbids — is
/// a spanned compile error instead of a runtime construction error.
pub(crate) fn resolve_field_key(
    field_name: &Ident,
    serde: &SerdeAttrs,
    container_rename_all: Option<RenameRule>,
) -> syn::Result<String> {
    let key = if let Some(rename) = &serde.rename {
        rename.clone()
    } else {
        let base = field_name.unraw().to_string();
        match container_rename_all {
            Some(rule) => rule.apply_to_field(&base),
            None => base,
        }
    };
    check_field_key(&key, field_name.span())?;
    Ok(key)
}

/// Validate a generated schema-key string against the shared `FieldKey` rules
/// (`crate::validate_field_key`) and report a violation as a spanned error.
pub(crate) fn check_field_key(key: &str, span: Span) -> syn::Result<()> {
    crate::validate_field_key(key).map_err(|reason| {
        syn::Error::new(
            span,
            format!(
                "`{key}` is not a valid schema field key ({reason}); rename the field so its \
                 key is a non-empty ASCII identifier of at most 64 characters"
            ),
        )
    })
}

/// Reject any field whose resolved schema key — or a `#[serde(alias = "..")]`
/// serde still deserializes into it — collides with a key listed in
/// `#[schema(reserved(..))]`, and validate each reserved literal is itself a
/// well-formed `FieldKey`.
///
/// Reserving a key prevents a removed field's key from being silently reused for
/// a *different* field — a document written before the removal still carries the
/// old key, so reusing it would misread that data (Protobuf-style reservation).
/// An alias is checked too: it is exactly such an alternative wire key, so an
/// alias onto a reserved key reintroduces the very misread the reservation guards
/// against. The check runs at expansion, so a collision is a spanned compile error.
fn enforce_reserved_keys(
    reserved: &[syn::LitStr],
    field_keys: &[(String, Span)],
    read_aliases: &[AliasUse],
) -> syn::Result<()> {
    let mut seen = std::collections::HashSet::with_capacity(reserved.len());
    for lit in reserved {
        let reserved_key = lit.value();
        // A reserved key that is not a valid `FieldKey` can never match a real
        // key, so the reservation would be silently inert — reject the typo.
        crate::validate_field_key(&reserved_key).map_err(|reason| {
            syn::Error::new(
                lit.span(),
                format!("reserved key `{reserved_key}` is not a valid schema field key ({reason})"),
            )
        })?;
        // The same key reserved twice is a typo: the duplicate is a dead entry.
        if !seen.insert(reserved_key.clone()) {
            return Err(syn::Error::new(
                lit.span(),
                format!("key `{reserved_key}` is reserved more than once"),
            ));
        }
        if let Some((_, field_span)) = field_keys.iter().find(|(key, _)| *key == reserved_key) {
            return Err(syn::Error::new(
                *field_span,
                format!(
                    "field key `{reserved_key}` is reserved by `#[schema(reserved(..))]` and \
                     cannot be used — reserving a key prevents reusing it for a different field"
                ),
            ));
        }
        if let Some(alias) = read_aliases.iter().find(|a| a.value == reserved_key) {
            return Err(syn::Error::new(
                alias.span,
                format!(
                    "key `{reserved_key}` is reserved by `#[schema(reserved(..))]` but a \
                     `#[serde(alias = \"{reserved_key}\")]` still deserializes it into this field \
                     — remove the alias or the reservation"
                ),
            ));
        }
    }
    Ok(())
}

/// Mirror the runtime `lint_alias_collisions_in_scope` at macro-expansion time so
/// alias mistakes are spanned compile errors instead of a runtime panic when
/// `schema()` first builds. The runtime lint remains the authoritative backstop
/// (and covers nested scopes the derive flattens via `HasSchema`); this only
/// covers the struct's own field scope, where a clear compile error is far better
/// DX.
fn enforce_alias_constraints(
    field_keys: &[(String, Span)],
    read_aliases: &[AliasUse],
) -> syn::Result<()> {
    let key_set: std::collections::HashSet<&str> =
        field_keys.iter().map(|(k, _)| k.as_str()).collect();

    // alias.self_collision / alias.scope_collision: a read-alias equals a field's
    // canonical key (its own or another's).
    for alias in read_aliases {
        if alias.value == alias.owner_key {
            return Err(syn::Error::new(
                alias.span,
                format!(
                    "read-alias `{}` equals the field's own canonical key — an alias must differ \
                     from the key it aliases",
                    alias.value
                ),
            ));
        }
        if key_set.contains(alias.value.as_str()) {
            return Err(syn::Error::new(
                alias.span,
                format!(
                    "read-alias `{}` collides with another field's canonical key — it would steal \
                     that field's identity on input",
                    alias.value
                ),
            ));
        }
    }

    // alias.scope_duplicate: two fields share a read-alias. (Per-field duplicate
    // aliases were deduped in `expand`, so any prior here is a DIFFERENT field.)
    let mut seen_read: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for alias in read_aliases {
        if let Some(prior) = seen_read.insert(&alias.value, &alias.owner_key) {
            return Err(syn::Error::new(
                alias.span,
                format!(
                    "read-alias `{}` is already used by field `{prior}` — two fields cannot share \
                     a read-alias",
                    alias.value
                ),
            ));
        }
    }

    Ok(())
}

/// Build the token-stream expression that produces a `Field` for one struct field.
///
/// The derive parses `#[property]` into a struct, so source-attribute order is lost;
/// decorators are emitted in this fixed pipeline order, matching the base derive:
///
/// attribute-compatibility gauntlet -> base property -> presentation
/// (`label` / `description` / `placeholder`) -> default -> display
/// (`hint` / `group` / `hidden` / `widget`) -> expression policy ->
/// validation -> aliases -> finalize (secret assert / nested dispatch).
///
/// A `Patch<T>` is built as its `T` and then turned into a change.
pub(crate) fn build_field_expr(
    field: FieldContext<'_>,
    kind: &FieldKind,
    field_attr: &FieldAttrs,
    validate: &ValidateAttrs,
    read_aliases: &[String],
    conditions: &FieldConditionScope<'_>,
    crate_path: &TokenStream2,
) -> syn::Result<TokenStream2> {
    let ty = field.ty;
    ensure_patch_place(ty, kind)?;
    let value = value_field_expr(
        field,
        kind,
        field_attr,
        validate,
        read_aliases,
        conditions,
        crate_path,
    )?;
    let Some(patched) = patched_type(ty) else {
        return Ok(value);
    };
    // The derive sees only the name of the type, which another one can have too.
    Ok(quote_spanned! {ty.span()=> {
        let _: fn(#ty) -> #crate_path::Patch<#patched> = |__patch| __patch;
        #crate_path::__private::patch_field(#value)?
    }})
}

/// Refuse a `Patch` where it says the same as the type around or inside it, or
/// where a value has no old one to keep.
fn ensure_patch_place(ty: &Type, kind: &FieldKind) -> syn::Result<()> {
    let is_patch = |kind: &FieldKind| matches!(kind, FieldKind::Patch(_));
    let message = match kind {
        FieldKind::Optional(inner) if is_patch(inner) => {
            "a `Patch<T>` that is left out keeps the old value, so it needs no `Option` around it"
        },
        FieldKind::Patch(inner)
            if matches!(**inner, FieldKind::Optional(_) | FieldKind::Patch(_)) =>
        {
            "`Patch<T>` clears a value by itself; name the type of the value: `Patch<String>`, not \
             `Patch<Option<String>>`"
        },
        _ => match kind.inner() {
            FieldKind::List(item) if is_patch(item) => {
                "an item of a list has no old value to keep; replace the whole list with \
                 `Patch<Vec<T>>`"
            },
            _ => return Ok(()),
        },
    };
    Err(syn::Error::new_spanned(ty, message))
}

/// The field for the value itself, whatever may happen to a stored one.
fn value_field_expr(
    field: FieldContext<'_>,
    kind: &FieldKind,
    field_attr: &FieldAttrs,
    validate: &ValidateAttrs,
    read_aliases: &[String],
    conditions: &FieldConditionScope<'_>,
    crate_path: &TokenStream2,
) -> syn::Result<TokenStream2> {
    let FieldContext {
        name: field_name,
        ty: field_type,
        key: key_str,
    } = field;
    let key = quote! {
        #crate_path::FieldKey::new(#key_str)?
    };
    let inner = kind.inner();
    let named_type = named_type(inner, field_attr);

    ensure_field_attr_combinations(field_name, kind, field_attr, validate)?;
    let nested = Nested::new(field_name, named_type, field_attr, validate, conditions)?;

    let decorate = |base: TokenStream2, shape: FieldShape| -> syn::Result<TokenStream2> {
        let mut property_builder = apply_presentation_decorators(base, field_attr);
        property_builder =
            apply_default_decorator(property_builder, field_attr, inner, field_name, crate_path)?;
        property_builder = apply_display_decorators(
            property_builder,
            field_attr,
            inner,
            shape,
            field_name,
            crate_path,
        )?;
        property_builder = apply_expression_policy(property_builder, field_attr, crate_path);
        property_builder = apply_validation_decorators(
            property_builder,
            field_attr,
            validate,
            inner,
            shape,
            validate.required || !kind.is_optional(),
            crate_path,
        );
        property_builder = apply_conditions(property_builder, field_attr, conditions)?;
        property_builder = apply_dependencies(
            property_builder,
            field_name,
            field_attr,
            conditions,
            crate_path,
        )?;
        property_builder = apply_alias_decorators(property_builder, read_aliases);
        Ok(quote! { #property_builder.into_property() })
    };
    let choice = |options: TokenStream2| {
        let multiple = matches!(inner, FieldKind::List(_)).then(|| quote! { .multiple() });
        decorate(
            quote! { #crate_path::Property::select(#key).extend_options(#options) #multiple },
            FieldShape::Select,
        )
    };

    if let Some(ty) = named_type
        && let Some(setting) = setting_of_choice(field_attr)
    {
        let message = format!("`{setting}` needs an enum that derives `EnumSelect` here");
        let choice = choice(quote! { __CHOICES() })?;
        return Ok(quote_spanned! {ty.span()=> {
            const __CHOICES: fn() -> ::std::vec::Vec<#crate_path::SelectOption> =
                match <#ty as #crate_path::HasSchema>::CHOICES {
                    ::core::option::Option::Some(__choices) => __choices,
                    ::core::option::Option::None => ::core::panic!(#message),
                };
            #choice
        }});
    }

    let shape = if field_attr.options.is_some() {
        FieldShape::Select
    } else {
        FieldShape::OfType
    };
    let base = base_property_expr(
        &key, field, inner, field_attr, validate, &nested, crate_path,
    )?;
    let field_property = decorate(base, shape)?;
    if field_attr.secret {
        let secret_type = secret_leaf_type(field_type);
        return Ok(quote! {{
            fn __nebula_assert_secret_input<T: #crate_path::SecretInput>() {}
            __nebula_assert_secret_input::<#secret_type>();
            #field_property
        }});
    }
    let Some(ty) = named_type else {
        return Ok(field_property);
    };
    let of_type = if matches!(inner, FieldKind::List(_)) {
        field_property
    } else {
        // Each branch finishes its concrete builder before joining as a Field.
        nested_field_expr(
            ty,
            &key,
            &nested,
            &field_property,
            NestedPosition::Member,
            crate_path,
        )
    };
    // Only the compiler knows whether the type is a choice among its variants.
    if let Some(setting) = setting_without_choice(field_attr, validate) {
        let message =
            format!("`{setting}` does not apply to a choice among the variants of an enum");
        return Ok(quote_spanned! {ty.span()=> {
            const _: () = ::core::assert!(
                <#ty as #crate_path::HasSchema>::CHOICES.is_none(),
                #message
            );
            #of_type
        }});
    }
    let choice = choice(quote! { __choices() })?;
    Ok(quote! {
        if let ::core::option::Option::Some(__choices) =
            <#ty as #crate_path::HasSchema>::CHOICES
        {
            #choice
        } else {
            #of_type
        }
    })
}

/// Which builder the decorators of a field are written for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldShape {
    /// The one that belongs to the Rust type.
    OfType,
    /// A select, whatever the type of its values.
    Select,
}

/// The type of the field, or of the items of its list, when only the compiler
/// knows what it is: a choice, a file, a record, a union or a text.
fn named_type<'a>(inner: &'a FieldKind, field_attr: &FieldAttrs) -> Option<&'a Type> {
    if field_attr.secret || field_attr.source().is_some() {
        return None;
    }
    let value = match inner {
        FieldKind::List(item) => item,
        value => value,
    };
    match value {
        FieldKind::UserDefined(ty) => Some(ty),
        _ => None,
    }
}

/// The setting that only a choice among variants has.
fn setting_of_choice(field_attr: &FieldAttrs) -> Option<&'static str> {
    match (field_attr.widget, &field_attr.default) {
        (Some(PropertyWidget::Select), _) => Some("display(widget = select)"),
        (Some(PropertyWidget::Radio), _) => Some("display(widget = radio)"),
        (_, Some(DefaultLit::Str(_))) => Some("input(default = \"..\")"),
        _ => None,
    }
}

/// The first setting that a choice among variants does not have.
fn setting_without_choice(
    field_attr: &FieldAttrs,
    validate: &ValidateAttrs,
) -> Option<&'static str> {
    [
        (field_attr.hint.is_some(), "display(hint = ..)"),
        (
            field_attr
                .widget
                .is_some_and(|widget| !matches!(widget, PropertyWidget::Auto)),
            "display(widget = ..)",
        ),
        (validate.unique, "validate(unique)"),
        (validate.unique_by.is_some(), "validate(unique_by(..))"),
        (validate.each.is_some(), "validate(each(..))"),
        (validate.file.is_some(), "validate(file(..))"),
    ]
    .into_iter()
    .find_map(|(present, name)| present.then_some(name))
}

/// Expression-policy stage: apply `input(expressions = ..)`. Infallible.
fn apply_expression_policy(
    property_builder: TokenStream2,
    field_attr: &FieldAttrs,
    crate_path: &TokenStream2,
) -> TokenStream2 {
    let mode = match field_attr.expressions {
        None => return property_builder,
        Some(PropertyExpressionMode::Allowed) => quote! { Allowed },
        Some(PropertyExpressionMode::Forbidden) => quote! { Forbidden },
        Some(PropertyExpressionMode::Required) => quote! { Required },
    };
    quote! { #property_builder.expression_mode(#crate_path::ExpressionMode::#mode) }
}

/// Validation stage: layer the required-mark, item/length/range rules, and the
/// pattern/url/email rules onto the builder. The trailing `?` in the quoted
/// pattern tokens is generated-code fallibility inside the emitted property
/// builder, not macro control flow. Infallible.
fn apply_validation_decorators(
    property_builder: TokenStream2,
    field_attr: &FieldAttrs,
    validate: &ValidateAttrs,
    inner: &FieldKind,
    shape: FieldShape,
    required: bool,
    crate_path: &TokenStream2,
) -> TokenStream2 {
    let mut property_builder = property_builder;
    // Required: mark when `input(required)` or the Rust type is not Option.
    if required {
        property_builder = quote! { #property_builder.required() };
    }

    // A list states its counts itself; a select with several answers has rules.
    for (name, count) in [
        ("min_items", validate.min_items),
        ("max_items", validate.max_items),
    ] {
        let Some(count) = count.map(Literal::u32_unsuffixed) else {
            continue;
        };
        let name = Ident::new(name, Span::call_site());
        property_builder = match shape {
            FieldShape::OfType => quote! { #property_builder.#name(#count) },
            FieldShape::Select => quote! {
                #property_builder.with_rule(#crate_path::Rule::#name(#count))
            },
        };
    }
    if validate.unique {
        property_builder = quote! { #property_builder.unique() };
    }
    if let Some(key) = &validate.unique_by {
        property_builder = quote! {
            #property_builder.with_rule(#crate_path::Rule::unique_by(#key).map_err(|error| {
                #crate_path::ValidationError::builder("schema.invalid_unique_by")
                    .message("unique_by key is invalid")
                    .source(error)
                    .build()
            })?)
        };
    }

    // Length rules apply to String / Secret.
    if let Some(min) = validate.min_length {
        property_builder =
            quote! { #property_builder.with_rule(#crate_path::Rule::min_length(#min)) };
    }
    if let Some(max) = validate.max_length {
        property_builder =
            quote! { #property_builder.with_rule(#crate_path::Rule::max_length(#max)) };
    }

    if let Some(max) = validate.max_bytes {
        property_builder =
            quote! { #property_builder.with_rule(#crate_path::Rule::max_bytes(#max)) };
    }

    if let Some(format) = &validate.format {
        let format = quote! { #crate_path::TextFormat::#format };
        // Only a plain text has inputs to choose from.
        property_builder = if field_attr.secret {
            quote! { #property_builder.with_rule(#crate_path::Rule::format(#format)) }
        } else {
            quote! { #property_builder.format(#format) }
        };
    }

    // Range rules apply to Number.
    if let Some(min) = validate.min
        && matches!(
            inner,
            FieldKind::IntegerNumber(_) | FieldKind::FloatNumber(_)
        )
    {
        property_builder = quote! { #property_builder.min(#min) };
    }
    if let Some(max) = validate.max
        && matches!(
            inner,
            FieldKind::IntegerNumber(_) | FieldKind::FloatNumber(_)
        )
    {
        property_builder = match max {
            RangeUpperBound::Included(max) => quote! { #property_builder.max(#max) },
            RangeUpperBound::Excluded(max) => {
                quote! { #property_builder.with_rule(#crate_path::Rule::less_than(#max)) }
            },
        };
    }

    if let Some(pattern) = &validate.pattern
        && (field_attr.secret || matches!(inner, FieldKind::String))
    {
        property_builder = quote! {
            #property_builder.with_rule(#crate_path::Rule::pattern(#pattern).map_err(|error| {
                #crate_path::ValidationError::builder("schema.invalid_pattern")
                    .message("field pattern is invalid")
                    .source(error)
                    .build()
            })?)
        };
    }
    if validate.url && (field_attr.secret || matches!(inner, FieldKind::String)) {
        property_builder = quote! { #property_builder.with_rule(#crate_path::Rule::url()) };
    }
    if validate.email && (field_attr.secret || matches!(inner, FieldKind::String)) {
        property_builder = quote! { #property_builder.with_rule(#crate_path::Rule::email()) };
    }
    property_builder
}

/// Condition stage: lower `visible_when` and `required_when` against the
/// record's own fields.
fn apply_conditions(
    property_builder: TokenStream2,
    field_attr: &FieldAttrs,
    conditions: &FieldConditionScope<'_>,
) -> syn::Result<TokenStream2> {
    let mut property_builder = property_builder;
    if let Some(condition) = &field_attr.visible_when {
        let rule = conditions.lower(condition)?;
        property_builder = quote! { #property_builder.visible_when(#rule) };
    }
    if let Some(condition) = &field_attr.required_when {
        let rule = conditions.lower(condition)?;
        property_builder = quote! { #property_builder.required_when(#rule) };
    }
    Ok(property_builder)
}

/// Dependency stage: name the fields of the same record a source reads.
fn apply_dependencies(
    property_builder: TokenStream2,
    field_name: &Ident,
    field_attr: &FieldAttrs,
    scope: &FieldConditionScope<'_>,
    crate_path: &TokenStream2,
) -> syn::Result<TokenStream2> {
    let mut property_builder = property_builder;
    for dependency in field_attr
        .source()
        .into_iter()
        .flat_map(|source| &source.depends_on)
    {
        if dependency == field_name {
            return Err(syn::Error::new_spanned(
                dependency,
                "the source of a field cannot depend on the field itself",
            ));
        }
        let key = scope.key(dependency)?;
        property_builder = quote! {
            #property_builder.depends_on(
                #crate_path::FieldPath::root().join(#crate_path::FieldKey::new(#key)?)
            )
        };
    }
    Ok(property_builder)
}

/// Alias stage: chain the field's read-aliases.
/// The trailing `?` in the quoted tokens is generated-code fallibility inside
/// the emitted property constructor, not macro control flow. Infallible.
fn apply_alias_decorators(property_builder: TokenStream2, read_aliases: &[String]) -> TokenStream2 {
    let mut property_builder = property_builder;
    for alias in read_aliases {
        property_builder = quote! {
            #property_builder.read_alias(#alias)?
        };
    }
    property_builder
}

/// Base property construction: match the field's leaf kind to the initial property
/// builder tokens, before decoration attributes and validation rules are layered on.
fn base_property_expr(
    key: &TokenStream2,
    FieldContext {
        name: field_name,
        key: key_str,
        ..
    }: FieldContext<'_>,
    inner: &FieldKind,
    field_attr: &FieldAttrs,
    validate: &ValidateAttrs,
    nested: &Nested<'_>,
    crate_path: &TokenStream2,
) -> syn::Result<TokenStream2> {
    if let Some(options) = &field_attr.options {
        let source = &options.source;
        let (value, multiple) = match inner {
            FieldKind::List(item) => (&**item, Some(quote! { .multiple() })),
            value => (value, None),
        };
        let value_type = if matches!(value, FieldKind::IntegerNumber(_)) {
            quote! { Integer }
        } else {
            quote! { String }
        };
        // The options are suggestions for a plain value, so the field keeps
        // that value's expression policy, not the one of a closed select.
        return Ok(quote! {
            #crate_path::Property::select(#key)
                .source::<#source>()
                .value_type(#crate_path::ScalarKind::#value_type)
                #multiple
                .expression_mode(#crate_path::ExpressionMode::Allowed)
        });
    }
    if let Some(fields) = &field_attr.fields {
        let source = &fields.source;
        return Ok(quote! { #crate_path::Property::dynamic(#key).source::<#source>() });
    }
    // A secret property's Rust leaf type is checked below against the explicit
    // `SecretInput` contract. Both String and user-defined wrappers map to the
    // schema's string-shaped Secret field.
    Ok(match inner {
        FieldKind::String | FieldKind::UserDefined(_) if field_attr.secret => quote! {
            #crate_path::Property::secret(#key)
        },
        FieldKind::String => quote! {
            #crate_path::Property::string(#key)
        },
        FieldKind::Boolean => quote! {
            #crate_path::Property::boolean(#key)
        },
        FieldKind::IntegerNumber(ty) => integer_field_expr(ty, key, crate_path),
        FieldKind::FloatNumber(ty) => float_field_expr(ty, key, crate_path),
        FieldKind::List(item_kind) => {
            let multiline = matches!(field_attr.widget, Some(PropertyWidget::Textarea));
            list_field_expr(
                field_name, key_str, item_kind, validate, nested, multiline, crate_path,
            )?
        },
        FieldKind::Optional(_) | FieldKind::Patch(_) => {
            // Cannot nest `Option<Option<T>>`; classify already flattened one layer.
            return Err(syn::Error::new_spanned(
                field_name,
                "nested `Option<Option<..>>` is not supported",
            ));
        },
        FieldKind::UserDefined(_) => {
            let binding = &nested.binding;
            quote! { #binding }
        },
        FieldKind::UnsupportedInteger(name) => {
            return Err(syn::Error::new_spanned(
                field_name,
                format!(
                    "#[derive(Schema)]: integer type `{name}` is not yet supported \
                     because `serde_json::Number` only round-trips through `i64`/`u64`. \
                     Use a narrower integer type (`i8`..`i64`, `u8`..`u64`) or wrap \
                     the value in a newtype that implements `HasSchema` manually."
                ),
            ));
        },
    })
}

/// Presentation stage: apply the display-only decorators `label`, `description`,
/// and `placeholder`, in the fixed pipeline order. Infallible — these are
/// verbatim pass-through builder calls with no validation.
fn apply_presentation_decorators(
    property_builder: TokenStream2,
    field_attr: &FieldAttrs,
) -> TokenStream2 {
    let mut property_builder = property_builder;
    if let Some(label) = &field_attr.label {
        property_builder = quote! { #property_builder.label(#label) };
    }
    if let Some(desc) = &field_attr.description {
        property_builder = quote! { #property_builder.description(#desc) };
    }
    if let Some(placeholder) = &field_attr.placeholder {
        property_builder = quote! { #property_builder.placeholder(#placeholder) };
    }
    property_builder
}

fn apply_property_widget(
    property_builder: TokenStream2,
    widget: PropertyWidget,
    inner: &FieldKind,
    shape: FieldShape,
    secret: bool,
    field_name: &Ident,
    crate_path: &TokenStream2,
) -> syn::Result<TokenStream2> {
    let unsupported = |message: &str| syn::Error::new_spanned(field_name, message);
    let select = shape == FieldShape::Select;
    match widget {
        PropertyWidget::Auto => Ok(property_builder),
        PropertyWidget::Radio if select && matches!(inner, FieldKind::List(_)) => Err(unsupported(
            "`display(widget = radio)` takes one answer, and a `Vec` holds several; use `select`",
        )),
        PropertyWidget::Select if select => {
            Ok(quote! { #property_builder.widget(#crate_path::SelectWidget::Dropdown) })
        },
        PropertyWidget::Radio if select => {
            Ok(quote! { #property_builder.widget(#crate_path::SelectWidget::Radio) })
        },
        _ if select => Err(unsupported(
            "a field with options takes only `display(widget = select|radio)`",
        )),
        PropertyWidget::Text if matches!(inner, FieldKind::String) && !secret => {
            Ok(quote! { #property_builder.widget(#crate_path::StringWidget::Plain) })
        },
        PropertyWidget::Textarea if secret => {
            Ok(quote! { #property_builder.widget(#crate_path::SecretWidget::Multiline) })
        },
        PropertyWidget::Textarea if matches!(inner, FieldKind::String) => {
            Ok(quote! { #property_builder.widget(#crate_path::StringWidget::Multiline) })
        },
        // Each item has the several lines, see `list_field_expr`.
        PropertyWidget::Textarea if is_text_list(inner) => Ok(property_builder),
        PropertyWidget::Password if secret => {
            Ok(quote! { #property_builder.widget(#crate_path::SecretWidget::Plain) })
        },
        PropertyWidget::Number
            if matches!(
                inner,
                FieldKind::IntegerNumber(_) | FieldKind::FloatNumber(_)
            ) =>
        {
            Ok(quote! { #property_builder.widget(#crate_path::NumberWidget::Plain) })
        },
        PropertyWidget::Checkbox if matches!(inner, FieldKind::Boolean) => {
            Ok(quote! { #property_builder.widget(#crate_path::BooleanWidget::Checkbox) })
        },
        PropertyWidget::Radio if matches!(inner, FieldKind::Boolean) => {
            Ok(quote! { #property_builder.widget(#crate_path::BooleanWidget::Radio) })
        },
        PropertyWidget::List if matches!(inner, FieldKind::List(_)) => {
            Ok(quote! { #property_builder.widget(#crate_path::ListWidget::Plain) })
        },
        PropertyWidget::KeyValue if matches!(inner, FieldKind::List(_)) => {
            Ok(quote! { #property_builder.widget(#crate_path::ListWidget::KeyValue) })
        },
        PropertyWidget::Text => Err(unsupported(
            "`display(widget = text)` applies only to non-secret text properties",
        )),
        PropertyWidget::Textarea => Err(unsupported(
            "`display(widget = textarea)` applies only to text and secret properties, and to a \
             `Vec` of texts",
        )),
        PropertyWidget::Password => Err(unsupported(
            "`display(widget = password)` is presentation only; add `input(secret)` to protect the property",
        )),
        PropertyWidget::Number => Err(unsupported(
            "`display(widget = number)` applies only to integer or number properties",
        )),
        PropertyWidget::Checkbox => Err(unsupported(
            "`display(widget = checkbox)` applies only to boolean properties",
        )),
        PropertyWidget::Select | PropertyWidget::Radio => Err(unsupported(
            "`display(widget = select)` applies only to a type with `#[derive(EnumSelect)]` or a \
             field with `options(..)`, and `radio` also to a boolean property",
        )),
        PropertyWidget::Object => Err(unsupported(
            "`display(widget = object)` requires nested-object widget storage and is not implemented by this derive yet",
        )),
        PropertyWidget::List | PropertyWidget::KeyValue => Err(unsupported(
            "`display(widget = list|key_value)` applies only to list properties",
        )),
    }
}

/// Whether the value is a list of plain texts.
fn is_text_list(kind: &FieldKind) -> bool {
    matches!(kind, FieldKind::List(item) if matches!(**item, FieldKind::String))
}

/// Default stage: apply `input(default = ..)`, a literal lowered per the field
/// kind.
fn apply_default_decorator(
    property_builder: TokenStream2,
    field_attr: &FieldAttrs,
    inner: &FieldKind,
    field_name: &Ident,
    crate_path: &TokenStream2,
) -> syn::Result<TokenStream2> {
    let mut property_builder = property_builder;
    if let Some(default) = &field_attr.default {
        if matches!(default, DefaultLit::Null) {
            property_builder = quote! { #property_builder.default(#crate_path::__private::serde_json::Value::Null) };
        } else {
            let default_tokens = default_lit_tokens(default, inner, field_name, crate_path)?;
            property_builder = quote! { #property_builder.default(#default_tokens) };
        }
    }
    Ok(property_builder)
}

/// Display stage: apply the `hint`, `group`, `hidden` and `widget` decorators, in
/// the fixed pipeline order.
fn apply_display_decorators(
    property_builder: TokenStream2,
    field_attr: &FieldAttrs,
    inner: &FieldKind,
    shape: FieldShape,
    field_name: &Ident,
    crate_path: &TokenStream2,
) -> syn::Result<TokenStream2> {
    let mut property_builder = property_builder;
    if let Some(hint) = &field_attr.hint {
        if shape == FieldShape::Select {
            return Err(syn::Error::new_spanned(
                field_name,
                "`display(hint = ..)` describes a text input, not a field with options",
            ));
        }
        let hint_ident = input_hint_ident(hint, field_name)?;
        property_builder = quote! { #property_builder.hint(#crate_path::InputHint::#hint_ident) };
    }
    if let Some(group) = &field_attr.group {
        property_builder = quote! { #property_builder.group(#group) };
    }
    if field_attr.hidden {
        property_builder = quote! { #property_builder.visible(#crate_path::VisibilityMode::Never) };
    }
    if let Some(widget) = field_attr.widget {
        property_builder = apply_property_widget(
            property_builder,
            widget,
            inner,
            shape,
            field_attr.secret,
            field_name,
            crate_path,
        )?;
    }
    Ok(property_builder)
}

fn ensure_value_rule_applicability(
    field_name: &Ident,
    kind: &FieldKind,
    field: &FieldAttrs,
    validate: &ValidateAttrs,
) -> syn::Result<()> {
    let text = field.secret || matches!(kind, FieldKind::String);
    let value = match kind {
        FieldKind::List(item) => item,
        other => other,
    };
    let numeric = matches!(
        kind,
        FieldKind::IntegerNumber(_) | FieldKind::FloatNumber(_)
    );
    for (invalid, message) in [
        (
            (validate.min_items.is_some()
                || validate.max_items.is_some()
                || validate.unique
                || validate.unique_by.is_some())
                && !matches!(kind, FieldKind::List(_)),
            "items/unique validation applies only to list properties",
        ),
        (
            (validate.min_length.is_some() || validate.max_length.is_some()) && !text,
            "length/non_empty validation applies only to string or secret-string properties",
        ),
        (
            validate.max_bytes.is_some() && !text,
            "max_bytes validation applies only to string or secret-string properties",
        ),
        (
            validate.format.is_some() && !text,
            "format validation applies only to string or secret-string properties; a date type has \
             its format already",
        ),
        (
            validate.each.is_some()
                && (field.options.is_some() || !matches!(kind, FieldKind::List(_))),
            "each validation applies only to list properties",
        ),
        (
            (validate.min.is_some() || validate.max.is_some()) && !numeric,
            "range validation applies only to numeric properties",
        ),
        (
            (validate.pattern.is_some() || validate.url || validate.email) && !text,
            "pattern/url/email validation applies only to string or secret-string properties",
        ),
        (
            validate.file.is_some()
                && (field.secret
                    || field.fields.is_some()
                    || !matches!(value, FieldKind::UserDefined(_))),
            "file validation applies only to `File` properties and lists of them",
        ),
    ] {
        if invalid {
            return Err(syn::Error::new_spanned(field_name, message));
        }
    }
    if let (Some(each), FieldKind::List(item)) = (&validate.each, kind) {
        ensure_value_rule_applicability(field_name, item, &FieldAttrs::default(), each)?;
    }
    Ok(())
}

/// `options(source = ..)` turns a plain value into a select, so only what a
/// select understands may accompany it.
fn ensure_options_applicability(
    field_name: &Ident,
    inner: &FieldKind,
    field_attr: &FieldAttrs,
    validate: &ValidateAttrs,
) -> syn::Result<()> {
    let value = match inner {
        FieldKind::List(item) => item,
        other => other,
    };
    if field_attr.secret {
        return Err(syn::Error::new_spanned(
            field_name,
            "`options(..)` cannot be combined with `input(secret)`: an option list is public",
        ));
    }
    if !matches!(value, FieldKind::String | FieldKind::IntegerNumber(_)) {
        return Err(syn::Error::new_spanned(
            field_name,
            "`options(..)` applies to string and integer fields, and to `Option` or `Vec` of one",
        ));
    }
    let ValidateAttrs {
        required: _,
        min_length: None,
        max_length: None,
        min_items: None,
        max_items: None,
        unique: false,
        unique_by: None,
        min: None,
        max: None,
        pattern: None,
        url: false,
        email: false,
        file: None,
        max_bytes: None,
        format: None,
        each: None,
    } = validate
    else {
        return Err(syn::Error::new_spanned(
            field_name,
            "a field with `options(..)` supports only `input(required)`; other rules describe a \
             value the user types",
        ));
    };
    Ok(())
}

/// `fields(source = ..)` declares an open record, so the type has to hold keys
/// nobody knows at compile time. Rules that describe other values are refused by
/// [`ensure_value_rule_applicability`].
fn ensure_fields_applicability(
    field_name: &Ident,
    inner: &FieldKind,
    field_attr: &FieldAttrs,
) -> syn::Result<()> {
    if field_attr.options.is_some() {
        return Err(syn::Error::new_spanned(
            field_name,
            "`fields(..)` describes a record and cannot be combined with a list of options",
        ));
    }
    if field_attr.secret {
        return Err(syn::Error::new_spanned(
            field_name,
            "`fields(..)` cannot be combined with `input(secret)`: only a declared field protects \
             a secret",
        ));
    }
    if field_attr.widget.is_some() || field_attr.hint.is_some() {
        return Err(syn::Error::new_spanned(
            field_name,
            "a field with `fields(..)` has no `widget` or `hint`: its source describes the inputs",
        ));
    }
    if !matches!(inner, FieldKind::UserDefined(_)) {
        return Err(syn::Error::new_spanned(
            field_name,
            "`fields(..)` applies to a map with string keys, such as \
             `serde_json::Map<String, Value>`, and to `Option` of one",
        ));
    }
    Ok(())
}

/// The attribute-compatibility gauntlet: every early-return pairing/exclusivity check
/// on one field's settings, run before any field expression is built.
fn ensure_field_attr_combinations(
    field_name: &Ident,
    kind: &FieldKind,
    field_attr: &FieldAttrs,
    validate: &ValidateAttrs,
) -> syn::Result<()> {
    let inner = kind.inner();

    if matches!(field_attr.default, Some(DefaultLit::Null))
        && !matches!(kind, FieldKind::Optional(_))
    {
        return Err(syn::Error::new_spanned(
            field_name,
            "null default requires an Option<T> field",
        ));
    }
    if matches!(field_attr.default, Some(DefaultLit::EmptyArray))
        && !matches!(inner, FieldKind::List(_))
    {
        return Err(syn::Error::new_spanned(
            field_name,
            "[] default requires a Vec<T> field",
        ));
    }

    if field_attr.hidden && field_attr.visible_when.is_some() {
        return Err(syn::Error::new_spanned(
            field_name,
            "`display(hidden)` conflicts with `display(visible_when(..))`",
        ));
    }
    if validate.required && field_attr.required_when.is_some() {
        return Err(syn::Error::new_spanned(
            field_name,
            "`input(required)` conflicts with `input(required_when(..))`",
        ));
    }
    if validate.required && field_attr.visible_when.is_some() {
        return Err(syn::Error::new_spanned(
            field_name,
            "a field that is always required cannot be hidden by `visible_when(..)`: a hidden \
             field is still validated; use `required_when(..)` with the same condition",
        ));
    }
    if (field_attr.visible_when.is_some() || field_attr.required_when.is_some())
        && !kind.is_optional()
    {
        return Err(syn::Error::new_spanned(
            field_name,
            "`visible_when(..)` and `required_when(..)` require an `Option<T>` or `Patch<T>` field: the \
             value is absent while the condition does not hold",
        ));
    }

    if field_attr.options.is_some() {
        ensure_options_applicability(field_name, inner, field_attr, validate)?;
    }
    if field_attr.fields.is_some() {
        ensure_fields_applicability(field_name, inner, field_attr)?;
    }
    if field_attr.secret && field_attr.default.is_some() {
        return Err(syn::Error::new_spanned(
            field_name,
            "`input(default = ..)` on a secret field hard-codes plaintext into the schema; \
             configure the value via the credential setup form instead",
        ));
    }
    if field_attr.secret && !matches!(inner, FieldKind::String | FieldKind::UserDefined(_)) {
        return Err(syn::Error::new_spanned(
            field_name,
            "`input(secret)` requires a string-like type implementing `SecretInput`, or `Option` of one",
        ));
    }

    ensure_value_rule_applicability(field_name, inner, field_attr, validate)?;

    Ok(())
}

fn integer_field_expr(ty: &Type, key: &TokenStream2, crate_path: &TokenStream2) -> TokenStream2 {
    quote! {
        #crate_path::Property::integer(#key).min(<#ty>::MIN).max(<#ty>::MAX)
    }
}

fn float_field_expr(ty: &Type, key: &TokenStream2, crate_path: &TokenStream2) -> TokenStream2 {
    let bounds = [quote! { MIN }, quote! { MAX }].map(|bound| quote! {
        #crate_path::__private::serde_json::Number::from_f64(::core::primitive::f64::from(<#ty>::#bound))
            .ok_or_else(|| #crate_path::ValidationError::builder("schema.invalid_numeric_bound")
                .message("primitive floating-point bound must be finite")
                .build())?
    });
    let [minimum, maximum] = bounds;
    quote! { #crate_path::Property::number(#key).min(#minimum).max(#maximum) }
}

fn list_field_expr(
    field_name: &Ident,
    key_str: &str,
    item_kind: &FieldKind,
    validate: &ValidateAttrs,
    nested: &Nested<'_>,
    multiline: bool,
    crate_path: &TokenStream2,
) -> syn::Result<TokenStream2> {
    let item_key_str = format!("{key_str}_item");
    // The item key derives from an already-valid field key; re-check it because
    // the `_item` suffix can push a near-limit key past the 64-char bound.
    check_field_key(&item_key_str, field_name.span())?;
    let key = quote! {
        #crate_path::FieldKey::new(#key_str)?
    };
    let item_key = quote! {
        #crate_path::FieldKey::new(#item_key_str)?
    };
    let item_expr = match item_kind {
        FieldKind::String => {
            let multiline =
                multiline.then(|| quote! { .widget(#crate_path::StringWidget::Multiline) });
            quote! { #crate_path::Property::string(#item_key) #multiline }
        },
        FieldKind::Boolean => quote! { #crate_path::Property::boolean(#item_key) },
        FieldKind::IntegerNumber(ty) => integer_field_expr(ty, &item_key, crate_path),
        FieldKind::FloatNumber(ty) => float_field_expr(ty, &item_key, crate_path),
        FieldKind::UserDefined(ty) => {
            let binding = &nested.binding;
            let item = nested_field_expr(
                ty,
                &item_key,
                nested,
                &quote! { #binding.into_property() },
                NestedPosition::ItemOf(&key),
                crate_path,
            );
            return Ok(quote! { #crate_path::Property::list(#key).item(#item) });
        },
        FieldKind::List(_) | FieldKind::Optional(_) | FieldKind::Patch(_) => {
            return Err(syn::Error::new_spanned(
                field_name,
                "nested `Vec<Vec<..>>` or `Vec<Option<..>>` are not supported yet",
            ));
        },
        FieldKind::UnsupportedInteger(name) => {
            return Err(syn::Error::new_spanned(
                field_name,
                format!(
                    "#[derive(Schema)]: `Vec<{name}>` is not supported because \
                     `{name}` does not round-trip through `serde_json::Number`."
                ),
            ));
        },
    };
    let item_expr = match &validate.each {
        Some(each) => apply_validation_decorators(
            item_expr,
            &FieldAttrs::default(),
            each,
            item_kind,
            FieldShape::OfType,
            false,
            crate_path,
        ),
        None => item_expr,
    };
    Ok(quote! {
        #crate_path::Property::list(#key).item(#item_expr.into_property())
    })
}

/// Emit the correct `serde_json::Value` constructor for a typed default,
/// rejecting combinations that would ship a wrong-typed default (e.g.
/// `default = "42"` on a `bool` field).
fn default_lit_tokens(
    lit: &DefaultLit,
    inner: &FieldKind,
    field_name: &Ident,
    crate_path: &TokenStream2,
) -> syn::Result<TokenStream2> {
    let mismatch = |expected: &str, got: &str| {
        syn::Error::new_spanned(
            field_name,
            format!("`input(default = ..)`: field expects {expected}, got {got}"),
        )
    };
    match (inner, lit) {
        (FieldKind::List(_), DefaultLit::EmptyArray) => Ok(quote! {
            #crate_path::__private::serde_json::Value::Array(::std::vec::Vec::new())
        }),
        // String-ish targets accept only string defaults.
        (FieldKind::String, DefaultLit::Str(s)) => Ok(quote! {
            #crate_path::__private::serde_json::Value::String(#s.to_owned())
        }),
        (FieldKind::String, _) => Err(mismatch("a string literal", "non-string literal")),

        // Integer targets accept integer defaults.
        (FieldKind::IntegerNumber(_), DefaultLit::Int(i)) => Ok(quote! {
            #crate_path::__private::serde_json::Value::Number(
                #crate_path::__private::serde_json::Number::from(#i)
            )
        }),
        (FieldKind::IntegerNumber(_), _) => {
            Err(mismatch("an integer literal", "non-integer literal"))
        },

        // Float targets accept both integer (coerced) and float literals.
        (FieldKind::FloatNumber(_), DefaultLit::Float(f)) => {
            // Reject non-finite defaults at EXPANSION time. A float literal can
            // overflow to infinity (e.g. `1e400` parses to `f64::INFINITY`), and
            // `serde_json::Number::from_f64` returns `None` for NaN/±inf — so
            // emitting a runtime `.expect()` would panic in the consuming crate.
            // Surface it as a spanned compile error instead (never panic in
            // generated code).
            if !f.is_finite() {
                return Err(syn::Error::new_spanned(
                    field_name,
                    "`input(default = ..)`: a float default must be finite (NaN / infinity are not valid JSON numbers)",
                ));
            }
            // `Value::from(f64)` yields `Value::Number` for a finite value (and
            // is itself non-panicking — it maps non-finite to `Null`).
            Ok(quote! {
                #crate_path::__private::serde_json::Value::from(#f)
            })
        },
        (FieldKind::FloatNumber(_), DefaultLit::Int(i)) => Ok(quote! {
            #crate_path::__private::serde_json::Value::Number(
                #crate_path::__private::serde_json::Number::from(#i)
            )
        }),
        (FieldKind::FloatNumber(_), _) => Err(mismatch("a numeric literal", "non-numeric literal")),

        (FieldKind::Boolean, DefaultLit::Bool(b)) => Ok(quote! {
            #crate_path::__private::serde_json::Value::Bool(#b)
        }),
        (FieldKind::Boolean, _) => Err(mismatch("a bool literal", "non-bool literal")),

        // The value of a variant; construction checks that the enum has it.
        (FieldKind::UserDefined(_), DefaultLit::Str(s)) => Ok(quote! {
            #crate_path::__private::serde_json::Value::String(#s.to_owned())
        }),

        // Other defaults of a container need a JSON literal, which the attribute
        // does not have.
        _ => Err(syn::Error::new_spanned(
            field_name,
            "`input(default = ..)` takes a literal on a string, number, boolean or enum field, `[]` \
             on `Vec<T>` and `null` on `Option<T>`",
        )),
    }
}

/// Map the `display(hint = "...")` string to the corresponding `InputHint` variant.
fn input_hint_ident(hint: &str, span_source: &Ident) -> syn::Result<Ident> {
    let variant = match hint {
        "text" => "Text",
        "url" => "Url",
        "email" => "Email",
        "password" => "Password",
        "phone" | "tel" => "Phone",
        "ip" => "Ip",
        "regex" => "Regex",
        "markdown" => "Markdown",
        "cron" => "Cron",
        "date" => "Date",
        "date_time" | "datetime" => "DateTime",
        "time" => "Time",
        "color" => "Color",
        "duration" => "Duration",
        "uuid" => "Uuid",
        other => {
            return Err(syn::Error::new(
                span_source.span(),
                format!(
                    "unknown `display(hint = \"{other}\")`; expected one of: \
                     text, url, email, password, phone, ip, regex, markdown, cron, \
                     date, date_time, time, color, duration, uuid"
                ),
            ));
        },
    };
    Ok(Ident::new(variant, span_source.span()))
}

#[cfg(test)]
#[path = "derive_schema_property_contract_tests.rs"]
mod property_contract_tests;

#[cfg(test)]
#[path = "derive_schema_refusal_tests.rs"]
mod refusal_tests;
