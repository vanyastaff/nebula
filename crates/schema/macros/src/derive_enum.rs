//! Implementation of `#[derive(EnumSelect)]`.
//!
//! Generates `HasSelectOptions`, one `nebula_schema::SelectOption` per variant,
//! and `HasSchema`, so that a field of this type is a select without any
//! attribute. Only unit-style enums are supported; the derive rejects variants
//! that carry payloads with a compile error.
//!
//! # Value encoding
//!
//! The value of an option is the one serde reads and writes for the variant: an
//! explicit `#[serde(rename = "..")]` wins, otherwise the enum's
//! `#[serde(rename_all = ..)]` is applied via serde's *exact* variant algorithm
//! (so `rename_all = "snake_case"` turns `HTTPProxy` into `h_t_t_p_proxy`, as
//! serde does), otherwise it is the variant's name. A variant marked
//! `#[serde(skip)]` is omitted; two variants that collapse to the same value are
//! a spanned compile error, and so is a serde option that writes something else
//! than the name.

use std::collections::HashMap;

use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{Data, DataEnum, DeriveInput, Fields, ext::IdentExt};

use crate::{
    attrs::{SerdeAttrs, VariantAttrs},
    derive_enum_union::resolve_variant_key,
    derive_schema::{cached_schema_body, refuse_type_parameters},
};

pub(crate) fn expand(input: DeriveInput) -> syn::Result<TokenStream2> {
    crate::attrs::reject_field_attributes(&input.attrs, "enum-select containers")?;
    refuse_type_parameters(&input.generics, "EnumSelect")?;
    let crate_path = crate::crate_path();
    let ty_name = &input.ident;
    let (impl_g, ty_g, where_g) = input.generics.split_for_impl();

    let variants = match &input.data {
        Data::Enum(DataEnum { variants, .. }) => variants,
        _ => {
            return Err(syn::Error::new_spanned(
                ty_name,
                "#[derive(EnumSelect)] only supports enums",
            ));
        },
    };

    let container_serde = SerdeAttrs::from_attrs(&input.attrs)?;
    if container_serde.tag.is_some()
        || container_serde.content.is_some()
        || container_serde.untagged
    {
        return Err(syn::Error::new_spanned(
            ty_name,
            "the value of an option is the variant's name, which serde writes only for an enum \
             without `tag`, `content` and `untagged`",
        ));
    }
    container_serde.ensure_supported()?;
    let mut option_exprs = Vec::with_capacity(variants.len());
    let mut seen_values = HashMap::with_capacity(variants.len());
    for variant in variants {
        if !matches!(variant.fields, Fields::Unit) {
            return Err(syn::Error::new_spanned(
                variant,
                "#[derive(EnumSelect)] only supports unit variants (no payloads)",
            ));
        }
        let variant_name = &variant.ident;
        let serde = SerdeAttrs::from_attrs(&variant.attrs)?;
        // A variant serde skips can never round-trip, so it is not a catalog option.
        if serde.skip {
            crate::attrs::check_skipped_attributes(&variant.attrs)?;
            continue;
        }
        if !serde.aliases.is_empty() {
            return Err(syn::Error::new_spanned(
                variant_name,
                "an option has one value, so the schema would refuse a #[serde(alias = ..)] that \
                 serde reads; remove the alias or make it the name with #[serde(rename = ..)]",
            ));
        }
        serde.ensure_supported()?;
        let value = resolve_variant_key(variant_name, &serde, container_serde.rename_all);
        if let Some(previous) = seen_values.insert(value.clone(), variant_name.clone()) {
            return Err(syn::Error::new_spanned(
                variant_name,
                format!(
                    "#[derive(EnumSelect)]: variants `{previous}` and `{variant_name}` both map to \
                     the option value `{value}` — rename one variant so its catalog value is unique",
                ),
            ));
        }
        let VariantAttrs { label, description } = VariantAttrs::from_attrs(&variant.attrs, true)?;
        let label = label.unwrap_or_else(|| variant_name.unraw().to_string());
        let description = description.map(|text| quote! { .with_description(#text) });
        option_exprs.push(quote! {
            #crate_path::SelectOption::new(
                #crate_path::__private::serde_json::Value::String(#value.to_owned()),
                #label,
            )
            #description
        });
    }
    if option_exprs.is_empty() {
        return Err(syn::Error::new_spanned(
            ty_name,
            "#[derive(EnumSelect)] needs at least one variant that serde does not skip",
        ));
    }

    let schema = cached_schema_body(
        &ty_name.to_string(),
        quote! {
            #crate_path::__private::choice_schema(
                <Self as #crate_path::HasSelectOptions>::select_options(),
            )
        },
    );
    Ok(quote! {
        #[automatically_derived]
        impl #impl_g #crate_path::HasSelectOptions for #ty_name #ty_g #where_g {
            fn select_options() -> ::std::vec::Vec<#crate_path::SelectOption> {
                ::std::vec![
                    #( #option_exprs ),*
                ]
            }
        }

        #[automatically_derived]
        impl #impl_g #crate_path::HasSchema for #ty_name #ty_g #where_g {
            const CHOICES: ::core::option::Option<
                fn() -> ::std::vec::Vec<#crate_path::SelectOption>,
            > = ::core::option::Option::Some(<Self as #crate_path::HasSelectOptions>::select_options);

            #schema
        }
    })
}
