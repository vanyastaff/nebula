//! Parsed `#[action(...)]` attributes for the Variant A `#[derive(Action)]`.

use nebula_macro_support::attrs;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{Ident, Result, Type};

/// Parsed action container attributes (Variant A.
#[derive(Debug, Clone)]
pub(crate) struct ActionAttrs {
    /// Unique key (e.g. `"http.request"`).
    pub key: String,
    /// Human-readable name.
    pub name: String,
    /// Short description.
    pub description: String,
    /// Complete checked SemVer, including prerelease and build metadata.
    pub version: semver::Version,
    /// Required `Self::Input` type.
    pub input: Type,
    /// Required `Self::Output` type.
    pub output: Type,
    /// The author explicitly attests that the action performs no external
    /// business effects (`#[action(read_only)]`).
    pub read_only: bool,
    /// The path of a function that returns the upgrades from older versions.
    pub upgrades: Option<Type>,
}

/// The pre-0.22.0 spelling of the `read_only` flag, refused with a hint.
const RENAMED_READ_ONLY: &str = "no_external_effects";

impl ActionAttrs {
    /// Parse from `#[action(...)]` attribute args.
    pub(crate) fn parse(
        attr_args: &attrs::AttrArgs,
        struct_name: &Ident,
        description_fallback: Option<String>,
    ) -> Result<Self> {
        // Validate that all keys present are recognised. This produces clean
        // diagnostics for misspelled attribute names so authors get a hint
        // pointing at the bad key instead of a confusing parse error far
        // downstream.
        const ALLOWED: &[&str] = &[
            "key",
            "name",
            "description",
            "version",
            "input",
            "output",
            "read_only",
            "upgrades",
        ];
        for item in &attr_args.items {
            let key = match item {
                attrs::AttrItem::KeyValue { key, .. }
                | attrs::AttrItem::Flag(key)
                | attrs::AttrItem::List { key, .. } => key,
            };
            if key == RENAMED_READ_ONLY {
                return Err(syn::Error::new_spanned(
                    key,
                    "`no_external_effects` was renamed to `read_only`; \
                     write `#[action(read_only)]`",
                ));
            }
            if !ALLOWED.iter().any(|allowed| key == allowed) {
                return Err(syn::Error::new_spanned(
                    key,
                    format!(
                        "unknown attribute `{key}` in #[action(...)] \
                         — allowed keys: {}",
                        ALLOWED.join(", "),
                    ),
                ));
            }
            if key == "read_only" && !matches!(item, attrs::AttrItem::Flag(_)) {
                return Err(syn::Error::new_spanned(
                    key,
                    "`read_only` is a flag; write it without `= ...`",
                ));
            }
            if key == "upgrades" && !matches!(item, attrs::AttrItem::KeyValue { .. }) {
                return Err(syn::Error::new_spanned(
                    key,
                    "`upgrades` names a function; write `upgrades = path::to::function`",
                ));
            }
        }

        let key = attr_args.require_string("key", struct_name)?;
        let name = attr_args
            .get_string("name")
            .unwrap_or_else(|| struct_name.to_string());

        let description = attr_args
            .get_string("description")
            .or(description_fallback)
            .filter(|s| !s.is_empty())
            .unwrap_or_default();

        let version_str = attr_args
            .get_string("version")
            .unwrap_or_else(|| "0.1.0".to_string());
        let version = parse_version(&version_str)?;

        let input = attr_args.get_type("input")?.ok_or_else(|| {
            syn::Error::new_spanned(
                struct_name,
                "missing required attribute `input = SomeType` \
                 — Variant A requires Self::Input to be specified",
            )
        })?;
        let output = attr_args.get_type("output")?.ok_or_else(|| {
            syn::Error::new_spanned(
                struct_name,
                "missing required attribute `output = SomeType` \
                 — Variant A requires Self::Output to be specified",
            )
        })?;
        let read_only = attr_args.has_flag("read_only");

        Ok(Self {
            key,
            name,
            description,
            version,
            input,
            output,
            read_only,
            upgrades: attr_args.get_type("upgrades")?,
        })
    }

    /// Generate the `const KEY` item and its definition-site validity check.
    ///
    /// The check is a non-generic `const _` item, so `cargo check` and an
    /// editor report an invalid literal where the action is declared.
    pub(crate) fn key_items(&self) -> (TokenStream2, TokenStream2) {
        let key = &self.key;
        (
            quote! { const KEY: &'static str = #key; },
            quote! {
                const _: () = ::core::assert!(
                    ::nebula_core::ActionKey::is_valid_key_const(#key),
                    "invalid action key literal"
                );
            },
        )
    }

    /// Generate the keyless `ActionMetadata` initialization expression.
    pub(crate) fn metadata_init_expr(&self) -> TokenStream2 {
        let name = &self.name;
        let description = &self.description;
        let version = self.version.to_string();
        let effect_contract = self.read_only.then(|| {
            quote! {
                .with_effect_contract(
                    ::nebula_action::ActionEffectContract::ReadOnly
                )
            }
        });

        let upgrades = self
            .upgrades
            .as_ref()
            .map(|upgrades| quote! { .with_upgrades(#upgrades()) });

        quote! {
            ::nebula_action::ActionMetadata::new(
                ::nebula_action::metadata_name!(#name),
                #description,
            )
                .with_version_literal(#version)
                #effect_contract
                #upgrades
        }
    }
}

/// Parse a `#[action(version = "…")]` string without discarding SemVer fields.
///
/// Accepts both the short `"X.Y"` shape (promoted to `X.Y.0`) and the full
/// semver `"X.Y.Z"` shape, plus any additional pre-release / build metadata
/// that `semver::Version::parse` understands.
fn parse_version(version: &str) -> Result<semver::Version> {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        return Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            "empty version string; expected semver like `1.0` or `1.0.0`",
        ));
    }

    // `semver::Version::parse` requires three components. Promote `X.Y` to
    // `X.Y.0` first so authors can keep writing the shorter form.
    let mut owned_buf;
    let normalized: &str = if trimmed.split('.').take(3).count() < 3
        && !trimmed.contains('-')
        && !trimmed.contains('+')
    {
        owned_buf = trimmed.to_owned();
        // Pad with ".0" until we have at least three dot-separated segments.
        while owned_buf.split('.').take(3).count() < 3 {
            owned_buf.push_str(".0");
        }
        owned_buf.as_str()
    } else {
        trimmed
    };

    let parsed = semver::Version::parse(normalized).map_err(|err| {
        syn::Error::new(
            proc_macro2::Span::call_site(),
            format!(
                "invalid version `{version}`: {err} \
                 — expected semver like `1.0` or `1.0.0`"
            ),
        )
    })?;

    Ok(parsed)
}
