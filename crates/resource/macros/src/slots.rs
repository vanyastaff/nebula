//! `#[derive(Resource)]` macro implementation — slot model.
//!
//! ## Two-derive pattern
//!
//! Resource authors use two derives:
//!
//! 1. `#[derive(Resource)]` (this macro) — emits the slot plumbing:
//!    - `impl DeclaresDependencies` enumerating `#[credential]` slot fields.
//!    - An inherent `pub fn <field>_slot(&self) -> Option<Arc<...>>` accessor per slot.
//!    - `impl HasCredentialSlots` with the order-sensitive positional fold,
//!      a `declares_credential_slots()` that is `true` iff the struct has at
//!      least one `#[credential]` field, and a `credential_slot_names()`
//!      listing every declared slot key (used by
//!      `Manager::refresh_slot`/`taint_slot`'s unknown-slot validation).
//!    - `impl PinSlots` for the managed call facade: `Pinned = ()` for a
//!      slot-less struct, otherwise a generated `<Name>PinnedSlots` holding
//!      each slot's guard `Arc` loaded once per unit, read through a
//!      `<field>()` accessor (generic structs with slots get none).
//!
//! 2. Hand-written `impl Provider` — the implementor supplies `KEY`, `metadata()`, the three
//!    associated types (`Config`, `Instance`, `Topology`), and lifecycle methods
//!    (`create`, optionally `check`, consuming `destroy`, hooks).
//!
//! The macro **never** emits any `Provider` item, `todo!()`, `KEY`, or
//! `metadata()`. There is no `#[resource(...)]` container attribute.
//!
//! ## Field attributes
//!
//! `#[credential]` / `#[credential(key = "...", purpose = "...", optional)]`
//!
//! The field type must be **exactly** `SlotCell<CredentialGuard<C>>` or the
//! alias `CredentialSlot<C>` (path-tail matching). Any other type is a
//! compile error at the field span naming the two accepted shapes.
//!
//! The `key = "..."` literal is validated at expansion time: invalid keys
//! produce a compile error at the literal span.
//!
//! ## Slot-less structs
//!
//! Deriving on a struct with no `#[credential]` fields is legal. The macro
//! emits empty `DeclaresDependencies` and `HasCredentialSlots { fn
//! credential_slot_epoch → 0, fn declares_credential_slots → false, fn
//! credential_slot_names → &[] }` implementations and `PinSlots { type
//! Pinned = () }`. No accessors are emitted.
//!
//! ## Rejected forms
//!
//! - Enums and unions: compile error at the type identifier span.
//! - Tuple structs with a `#[credential]` field: compile error.
//! - Slot field with wrong type: compile error at the field type.

use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::{format_ident, quote};
use syn::{Data, DeriveInput, parse_macro_input};

use crate::{field_slots, topology_attr};

pub(crate) fn derive(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);

    match expand(input) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

fn expand(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let struct_name = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    // Reject enums and unions at the type ident span.
    let fields = match &input.data {
        Data::Struct(s) => &s.fields,
        Data::Enum(_) => {
            return Err(syn::Error::new_spanned(
                struct_name,
                "#[derive(Resource)] can only be used on structs, not enums",
            ));
        },
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                struct_name,
                "#[derive(Resource)] can only be used on structs, not unions",
            ));
        },
    };

    // Reject `#[resource(...)]` container attributes — deleted in this derive.
    for attr in &input.attrs {
        if attr.path().is_ident("resource") {
            return Err(syn::Error::new_spanned(
                attr,
                "#[resource(...)] container attribute is not accepted by \
                 #[derive(Resource)] — it was only used by an older retired derive \
                 which emitted a todo!() body. \
                 Write `impl Provider for ... { ... }` directly instead.",
            ));
        }
    }

    // Parse the optional `#[topology(Kind)]` container attribute.
    let topology_kind = topology_attr::parse_topology_attr(&input.attrs)?;

    let slots = field_slots::parse_credential_slot_fields_slots(fields)?;
    let slot_registrations = field_slots::emit_slot_field_registrations_with_purpose(&slots);
    let slot_accessors = field_slots::emit_slot_accessors(&slots);
    let credential_slot_epoch_body = field_slots::emit_credential_slot_epoch_body(&slots);
    let slot_install_body = field_slots::emit_slot_install_body(&slots, false);
    let slot_conditional_install_body = field_slots::emit_slot_install_body(&slots, true);
    let slot_projection_arms = slots.iter().map(|slot| {
        let key = slot.slot_key();
        let field = &slot.field_ident;
        quote! { #key => Some(self.#field.projection_snapshot()) }
    });
    let slot_fence_arms = slots.iter().map(|slot| {
        let key = slot.slot_key();
        let field = &slot.field_ident;
        quote! { #key => self.#field.fence_projection_at_generation(expected_generation, fence) }
    });
    let slot_metadata_arms = slots.iter().map(|slot| {
        let key = slot.slot_key();
        let field = &slot.field_ident;
        quote! { #key => self.#field.projection_metadata() }
    });
    let slot_revoke_body = field_slots::emit_slot_revoke_body(&slots);
    // Type-level signal: `true` iff the struct declared at least one
    // `#[credential]` field. Emitted explicitly (rather than relying on the
    // trait default) so the slot-less case reads `false` at the impl site.
    let declares_credential_slots = !slots.is_empty();
    // Unknown-slot validation source list: the real declared slot-key list,
    // in field declaration order — each `quote!{ #slot_key }` on a `String`
    // emits a `&'static str` literal token.
    let slot_key_literals: Vec<String> = slots
        .iter()
        .map(field_slots::ParsedCredentialSlot::slot_key)
        .collect();

    let has_credential_slots_impl = quote! {
        impl #impl_generics ::nebula_resource::HasCredentialSlots for #struct_name #ty_generics #where_clause {
            fn credential_slot_epoch(&self) -> u64 {
                #credential_slot_epoch_body
            }

            fn declares_credential_slots() -> bool {
                #declares_credential_slots
            }

            fn credential_slot_names() -> &'static [&'static str] {
                &[#(#slot_key_literals),*]
            }

            fn supports_credential_slot_projection(&self, slot: &str) -> bool {
                Self::credential_slot_names().contains(&slot)
            }

            fn install_credential_slot(
                &self,
                slot: &str,
                guard: ::nebula_credential::ErasedCredentialGuard,
            ) -> ::core::result::Result<
                ::nebula_resource::SlotUpdate,
                ::nebula_resource::SlotInstallError,
            > {
                #slot_install_body
            }

            fn credential_slot_projection(&self, slot: &str) -> Option<(u64, Option<::nebula_credential::CredentialGuardMetadata>)> {
                match slot {
                    #(#slot_projection_arms,)*
                    _ => None,
                }
            }

            fn install_credential_slot_at_generation(
                &self,
                slot: &str,
                guard: ::nebula_credential::ErasedCredentialGuard,
                expected_generation: u64,
            ) -> ::core::result::Result<::nebula_resource::SlotUpdate, ::nebula_resource::SlotInstallError> {
                #slot_conditional_install_body
            }

            fn fence_credential_slot_at_generation(
                &self,
                slot: &str,
                expected_generation: u64,
                fence: &mut dyn FnMut(),
            ) -> ::core::result::Result<(), ::nebula_resource::SlotInstallError> {
                match slot {
                    #(#slot_fence_arms,)*
                    _ => Err(::nebula_resource::SlotInstallError::UnknownSlot),
                }
            }

            fn credential_slot_metadata(&self, slot: &str) -> Option<::nebula_credential::CredentialGuardMetadata> {
                match slot {
                    #(#slot_metadata_arms,)*
                    _ => None,
                }
            }

            fn revoke_credential_slot(
                &self,
                slot: &str,
            ) -> ::core::result::Result<
                ::nebula_resource::SlotUpdate,
                ::nebula_resource::SlotInstallError,
            > {
                #slot_revoke_body
            }
        }
    };

    let deps_impl = quote! {
        impl #impl_generics ::nebula_core::DeclaresDependencies for #struct_name #ty_generics #where_clause {
            fn dependencies() -> ::nebula_core::Dependencies {
                ::nebula_core::Dependencies::new()
                    #slot_registrations
            }
        }
    };

    let slot_accessor_impl = if slot_accessors.is_empty() {
        quote! {}
    } else {
        quote! {
            impl #impl_generics #struct_name #ty_generics #where_clause {
                #slot_accessors
            }
        }
    };

    // Emit `<Name>Factory` only when `#[topology(Kind)]` is present.
    let factory_item = match topology_kind {
        Some(kind) => emit_factory(struct_name, kind),
        None => quote! {},
    };

    let pin_slots_item = emit_pin_slots(&input, &slots);
    let key_check = emit_key_check(&input);

    Ok(quote! {
        #key_check
        #has_credential_slots_impl
        #deps_impl
        #slot_accessor_impl
        #pin_slots_item
        #factory_item
    })
}

/// Emit a definition-site check of the provider's `KEY` literal.
///
/// `nebula_resource::key_of` rejects an invalid literal when it is instantiated, which
/// `cargo check` and an editor never do. This item names the concrete type, so
/// the same mistake is reported where the resource is declared. A generic
/// struct has no concrete `KEY` to evaluate here and relies on `key_of` alone.
fn emit_key_check(input: &DeriveInput) -> proc_macro2::TokenStream {
    if !input.generics.params.is_empty() {
        return quote! {};
    }
    let struct_name = &input.ident;
    quote! {
        ::nebula_resource::__assert_provider_key!(#struct_name);
    }
}

/// Emit `impl PinSlots` — the per-unit slot snapshot of the managed call
/// facade.
///
/// A slot-less struct pins `()`. A struct with `#[credential]` slots pins a
/// generated `<Name>PinnedSlots`: one private `Option<Arc<CredentialGuard<_>>>`
/// per slot, loaded once per unit, read through a `<field>()` accessor. A
/// generic struct with slots gets no impl (the pinned type would have to be
/// generic too); it implements `PinSlots` by hand if it uses the facade.
fn emit_pin_slots(
    input: &DeriveInput,
    slots: &[field_slots::ParsedCredentialSlot],
) -> proc_macro2::TokenStream {
    let struct_name = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    if slots.is_empty() {
        return quote! {
            impl #impl_generics ::nebula_resource::PinSlots for #struct_name #ty_generics #where_clause {
                type Pinned = ();

                fn pin_slots(&self) -> Self::Pinned {}
            }
        };
    }
    if !input.generics.params.is_empty() {
        return quote! {};
    }

    let vis = &input.vis;
    let pinned_name = format_ident!("{}PinnedSlots", struct_name, span = Span::call_site());
    let guard_types: Vec<proc_macro2::TokenStream> = slots
        .iter()
        .map(|slot| {
            let inner = &slot.inner_type;
            if slot.credential_alias {
                quote! {
                    ::nebula_credential::CredentialGuard<
                        <#inner as ::nebula_credential::Credential>::Scheme
                    >
                }
            } else {
                quote! { ::nebula_credential::CredentialGuard<#inner> }
            }
        })
        .collect();
    let fields: Vec<&syn::Ident> = slots.iter().map(|slot| &slot.field_ident).collect();
    let struct_doc = format!(
        "The credential slots of [`{struct_name}`] pinned for one managed call unit.\n\n\
         Loaded once, at the unit's first grant; every attempt of the unit reads the \
         same guards, and a rotation reaches the next unit. `None` for a slot that was \
         unbound at that grant. Emitted by `#[derive(Resource)]`."
    );
    let accessor_docs: Vec<String> = slots
        .iter()
        .map(|slot| {
            format!(
                "The `{}` credential pinned for this unit, or `None` if the slot was unbound.",
                slot.slot_key()
            )
        })
        .collect();
    let slot_keys: Vec<String> = slots
        .iter()
        .map(field_slots::ParsedCredentialSlot::slot_key)
        .collect();

    quote! {
        #[doc = #struct_doc]
        #vis struct #pinned_name {
            #( #fields: ::std::option::Option<::std::sync::Arc<#guard_types>>, )*
        }

        impl #pinned_name {
            #(
                #[doc = #accessor_docs]
                #[must_use]
                pub fn #fields(&self) -> ::std::option::Option<&#guard_types> {
                    self.#fields.as_deref()
                }
            )*
        }

        impl ::std::fmt::Debug for #pinned_name {
            fn fmt(&self, formatter: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                formatter
                    .debug_struct(::std::stringify!(#pinned_name))
                    #( .field(#slot_keys, &self.#fields.is_some()) )*
                    .finish()
            }
        }

        impl ::nebula_resource::PinSlots for #struct_name {
            type Pinned = #pinned_name;

            fn pin_slots(&self) -> Self::Pinned {
                #pinned_name {
                    #( #fields: self.#fields.load(), )*
                }
            }
        }
    }
}

/// Emit the `<Name>Factory` newtype for the given topology kind.
///
/// The factory stores an `Arc<dyn ResourceFactory>` erased at construction
/// so the unnameable `KindActivator<R, FRes, FTopo>` closure types never
/// appear in the generated item. The public trait is sealed; callers consume
/// the crate-issued capability through `into_contribution` rather than receiving
/// a downstream trait implementation.
///
/// The `new()` constructor is zero-argument: the topology is fixed by the
/// `#[topology(Kind)]` attribute at macro expansion time. No topology config
/// is threaded through because the derive-emitted factory is a registry
/// default — callers that need custom pool sizes build their own
/// `KindActivator` directly.
fn emit_factory(
    struct_name: &syn::Ident,
    kind: topology_attr::TopologyKind,
) -> proc_macro2::TokenStream {
    let factory_name = format_ident!("{}Factory", struct_name, span = Span::call_site());

    let kind_str = kind.as_str();

    quote! {
        /// Factory for [`#struct_name`] — implements
        /// [`nebula_resource::ResourceFactory`] with the
        #[doc = #kind_str]
        /// topology baked in.
        ///
        /// Emitted by `#[derive(Resource)]` when `#[topology(`
        #[doc = #kind_str]
        /// )]` is present. Call `into_contribution()` and pass the returned
        /// crate-issued capability to `Plugin::resources()` or
        /// `ResourceActivatorRegistry::insert`.
        #[derive(Clone)]
        pub struct #factory_name {
            inner: ::std::sync::Arc<dyn ::nebula_resource::ResourceFactory>,
        }

        impl ::std::fmt::Debug for #factory_name {
            fn fmt(
                &self,
                formatter: &mut ::std::fmt::Formatter<'_>,
            ) -> ::std::fmt::Result {
                formatter
                    .debug_struct(::std::stringify!(#factory_name))
                    .finish_non_exhaustive()
            }
        }

        impl #factory_name {
            /// Build a new factory; topology settings come from each registration.
            #[must_use]
            pub fn new() -> Self {
                use ::nebula_resource::factory::KindActivator;
                // Topology settings arrive per registration; the activator
                // publishes their schema. `kind` only selects `R::Topology`.
                let activator =
                    KindActivator::<#struct_name, _, _>::configurable(|| #struct_name::default());
                Self {
                    inner: ::std::sync::Arc::new(activator),
                }
            }

            /// Consume this wrapper and return the sealed erased factory.
            #[must_use]
            pub fn into_contribution(
                self,
            ) -> ::std::sync::Arc<dyn ::nebula_resource::ResourceFactory> {
                self.inner
            }
        }

        impl ::std::default::Default for #factory_name {
            fn default() -> Self {
                Self::new()
            }
        }

    }
}
