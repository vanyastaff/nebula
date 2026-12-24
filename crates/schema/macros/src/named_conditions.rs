//! Lower the condition language of `#[property(..)]` and `#[schema(condition(..))]`.

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Expr, ExprCall, ext::IdentExt};

use crate::attrs::{RecordRule, SchemaStructAttrs};

/// The `RelationKind` variant that a `#[schema(..)]` option of this name means.
pub(crate) fn relation_kind(name: &syn::Ident) -> Option<syn::Ident> {
    let kind = match name.to_string().as_str() {
        "at_least_one" => "AtLeastOne",
        "exactly_one" => "ExactlyOne",
        "at_most_one" => "AtMostOne",
        "before" => "Before",
        "ordered" => "Ordered",
        _ => return None,
    };
    Some(syn::Ident::new(kind, proc_macro2::Span::call_site()))
}

/// Whether the predicate or relation of this name asks only if there is a value.
fn asks_presence(name: &str) -> bool {
    matches!(
        name,
        "set" | "empty" | "at_least_one" | "exactly_one" | "at_most_one"
    )
}

/// An inbound field of the record.
struct Inbound {
    key: String,
    is_patch: bool,
}

impl Inbound {
    /// JSON Pointer to what `reader` reads: the new value of a `Patch`, or the
    /// field itself where the reader only asks if there is a change.
    fn pointer(&self, reader: &str) -> String {
        if self.is_patch && !asks_presence(reader) {
            format!("/{}/value", self.key)
        } else {
            format!("/{}", self.key)
        }
    }
}

/// Names a field-level condition can refer to: the record's own inbound fields
/// and its named conditions.
#[derive(Default)]
pub(crate) struct FieldConditionScope<'a> {
    definitions: BTreeMap<String, &'a Expr>,
    fields: Fields,
}

/// The fields of a record by their Rust names; `None` is a flattened one, which
/// has no key of its own.
type Fields = BTreeMap<String, Option<Inbound>>;

/// What a condition or a rule means by the name of a field.
fn inbound<'a>(fields: &'a Fields, name: &syn::Ident) -> syn::Result<&'a Inbound> {
    match fields.get(&name.unraw().to_string()) {
        Some(Some(field)) => Ok(field),
        Some(None) => Err(syn::Error::new_spanned(
            name,
            "a flattened field has no key of its own, so conditions and rules cannot read it",
        )),
        None => Err(syn::Error::new_spanned(
            name,
            "the record has no inbound field with this name",
        )),
    }
}

impl<'a> FieldConditionScope<'a> {
    pub(crate) fn new(attributes: &'a SchemaStructAttrs) -> Self {
        Self {
            definitions: attributes
                .conditions
                .iter()
                .map(|(name, expression)| (name.unraw().to_string(), expression))
                .collect(),
            fields: BTreeMap::new(),
        }
    }

    pub(crate) fn declare(&mut self, field: &syn::Ident, key: &str, is_patch: bool) {
        let key = key.to_owned();
        self.fields
            .insert(field.unraw().to_string(), Some(Inbound { key, is_patch }));
    }

    /// Remember a flattened field, which has no key that a condition could read.
    pub(crate) fn declare_flattened(&mut self, field: &syn::Ident) {
        self.fields.insert(field.unraw().to_string(), None);
    }

    /// The wire key of the record's own field `name`.
    pub(crate) fn key(&self, name: &syn::Ident) -> syn::Result<&str> {
        inbound(&self.fields, name).map(|field| field.key.as_str())
    }

    /// Check the named conditions that no field uses, so that a mistake in one
    /// does not wait for its first use.
    pub(crate) fn check_declarations(&self) -> syn::Result<()> {
        for expression in self.definitions.values() {
            self.lower(expression)?;
        }
        Ok(())
    }

    /// Lower a condition to a `Rule` expression relative to the record.
    ///
    /// `root("..")` is refused: the record can be embedded in another one, which
    /// moves every reference with it.
    pub(crate) fn lower(&self, expression: &Expr) -> syn::Result<TokenStream> {
        Expansion {
            definitions: &self.definitions,
            fields: &self.fields,
            active: BTreeSet::new(),
            nodes: 0,
        }
        .rule(expression, 1)
    }

    /// Lower the rules of the record, each to a `Rule` expression relative to it.
    pub(crate) fn lower_rules(&self, rules: &[RecordRule]) -> syn::Result<Vec<TokenStream>> {
        rules.iter().map(|rule| self.lower_rule(rule)).collect()
    }

    fn lower_rule(&self, rule: &RecordRule) -> syn::Result<TokenStream> {
        let schema = crate::crate_path();
        let validator = quote!(#schema::__private::validator);
        let invalid = quote! {
            .map_err(|error| #schema::ValidationError::builder("schema.condition.invalid_rule")
                .message(::std::string::ToString::to_string(&error))
                .build())?
        };
        let (rule, message) = match rule {
            RecordRule::Condition {
                condition, message, ..
            } => (self.lower(condition)?, Some(message)),
            RecordRule::Relation {
                name,
                fields,
                message,
            } => {
                let kind = relation_kind(name)
                    .ok_or_else(|| syn::Error::new_spanned(name, "unknown relation"))?;
                let reader = name.to_string();
                let paths = fields
                    .iter()
                    .map(|field| Ok(data_path(&inbound(&self.fields, field)?.pointer(&reader))))
                    .collect::<syn::Result<Vec<_>>>()?;
                let relation = quote! {
                    #validator::Relation::new(
                        #validator::RelationKind::#kind,
                        [#(#paths),*],
                    )#invalid
                };
                (
                    quote!(#validator::Rule::relation(#relation)#invalid),
                    message.as_ref(),
                )
            },
        };
        Ok(match message {
            Some(message) => quote!(#rule.with_message(#message)#invalid),
            None => rule,
        })
    }
}

struct Expansion<'a> {
    definitions: &'a BTreeMap<String, &'a Expr>,
    fields: &'a Fields,
    active: BTreeSet<String>,
    nodes: usize,
}

impl Expansion<'_> {
    fn rule(&mut self, expression: &Expr, depth: usize) -> syn::Result<TokenStream> {
        self.nodes += 1;
        if depth > 64 || self.nodes > 1_024 {
            return Err(syn::Error::new_spanned(
                expression,
                "expanded condition exceeds depth/node budget",
            ));
        }
        let (name, call) = invocation(expression)?;
        let schema = crate::crate_path();
        if name == "condition" {
            let Expr::Path(path) = argument(call, 0)? else {
                return Err(syn::Error::new_spanned(
                    expression,
                    "expected named condition identifier",
                ));
            };
            let key = path
                .path
                .get_ident()
                .ok_or_else(|| {
                    syn::Error::new_spanned(path, "expected named condition identifier")
                })?
                .unraw()
                .to_string();
            let definition = *self
                .definitions
                .get(&key)
                .ok_or_else(|| syn::Error::new_spanned(path, "undefined named condition"))?;
            if !self.active.insert(key.clone()) {
                return Err(syn::Error::new_spanned(path, "recursive named condition"));
            }
            let result = self.rule(definition, depth + 1);
            self.active.remove(&key);
            return result;
        }
        let builder = match name.as_str() {
            "all" | "any" => {
                let children = call
                    .args
                    .iter()
                    .map(|child| self.rule(child, depth + 1))
                    .collect::<syn::Result<Vec<_>>>()?;
                let method = syn::Ident::new(&name, proc_macro2::Span::call_site());
                quote!(#schema::__private::validator::Rule::#method([#(#children),*]))
            },
            "not" => {
                let child = self.rule(argument(call, 0)?, depth + 1)?;
                quote!(#schema::__private::validator::Rule::not(#child))
            },
            _ => {
                let path = data_path(&self.reference(argument(call, 0)?, &name)?);
                let variant = match name.as_str() {
                    "eq" => "Eq",
                    "ne" => "Ne",
                    "gt" => "Gt",
                    "gte" => "Gte",
                    "lt" => "Lt",
                    "lte" => "Lte",
                    "one_of" => "In",
                    "is_true" => "IsTrue",
                    "is_false" => "IsFalse",
                    "set" => "Set",
                    "empty" => "Empty",
                    _ => {
                        return Err(syn::Error::new_spanned(
                            expression,
                            "unsupported checked condition",
                        ));
                    },
                };
                let variant = syn::Ident::new(variant, proc_macro2::Span::call_site());
                let operands = match name.as_str() {
                    "is_true" | "is_false" | "set" | "empty" => quote!(#path),
                    "one_of" => {
                        let Expr::Array(values) = argument(call, 1)? else {
                            return Err(syn::Error::new_spanned(
                                expression,
                                "expected literal array",
                            ));
                        };
                        let values = values
                            .elems
                            .iter()
                            .map(|value| quote!(#schema::__private::serde_json::json!(#value)));
                        quote!(#path, ::std::vec![#(#values),*])
                    },
                    "gt" | "gte" | "lt" | "lte" => {
                        let value = argument(call, 1)?;
                        quote!(#path, #schema::__private::serde_json::json!(#value).as_number().cloned()
                            .ok_or_else(|| #schema::ValidationError::builder("schema.condition.invalid_number").build())?)
                    },
                    _ => {
                        let value = argument(call, 1)?;
                        quote!(#path, #schema::__private::serde_json::json!(#value))
                    },
                };
                quote!(#schema::__private::validator::Rule::predicate(#schema::__private::validator::Predicate::#variant(#operands)))
            },
        };
        Ok(
            quote!(#builder.map_err(|_| #schema::ValidationError::builder("schema.condition.invalid_rule").build())?),
        )
    }

    /// JSON Pointer to what the predicate `reader` reads at `expression`.
    fn reference(&self, expression: &Expr, reader: &str) -> syn::Result<String> {
        let (name, call) = invocation(expression)?;
        match (name.as_str(), argument(call, 0)?) {
            ("field", Expr::Path(path)) => {
                let name = path.path.get_ident().ok_or_else(|| {
                    syn::Error::new_spanned(path, "expected local field identifier")
                })?;
                inbound(self.fields, name).map(|field| field.pointer(reader))
            },
            ("root", _) => Err(syn::Error::new_spanned(
                expression,
                "field conditions address the record's own fields; use field(name) instead of \
                 root(\"..\"). A record around this one adds its condition with `within(..)`",
            )),
            _ => Err(syn::Error::new_spanned(
                expression,
                "expected checked field reference",
            )),
        }
    }
}

/// The path at a pointer that the macro has made itself.
fn data_path(pointer: &str) -> TokenStream {
    let schema = crate::crate_path();
    quote! {
        #schema::__private::validator::foundation::FieldPath::from_pointer(#pointer)
            .map_err(|_| #schema::ValidationError::builder("schema.condition.invalid_pointer").build())?
    }
}

fn invocation(expression: &Expr) -> syn::Result<(String, &ExprCall)> {
    let Expr::Call(call) = expression else {
        return Err(syn::Error::new_spanned(
            expression,
            "expected checked condition call",
        ));
    };
    let Expr::Path(path) = &*call.func else {
        return Err(syn::Error::new_spanned(
            expression,
            "expected condition function",
        ));
    };
    let name = path
        .path
        .get_ident()
        .ok_or_else(|| syn::Error::new_spanned(path, "expected checked condition function"))?;
    Ok((name.to_string(), call))
}

fn argument(call: &ExprCall, index: usize) -> syn::Result<&Expr> {
    call.args
        .iter()
        .nth(index)
        .ok_or_else(|| syn::Error::new_spanned(call, "missing checked condition operand"))
}
