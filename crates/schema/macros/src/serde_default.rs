//! A serde default next to the default of the schema.
//!
//! The schema states the literal, and serde calls a function when the key is
//! absent. If the two differ, the form shows one value and the action gets
//! another, so the generated `schema()` compares them.

use proc_macro2::TokenStream;
use quote::quote;
use syn::Field;

use crate::{
    attrs::{DefaultLit, FieldAttrs, SerdeAttrs, SerdeDefault},
    type_infer::{FieldKind, classify},
};

/// The comparison of the two defaults, if the field has a serde one.
pub(crate) fn agreement(
    field: &Field,
    serde: &SerdeAttrs,
    attributes: &FieldAttrs,
) -> syn::Result<Option<TokenStream>> {
    let Some(default) = &serde.default else {
        return Ok(None);
    };
    if matches!(classify(&field.ty), FieldKind::Patch(_)) {
        return Err(syn::Error::new(
            default.span(),
            "a `Patch<T>` that is left out keeps the old value, so it takes no serde default",
        ));
    }
    let (SerdeDefault::Provider(provider), Some(literal)) = (default, &attributes.default) else {
        return Err(syn::Error::new(
            default.span(),
            "a serde default needs the same value in the schema: \
             #[property(input(default = 5))] #[serde(default = \"five\")], or an Option<T> \
             without either",
        ));
    };
    let schema = crate::crate_path();
    let ty = &field.ty;
    let differs = difference(field, literal)?;
    Ok(Some(quote! {
        let __provided: #ty = #provider();
        if #differs {
            return ::core::result::Result::Err(
                #schema::ValidationError::builder("derive.default_mismatch")
                    .message("the serde default differs from the default of the schema")
                    .build()
                    .into(),
            );
        }
    }))
}

/// Whether `__provided`, a value of the field's type, is not the literal.
fn difference(field: &Field, literal: &DefaultLit) -> syn::Result<TokenStream> {
    let kind = classify(&field.ty);
    let optional = kind.is_optional();
    let spelling = match (kind.inner(), literal) {
        (_, DefaultLit::Null) if optional => return Ok(quote!(__provided.is_some())),
        // An empty list has no element type to compare by.
        (FieldKind::List(_), DefaultLit::EmptyArray) if optional => {
            return Ok(quote!(
                !__provided
                    .as_ref()
                    .is_some_and(|__items| __items.is_empty())
            ));
        },
        (FieldKind::List(_), DefaultLit::EmptyArray) => return Ok(quote!(!__provided.is_empty())),
        (FieldKind::String, DefaultLit::Str(value)) => {
            return Ok(if optional {
                quote!(__provided.as_deref() != ::core::option::Option::Some(#value))
            } else {
                quote!(__provided.as_str() != #value)
            });
        },
        (FieldKind::Boolean, DefaultLit::Bool(value)) => value.to_string(),
        (FieldKind::IntegerNumber(_), DefaultLit::Int(value)) => value.to_string(),
        (FieldKind::FloatNumber(_), DefaultLit::Int(value)) => format!("{value}.0"),
        (FieldKind::FloatNumber(_), DefaultLit::Float(value)) if value.is_finite() => {
            // `Debug` keeps the point or the exponent: `5.0`, `1e300`.
            format!("{value:?}")
        },
        _ => {
            return Err(syn::Error::new_spanned(
                field,
                "a serde default is checked only for a literal of the field's own type, null on \
                 Option<T>, or [] on Vec<T>",
            ));
        },
    };
    let value = syn::parse_str::<syn::Expr>(&spelling)?;
    Ok(if optional {
        quote!(__provided != ::core::option::Option::Some(#value))
    } else {
        quote!(__provided != #value)
    })
}
