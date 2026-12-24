//! Attribute parsers for `#[derive(Schema)]` / `#[derive(EnumSelect)]`.
//!
//! `#[property(...)]` is the only attribute of a field: its sections are
//! `display`, `input`, `validate`, `options`, `fields` and `within`. What the Rust
//! type or serde already says has no key here: the wire name, a skipped field, the
//! list of values of an enum.
//!
//! Struct-level `#[schema(...)]` on `#[derive(Schema)]` supports `reserved("...")` and
//! `condition(name, expression)`.
//!
//! The parsers are intentionally forgiving on ordering and strict on
//! semantics: an unknown key produces a compile error at the offending token,
//! not a silent skip.

use std::collections::HashSet;

use proc_macro2::Span;
use syn::{
    Attribute, Expr, ExprLit, Lit, LitInt, LitStr, Meta, Token,
    ext::IdentExt,
    parse::{Parse, ParseStream},
    punctuated::Punctuated,
    spanned::Spanned,
};

/// How a field is shown and entered, from `#[property(...)]`. Its rules are in
/// [`ValidateAttrs`].
#[derive(Default, Debug)]
pub(crate) struct FieldAttrs {
    pub label: Option<String>,
    pub description: Option<String>,
    pub placeholder: Option<String>,
    pub hint: Option<String>,
    pub group: Option<String>,
    pub widget: Option<PropertyWidget>,
    pub hidden: bool,
    /// `display(visible_when(..))`, already checked as condition syntax.
    pub visible_when: Option<Expr>,
    /// `input(required_when(..))`, already checked as condition syntax.
    pub required_when: Option<Expr>,
    pub secret: bool,
    pub expressions: Option<PropertyExpressionMode>,
    /// Default value — stored as a typed literal so the derive can emit
    /// a correctly-typed `serde_json::Value` for the target field kind
    /// (number → `Value::Number`, bool → `Value::Bool`, string → `Value::String`).
    pub default: Option<DefaultLit>,
    /// Where a select gets its options, a type that implements `OptionSource`.
    pub options: Option<PropertySource>,
    /// Where a dynamic record gets its fields, a type that implements
    /// `FieldSource`.
    pub fields: Option<PropertySource>,
    /// Conditions on the fields of the struct that this field holds.
    pub within: Vec<NestedCondition>,
}

impl FieldAttrs {
    /// The field's source, of whichever kind.
    pub(crate) fn source(&self) -> Option<&PropertySource> {
        self.options.as_ref().or(self.fields.as_ref())
    }
}

/// `options(..)` or `fields(..)` with `source = Type, depends_on(field, ..)`.
#[derive(Debug)]
pub(crate) struct PropertySource {
    /// The type that provides the options or fields.
    pub source: syn::Path,
    /// Fields of the same record whose values the source reads.
    pub depends_on: Vec<syn::Ident>,
}

/// One entry of `within(..)`: what a record says about a field of the struct
/// that one of its own fields holds.
#[derive(Debug)]
pub(crate) struct NestedCondition {
    /// The field by its Rust name in the nested struct.
    pub field: syn::Ident,
    /// Conditions over the record around the nested struct.
    pub visible_when: Option<Expr>,
    pub required_when: Option<Expr>,
}

/// Widget tokens accepted by `#[property(display(widget = ...))]`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum PropertyWidget {
    Auto,
    Text,
    Textarea,
    Password,
    Number,
    Checkbox,
    Select,
    Radio,
    Object,
    List,
    KeyValue,
}

/// Typed literal carried by `input(default = ...)`.
#[derive(Debug, Clone)]
pub(crate) enum DefaultLit {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Null,
    EmptyArray,
}

impl DefaultLit {
    fn from_expression(expression: &Expr) -> syn::Result<Self> {
        match expression {
            Expr::Path(path) if path.qself.is_none() && path.path.is_ident("null") => {
                Ok(Self::Null)
            },
            Expr::Array(array) if array.elems.is_empty() => Ok(Self::EmptyArray),
            Expr::Unary(negative) if is_negative_number(negative) => match &*negative.expr {
                Expr::Lit(ExprLit {
                    lit: Lit::Float(value),
                    ..
                }) => Ok(Self::Float(-value.base10_parse::<f64>()?)),
                _ => integer_literal(expression).map(Self::Int),
            },
            Expr::Lit(value) => match &value.lit {
                Lit::Str(value) => Ok(Self::Str(value.value())),
                Lit::Int(_) => integer_literal(expression).map(Self::Int),
                Lit::Float(value) => Ok(Self::Float(value.base10_parse::<f64>()?)),
                Lit::Bool(value) => Ok(Self::Bool(value.value)),
                _ => Err(syn::Error::new_spanned(
                    expression,
                    "default requires a scalar literal, null, or []",
                )),
            },
            _ => Err(syn::Error::new_spanned(
                expression,
                "default requires a scalar literal, null, or []; arbitrary Rust defaults are unsupported",
            )),
        }
    }
}

/// The rules of `validate(..)`, and `input(required)`.
#[derive(Default, Debug)]
pub(crate) struct ValidateAttrs {
    pub required: bool,
    pub min_length: Option<usize>,
    pub max_length: Option<usize>,
    pub min_items: Option<u32>,
    pub max_items: Option<u32>,
    pub unique: bool,
    pub unique_by: Option<String>,
    pub min: Option<i64>,
    pub max: Option<RangeUpperBound>,
    pub pattern: Option<String>,
    pub url: bool,
    pub email: bool,
    pub file: Option<FileLimits>,
    pub max_bytes: Option<usize>,
    /// `TextFormat` variant that the text has to have.
    pub format: Option<syn::Ident>,
    /// Rules of each item of a list.
    pub each: Option<Box<ValidateAttrs>>,
}

/// What a `File` property takes, from `validate(file(..))`.
#[derive(Clone, Default, Debug)]
pub(crate) struct FileLimits {
    pub accept: Option<String>,
    pub max_size: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum RangeUpperBound {
    Included(i64),
    Excluded(i64),
}

impl FieldAttrs {
    pub(crate) fn from_attrs(attrs: &[Attribute]) -> syn::Result<Self> {
        let PropertyAttrs {
            display,
            input,
            validate: _,
            options,
            fields,
            within,
        } = PropertyAttrs::from_attrs(attrs)?;
        let PropertyDisplay {
            label,
            description,
            placeholder,
            hint,
            group,
            widget,
            hidden,
            visible_when,
        } = display.unwrap_or_default();
        let PropertyInput {
            required: _,
            required_when,
            secret,
            expressions,
            default,
        } = input.unwrap_or_default();
        Ok(Self {
            label,
            description,
            placeholder,
            hint,
            group,
            widget,
            hidden,
            visible_when,
            required_when,
            secret,
            expressions,
            default,
            options,
            fields,
            within: within.unwrap_or_default(),
        })
    }
}

impl ValidateAttrs {
    pub(crate) fn from_attrs(attrs: &[Attribute]) -> syn::Result<Self> {
        let property = PropertyAttrs::from_attrs(attrs)?;
        Ok(Self {
            required: property.input.is_some_and(|input| input.required),
            ..property.validate.unwrap_or_default()
        })
    }
}

struct SpannedEntry<T> {
    value: T,
    span: Span,
}

impl<T: Parse> Parse for SpannedEntry<T> {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let span = input.span();
        Ok(Self {
            value: input.parse()?,
            span,
        })
    }
}

fn record_setting(seen: &mut HashSet<String>, name: &str, span: Span) -> syn::Result<()> {
    if !seen.insert(name.to_owned()) {
        return Err(syn::Error::new(
            span,
            format!("duplicate property setting `{name}`"),
        ));
    }
    Ok(())
}

/// Reject field-only helpers before an unsupported location can discard them.
pub(crate) fn reject_field_attributes(attrs: &[Attribute], location: &str) -> syn::Result<()> {
    if let Some(attr) = attrs.iter().find(|attr| attr.path().is_ident("property")) {
        return Err(syn::Error::new_spanned(
            attr,
            format!("property attributes are not supported on {location}"),
        ));
    }
    Ok(())
}

/// A skipped declaration cannot retain semantic or presentation intent.
pub(crate) fn check_skipped_attributes(attrs: &[Attribute]) -> syn::Result<()> {
    reject_field_attributes(attrs, "a skipped declaration")
}

/// How a variant of an enum is shown.
pub(crate) struct VariantAttrs {
    pub label: Option<String>,
    pub description: Option<String>,
}

impl VariantAttrs {
    pub(crate) fn from_attrs(attrs: &[Attribute], allow_description: bool) -> syn::Result<Self> {
        let property = PropertyAttrs::from_attrs(attrs)?;
        let only_display = property.input.is_none()
            && property.validate.is_none()
            && property.options.is_none()
            && property.fields.is_none()
            && property.within.is_none();
        let shown = property.display.unwrap_or_default();
        let supported = only_display
            && (allow_description || shown.description.is_none())
            && matches!(
                shown,
                PropertyDisplay {
                    label: _,
                    description: _,
                    placeholder: None,
                    hint: None,
                    group: None,
                    widget: None,
                    hidden: false,
                    visible_when: None,
                }
            );
        if !supported {
            reject_field_attributes(
                attrs,
                "this enum variant (only supported display labels and descriptions may be used)",
            )?;
        }
        Ok(Self {
            label: shown.label,
            description: shown.description,
        })
    }
}

// ── #[property(...)] ────────────────────────────────────────────────

#[derive(Default, Debug)]
struct PropertyAttrs {
    display: Option<PropertyDisplay>,
    input: Option<PropertyInput>,
    validate: Option<ValidateAttrs>,
    options: Option<PropertySource>,
    fields: Option<PropertySource>,
    within: Option<Vec<NestedCondition>>,
}

#[derive(Default, Debug)]
struct PropertyDisplay {
    label: Option<String>,
    description: Option<String>,
    placeholder: Option<String>,
    hint: Option<String>,
    group: Option<String>,
    widget: Option<PropertyWidget>,
    hidden: bool,
    visible_when: Option<Expr>,
}

#[derive(Default, Debug)]
struct PropertyInput {
    required: bool,
    required_when: Option<Expr>,
    secret: bool,
    expressions: Option<PropertyExpressionMode>,
    default: Option<DefaultLit>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PropertyExpressionMode {
    Allowed,
    Forbidden,
    Required,
}

impl PropertyAttrs {
    fn from_attrs(attrs: &[Attribute]) -> syn::Result<Self> {
        let mut out = Self::default();
        for attr in attrs.iter().filter(|a| a.path().is_ident("property")) {
            let entries: Punctuated<PropertySection, Token![,]> =
                attr.parse_args_with(Punctuated::parse_terminated)?;
            for entry in entries {
                entry.apply(&mut out)?;
            }
        }
        Ok(out)
    }
}

enum PropertySection {
    Display(PropertyDisplay),
    Input(PropertyInput),
    Validate(ValidateAttrs),
    Options(PropertySource),
    Fields(PropertySource),
    Within(Vec<NestedCondition>),
}

impl PropertySection {
    fn apply(self, out: &mut PropertyAttrs) -> syn::Result<()> {
        match self {
            Self::Display(section) => set_section(&mut out.display, section, "display"),
            Self::Input(section) => set_section(&mut out.input, section, "input"),
            Self::Validate(section) => set_section(&mut out.validate, section, "validate"),
            Self::Options(section) => set_section(&mut out.options, section, "options"),
            Self::Fields(section) => set_section(&mut out.fields, section, "fields"),
            Self::Within(section) => set_section(&mut out.within, section, "within"),
        }
    }
}

fn set_section<T>(slot: &mut Option<T>, value: T, name: &str) -> syn::Result<()> {
    if slot.replace(value).is_some() {
        return Err(syn::Error::new(
            Span::call_site(),
            format!("duplicate `{name}(...)` section in `#[property]`"),
        ));
    }
    Ok(())
}

impl Parse for PropertySection {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name: syn::Ident = input.parse()?;
        let content;
        syn::parenthesized!(content in input);
        match name.to_string().as_str() {
            "display" => Ok(Self::Display(content.parse()?)),
            "input" => Ok(Self::Input(content.parse()?)),
            "validate" => Ok(Self::Validate(content.parse()?)),
            "options" => {
                PropertySource::parse_section(&content, &name, "OptionSource").map(Self::Options)
            },
            "fields" => {
                PropertySource::parse_section(&content, &name, "FieldSource").map(Self::Fields)
            },
            "within" => NestedCondition::parse_section(&content, &name).map(Self::Within),
            other => Err(syn::Error::new(
                name.span(),
                format!(
                    "unknown #[property(..)] section `{other}`; expected display(...), input(...), validate(...), options(...), fields(...), or within(...)"
                ),
            )),
        }
    }
}

impl PropertySource {
    fn parse_section(
        input: ParseStream,
        section: &syn::Ident,
        source_trait: &str,
    ) -> syn::Result<Self> {
        let mut source = None;
        let mut depends_on = Vec::new();
        let mut seen = HashSet::new();
        while !input.is_empty() {
            let name: syn::Ident = input.parse()?;
            record_setting(&mut seen, &name.to_string(), name.span())?;
            match name.to_string().as_str() {
                "source" => {
                    input.parse::<Token![=]>()?;
                    source = Some(input.parse()?);
                },
                "depends_on" => {
                    let fields;
                    syn::parenthesized!(fields in input);
                    depends_on = Punctuated::<syn::Ident, Token![,]>::parse_terminated(&fields)?
                        .into_iter()
                        .collect();
                },
                other => {
                    return Err(syn::Error::new(
                        name.span(),
                        format!(
                            "unknown #[property({section}(..))] key `{other}`; expected `source = Type` or `depends_on(field, ..)`"
                        ),
                    ));
                },
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        let source = source.ok_or_else(|| {
            syn::Error::new(
                section.span(),
                format!("`{section}(..)` requires `source = Type`, a type that implements `{source_trait}`"),
            )
        })?;
        Ok(Self { source, depends_on })
    }
}

impl NestedCondition {
    fn parse_section(input: ParseStream, section: &syn::Ident) -> syn::Result<Vec<Self>> {
        let entries = Punctuated::<Self, Token![,]>::parse_terminated(input)?;
        if entries.is_empty() {
            return Err(syn::Error::new(
                section.span(),
                "`within(..)` names at least one field of the nested struct",
            ));
        }
        let mut seen = HashSet::new();
        for entry in &entries {
            let name = entry.field.unraw().to_string();
            record_setting(&mut seen, &name, entry.field.span())?;
        }
        Ok(entries.into_iter().collect())
    }
}

impl Parse for NestedCondition {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let field: syn::Ident = input.parse()?;
        let content;
        syn::parenthesized!(content in input);
        let mut said = PropertyAttrs::default();
        for section in Punctuated::<PropertySection, Token![,]>::parse_terminated(&content)? {
            section.apply(&mut said)?;
        }
        let PropertyAttrs {
            display,
            input: entered,
            validate: None,
            options: None,
            fields: None,
            within: None,
        } = said
        else {
            return Err(only_conditions(&field));
        };
        let PropertyDisplay {
            label: None,
            description: None,
            placeholder: None,
            hint: None,
            group: None,
            widget: None,
            hidden: false,
            visible_when,
        } = display.unwrap_or_default()
        else {
            return Err(only_conditions(&field));
        };
        let PropertyInput {
            required: false,
            required_when,
            secret: false,
            expressions: None,
            default: None,
        } = entered.unwrap_or_default()
        else {
            return Err(only_conditions(&field));
        };
        if visible_when.is_none() && required_when.is_none() {
            return Err(only_conditions(&field));
        }
        Ok(Self {
            field,
            visible_when,
            required_when,
        })
    }
}

fn only_conditions(field: &syn::Ident) -> syn::Error {
    syn::Error::new(
        field.span(),
        format!(
            "`within({field}(..))` takes `display(visible_when(..))` and \
             `input(required_when(..))`; everything else is said where the field is declared"
        ),
    )
}

fn missing_condition(name: &syn::Ident) -> syn::Error {
    syn::Error::new(
        name.span(),
        format!("`{name}` requires a condition, for example `{name}(eq(field(mode), \"custom\"))`"),
    )
}

/// Parse the single parenthesized condition of a field-level setting.
fn parse_condition(input: ParseStream) -> syn::Result<Expr> {
    let content;
    syn::parenthesized!(content in input);
    let condition = content.parse()?;
    if !content.is_empty() {
        return Err(content.error("expected one checked condition"));
    }
    nebula_macro_support::slot::validate_condition(
        &condition,
        nebula_macro_support::slot::ConditionScope::LocalRecord,
    )?;
    Ok(condition)
}

enum DisplayEntry {
    KeyValue { name: syn::Ident, value: Expr },
    VisibleWhen { name: syn::Ident, condition: Expr },
    Flag(syn::Ident),
}

impl Parse for PropertyDisplay {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut out = Self::default();
        let mut seen = HashSet::new();
        let entries: Punctuated<DisplayEntry, Token![,]> = Punctuated::parse_terminated(input)?;
        for entry in entries {
            let name = match &entry {
                DisplayEntry::KeyValue { name, .. }
                | DisplayEntry::VisibleWhen { name, .. }
                | DisplayEntry::Flag(name) => name,
            };
            record_setting(&mut seen, &name.to_string(), name.span())?;
            match entry {
                DisplayEntry::KeyValue { name, value } => {
                    let key = name.to_string();
                    match key.as_str() {
                        "label" => {
                            out.label = Some(expr_string_lit(&value, &name, "display(label)")?);
                        },
                        "description" => {
                            out.description =
                                Some(expr_string_lit(&value, &name, "display(description)")?);
                        },
                        "placeholder" => {
                            out.placeholder =
                                Some(expr_string_lit(&value, &name, "display(placeholder)")?);
                        },
                        "hint" => out.hint = Some(expr_string_lit(&value, &name, "display(hint)")?),
                        "group" => {
                            out.group = Some(expr_string_lit(&value, &name, "display(group)")?);
                        },
                        "widget" => out.widget = Some(parse_widget(&value, name.span())?),
                        "example" => {
                            return Err(syn::Error::new(
                                name.span(),
                                "`display(example = ...)` requires schema-owned presentation \
                                 example storage and is not implemented by this derive yet",
                            ));
                        },
                        other => {
                            return Err(syn::Error::new(
                                name.span(),
                                format!("unknown #[property(display(..))] key `{other}`"),
                            ));
                        },
                    }
                },
                DisplayEntry::VisibleWhen { condition, .. } => out.visible_when = Some(condition),
                DisplayEntry::Flag(name) => match name.to_string().as_str() {
                    "hidden" => out.hidden = true,
                    "visible_when" => return Err(missing_condition(&name)),
                    other => {
                        return Err(syn::Error::new(
                            name.span(),
                            format!("unknown #[property(display(..))] flag `{other}`"),
                        ));
                    },
                },
            }
        }
        Ok(out)
    }
}

impl Parse for DisplayEntry {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name: syn::Ident = input.parse()?;
        if input.peek(Token![=]) {
            input.parse::<Token![=]>()?;
            Ok(Self::KeyValue {
                name,
                value: input.parse()?,
            })
        } else if input.peek(syn::token::Paren) {
            if name != "visible_when" {
                return Err(syn::Error::new(
                    name.span(),
                    format!("display flag `{name}` does not accept arguments"),
                ));
            }
            Ok(Self::VisibleWhen {
                condition: parse_condition(input)?,
                name,
            })
        } else {
            Ok(Self::Flag(name))
        }
    }
}

enum InputEntry {
    KeyValue { name: syn::Ident, value: syn::Ident },
    Default { name: syn::Ident, value: Expr },
    RequiredWhen { name: syn::Ident, condition: Expr },
    Flag(syn::Ident),
}

impl Parse for PropertyInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut out = Self::default();
        let mut seen = HashSet::new();
        let entries: Punctuated<InputEntry, Token![,]> = Punctuated::parse_terminated(input)?;
        for entry in entries {
            let name = match &entry {
                InputEntry::KeyValue { name, .. }
                | InputEntry::Default { name, .. }
                | InputEntry::RequiredWhen { name, .. }
                | InputEntry::Flag(name) => name,
            };
            record_setting(&mut seen, &name.to_string(), name.span())?;
            match entry {
                InputEntry::Default { value, .. } => {
                    out.default = Some(DefaultLit::from_expression(&value)?);
                },
                InputEntry::RequiredWhen { condition, .. } => out.required_when = Some(condition),
                InputEntry::Flag(name) => match name.to_string().as_str() {
                    "required" => out.required = true,
                    "secret" => out.secret = true,
                    "required_when" => return Err(missing_condition(&name)),
                    other => {
                        return Err(syn::Error::new(
                            name.span(),
                            format!("unknown #[property(input(..))] flag `{other}`"),
                        ));
                    },
                },
                InputEntry::KeyValue { name, value } => {
                    if !name.to_string().eq("expressions") {
                        return Err(syn::Error::new(
                            name.span(),
                            format!("unknown #[property(input(..))] key `{name}`"),
                        ));
                    }
                    out.expressions = Some(match value.to_string().as_str() {
                        "allowed" => PropertyExpressionMode::Allowed,
                        "forbidden" => PropertyExpressionMode::Forbidden,
                        "required" => PropertyExpressionMode::Required,
                        other => {
                            return Err(syn::Error::new(
                                value.span(),
                                format!(
                                    "unknown expression mode `{other}`; expected allowed, forbidden, or required"
                                ),
                            ));
                        },
                    });
                },
            }
        }
        Ok(out)
    }
}

impl Parse for InputEntry {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name: syn::Ident = input.parse()?;
        if input.peek(Token![=]) {
            input.parse::<Token![=]>()?;
            if name == "default" {
                return Ok(Self::Default {
                    name,
                    value: input.parse()?,
                });
            }
            Ok(Self::KeyValue {
                name,
                value: input.parse()?,
            })
        } else if input.peek(syn::token::Paren) {
            if name != "required_when" {
                return Err(syn::Error::new(
                    name.span(),
                    format!("input flag `{name}` does not accept arguments"),
                ));
            }
            Ok(Self::RequiredWhen {
                condition: parse_condition(input)?,
                name,
            })
        } else {
            Ok(Self::Flag(name))
        }
    }
}

enum ValidateEntry {
    Flag(syn::Ident),
    Length {
        min: Option<usize>,
        max: Option<usize>,
    },
    Items {
        min: Option<u32>,
        max: Option<u32>,
    },
    Range {
        min: Option<i64>,
        max: Option<RangeUpperBound>,
    },
    Pattern(String),
    UniqueBy(String),
    File(FileLimits),
    MaxBytes(usize),
    Format(syn::Ident),
    Each(Box<ValidateAttrs>),
}

impl Parse for ValidateAttrs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let span = input.span();
        let mut out = Self::default();
        let mut non_empty = false;
        let mut seen = HashSet::new();
        let entries: Punctuated<SpannedEntry<ValidateEntry>, Token![,]> =
            Punctuated::parse_terminated(input)?;
        for entry in entries {
            let name = match &entry.value {
                ValidateEntry::Flag(name) => name.to_string(),
                ValidateEntry::Length { .. } => "length".to_owned(),
                ValidateEntry::Items { .. } => "items".to_owned(),
                ValidateEntry::Range { .. } => "range".to_owned(),
                ValidateEntry::Pattern(_) => "pattern".to_owned(),
                ValidateEntry::UniqueBy(_) => "unique_by".to_owned(),
                ValidateEntry::File(_) => "file".to_owned(),
                ValidateEntry::MaxBytes(_) => "max_bytes".to_owned(),
                ValidateEntry::Format(_) => "format".to_owned(),
                ValidateEntry::Each(_) => "each".to_owned(),
            };
            record_setting(&mut seen, &name, entry.span)?;
            match entry.value {
                ValidateEntry::Flag(name) => match name.to_string().as_str() {
                    "non_empty" => non_empty = true,
                    "unique" => out.unique = true,
                    "url" => out.url = true,
                    "email" => out.email = true,
                    other => {
                        return Err(syn::Error::new(
                            name.span(),
                            format!("unknown #[property(validate(..))] flag `{other}`"),
                        ));
                    },
                },
                ValidateEntry::Length { min, max } => {
                    out.min_length = min;
                    out.max_length = max;
                },
                ValidateEntry::Items { min, max } => {
                    out.min_items = min;
                    out.max_items = max;
                },
                ValidateEntry::Range { min, max } => {
                    out.min = min;
                    out.max = max;
                },
                ValidateEntry::Pattern(pattern) => out.pattern = Some(pattern),
                ValidateEntry::UniqueBy(key) => out.unique_by = Some(key),
                ValidateEntry::File(limits) => out.file = Some(limits),
                ValidateEntry::MaxBytes(count) => out.max_bytes = Some(count),
                ValidateEntry::Format(format) => out.format = Some(format),
                ValidateEntry::Each(rules) => out.each = Some(rules),
            }
        }
        if non_empty {
            out.min_length = Some(out.min_length.unwrap_or(0).max(1));
        }
        if let (Some(min), Some(max)) = (out.min_length, out.max_length)
            && min > max
        {
            return Err(syn::Error::new(
                span,
                "length minimum exceeds maximum after combining non_empty and length bounds",
            ));
        }
        Ok(out)
    }
}

/// The `TextFormat` variant behind its wire name.
fn text_format(name: &syn::Ident) -> syn::Result<syn::Ident> {
    let variant = match name.to_string().as_str() {
        "date" => "Date",
        "time" => "Time",
        "date_time" => "DateTime",
        "duration" => "Duration",
        "decimal" => "Decimal",
        "int64" => "Int64",
        "uuid" => "Uuid",
        other => {
            return Err(syn::Error::new(
                name.span(),
                format!(
                    "unknown format `{other}`; expected one of: date, time, date_time, duration, \
                     decimal, int64, uuid"
                ),
            ));
        },
    };
    Ok(syn::Ident::new(variant, name.span()))
}

impl Parse for ValidateEntry {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name: syn::Ident = input.parse()?;
        let key = name.to_string();
        if input.peek(syn::token::Paren) {
            let content;
            syn::parenthesized!(content in input);
            match key.as_str() {
                "items" => parse_items(&content),
                "file" => parse_file(&content),
                "each" => {
                    if content.is_empty() {
                        return Err(syn::Error::new(
                            name.span(),
                            "each requires at least one rule",
                        ));
                    }
                    let rules: ValidateAttrs = content.parse()?;
                    if rules.file.is_some() {
                        return Err(syn::Error::new(
                            name.span(),
                            "`file(..)` on a list already limits each file, so it stands outside `each(..)`",
                        ));
                    }
                    Ok(Self::Each(Box::new(rules)))
                },
                "unique" => Err(syn::Error::new(
                    name.span(),
                    "validation flag `unique` does not accept arguments",
                )),
                "unique_by" => {
                    // The key as submitted, which may be a Rust keyword.
                    let key = content.call(syn::Ident::parse_any)?;
                    if !content.is_empty() {
                        return Err(content.error("`unique_by` takes one key of the list item"));
                    }
                    Ok(Self::UniqueBy(key.unraw().to_string()))
                },
                "length" => parse_length(&content),
                "range" => parse_range(&content),
                other => Err(syn::Error::new(
                    name.span(),
                    format!("unknown #[property(validate(..))] function `{other}`"),
                )),
            }
        } else if input.peek(Token![=]) {
            input.parse::<Token![=]>()?;
            if key == "format" {
                return Ok(Self::Format(text_format(&input.parse()?)?));
            }
            let lit: Lit = input.parse()?;
            if key == "pattern" {
                Ok(Self::Pattern(string_lit(&lit, &name, "validate(pattern)")?))
            } else if key == "max_bytes" {
                let Lit::Int(count) = &lit else {
                    return Err(syn::Error::new(
                        lit.span(),
                        "max_bytes is a number of bytes",
                    ));
                };
                Ok(Self::MaxBytes(count.base10_parse()?))
            } else {
                Err(syn::Error::new(
                    name.span(),
                    format!("unknown #[property(validate(..))] option `{key}`"),
                ))
            }
        } else {
            Ok(Self::Flag(name))
        }
    }
}

fn parse_file(input: ParseStream) -> syn::Result<ValidateEntry> {
    let span = input.span();
    let mut limits = FileLimits::default();
    let mut seen = HashSet::new();
    while !input.is_empty() {
        let name: syn::Ident = input.parse()?;
        record_setting(&mut seen, &format!("file.{name}"), name.span())?;
        input.parse::<Token![=]>()?;
        if name == "accept" {
            limits.accept = Some(input.parse::<LitStr>()?.value());
        } else if name == "max_size" {
            let bytes: LitInt = input.parse()?;
            limits.max_size = Some(bytes.base10_parse().map_err(|_| {
                syn::Error::new(bytes.span(), "file max_size is a number of bytes")
            })?);
        } else {
            return Err(syn::Error::new(
                name.span(),
                "file key must be `accept` or `max_size`",
            ));
        }
        if !input.is_empty() {
            input.parse::<Token![,]>()?;
        }
    }
    if seen.is_empty() {
        return Err(syn::Error::new(
            span,
            "file requires `accept` or `max_size`",
        ));
    }
    Ok(ValidateEntry::File(limits))
}

fn parse_items(input: ParseStream) -> syn::Result<ValidateEntry> {
    let span = input.span();
    let entries: Punctuated<(syn::Ident, u32), Token![,]> = input.parse_terminated(
        |entry| {
            let name: syn::Ident = entry.parse()?;
            if name != "min" && name != "max" {
                return Err(syn::Error::new(
                    name.span(),
                    "items key must be `min` or `max`",
                ));
            }
            entry.parse::<Token![=]>()?;
            if entry.peek(Token![-]) {
                return Err(entry.error("item counts require a non-negative integer literal"));
            }
            let literal: LitInt = entry
                .parse()
                .map_err(|_| entry.error("item counts require a non-negative integer literal"))?;
            let count = literal.base10_parse::<u32>().map_err(|_| {
                syn::Error::new(
                    literal.span(),
                    "item count must fit in u32 (0..=4294967295)",
                )
            })?;
            Ok((name, count))
        },
        Token![,],
    )?;
    let mut min = None;
    let mut max = None;
    let mut seen = HashSet::new();
    for (name, count) in entries {
        record_setting(&mut seen, &format!("items.{name}"), name.span())?;
        if name == "min" {
            min = Some(count);
        } else {
            max = Some(count);
        }
    }
    if min.is_none() && max.is_none() {
        return Err(syn::Error::new(span, "items requires at least one bound"));
    }
    if let (Some(minimum), Some(maximum)) = (min, max)
        && minimum > maximum
    {
        return Err(syn::Error::new(span, "items minimum exceeds maximum"));
    }
    Ok(ValidateEntry::Items { min, max })
}

fn parse_widget(value: &Expr, span: Span) -> syn::Result<PropertyWidget> {
    let raw = match value {
        Expr::Path(path) if path.path.segments.len() == 1 => {
            path.path.segments[0].ident.to_string()
        },
        Expr::Lit(ExprLit {
            lit: Lit::Str(value),
            ..
        }) => value.value(),
        _ => {
            return Err(syn::Error::new(
                span,
                "`display(widget = ..)` expects a widget token such as `textarea`",
            ));
        },
    };
    Ok(match raw.as_str() {
        "auto" => PropertyWidget::Auto,
        "text" => PropertyWidget::Text,
        "textarea" => PropertyWidget::Textarea,
        "password" => PropertyWidget::Password,
        "number" => PropertyWidget::Number,
        "checkbox" => PropertyWidget::Checkbox,
        "select" => PropertyWidget::Select,
        "radio" => PropertyWidget::Radio,
        "object" => PropertyWidget::Object,
        "list" => PropertyWidget::List,
        "key_value" => PropertyWidget::KeyValue,
        other => {
            return Err(syn::Error::new(
                span,
                format!(
                    "unknown property widget `{other}`; expected auto, text, textarea, password, number, checkbox, select, radio, object, or list"
                ),
            ));
        },
    })
}

fn expr_string_lit(value: &Expr, name: &syn::Ident, field: &str) -> syn::Result<String> {
    if let Expr::Lit(ExprLit {
        lit: Lit::Str(value),
        ..
    }) = value
    {
        Ok(value.value())
    } else {
        Err(syn::Error::new(
            name.span(),
            format!("`{field}` expects a string literal"),
        ))
    }
}

fn string_lit(value: &Lit, name: &syn::Ident, field: &str) -> syn::Result<String> {
    if let Lit::Str(s) = value {
        Ok(s.value())
    } else {
        Err(syn::Error::new(
            name.span(),
            format!("`{field}` expects a string literal"),
        ))
    }
}

fn parse_length(input: ParseStream) -> syn::Result<ValidateEntry> {
    let span = input.span();
    let mut min = None;
    let mut max = None;
    let mut seen = HashSet::new();
    let entries: Punctuated<LengthEntry, Token![,]> = Punctuated::parse_terminated(input)?;
    for entry in entries {
        match entry {
            LengthEntry::Min(v, span) => {
                record_setting(&mut seen, "length.min", span)?;
                min = Some(v);
            },
            LengthEntry::Max(v, span) => {
                record_setting(&mut seen, "length.max", span)?;
                max = Some(v);
            },
        }
    }
    if min.is_none() && max.is_none() {
        return Err(syn::Error::new(span, "length requires at least one bound"));
    }
    if let (Some(min_v), Some(max_v)) = (min, max)
        && min_v > max_v
    {
        return Err(syn::Error::new(
            span,
            format!("`length(..)`: min ({min_v}) cannot exceed max ({max_v})"),
        ));
    }
    Ok(ValidateEntry::Length { min, max })
}

enum LengthEntry {
    Min(usize, Span),
    Max(usize, Span),
}

impl Parse for LengthEntry {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name: syn::Ident = input.parse()?;
        input.parse::<Token![=]>()?;
        let lit: LitInt = input.parse()?;
        let v: usize = lit.base10_parse()?;
        match name.to_string().as_str() {
            "min" => Ok(LengthEntry::Min(v, name.span())),
            "max" => Ok(LengthEntry::Max(v, name.span())),
            other => Err(syn::Error::new(
                name.span(),
                format!("`length(..)` key must be `min` or `max`, got `{other}`"),
            )),
        }
    }
}

fn parse_range(input: ParseStream) -> syn::Result<ValidateEntry> {
    let span = input.span();
    // Accept `min..=max`, `min..max`, or standalone ranges.
    let expr: Expr = input.parse()?;
    let (min, max) = match expr {
        Expr::Range(r) => {
            let min = match r.start.as_deref() {
                Some(start) => Some(integer_literal(start)?),
                None => None,
            };
            let max = match (r.end.as_deref(), r.limits) {
                (Some(end), syn::RangeLimits::Closed(_)) => {
                    Some(RangeUpperBound::Included(integer_literal(end)?))
                },
                (Some(end), syn::RangeLimits::HalfOpen(_)) => {
                    Some(RangeUpperBound::Excluded(integer_literal(end)?))
                },
                (None, _) => None,
            };
            (min, max)
        },
        other => {
            return Err(syn::Error::new_spanned(
                other,
                "`range(..)` expects a range expression",
            ));
        },
    };
    if min.is_none() && max.is_none() {
        return Err(syn::Error::new(span, "range requires at least one bound"));
    }
    if let (Some(min_v), Some(RangeUpperBound::Included(max_v))) = (min, max)
        && min_v > max_v
    {
        return Err(syn::Error::new(
            span,
            format!("`range(..)`: min ({min_v}) cannot exceed max ({max_v})"),
        ));
    }
    if let (Some(min_v), Some(RangeUpperBound::Excluded(max_v))) = (min, max)
        && min_v >= max_v
    {
        return Err(syn::Error::new(
            span,
            format!("`range(..)`: min ({min_v}) must be less than exclusive max ({max_v})"),
        ));
    }
    Ok(ValidateEntry::Range { min, max })
}

/// Whether the expression is a number with a minus sign.
fn is_negative_number(expression: &syn::ExprUnary) -> bool {
    matches!(expression.op, syn::UnOp::Neg(_))
        && matches!(
            &*expression.expr,
            Expr::Lit(ExprLit {
                lit: Lit::Int(_) | Lit::Float(_),
                ..
            })
        )
}

/// An integer literal, with a minus sign or without.
///
/// The error stands at the expression when it is not one or does not fit in
/// `i64`, so a bound is never dropped.
fn integer_literal(expression: &Expr) -> syn::Result<i64> {
    let (sign, literal) = match expression {
        Expr::Unary(negative) if is_negative_number(negative) => ("-", &*negative.expr),
        literal => ("", literal),
    };
    if let Expr::Lit(ExprLit {
        lit: Lit::Int(digits),
        ..
    }) = literal
    {
        // The sign belongs to the number: the smallest i64 has no positive twin.
        format!("{sign}{}", digits.base10_digits())
            .parse()
            .map_err(|error| syn::Error::new_spanned(expression, error))
    } else {
        Err(syn::Error::new_spanned(
            expression,
            "expected an integer literal",
        ))
    }
}

// ── Struct-level #[schema(...)] on #[derive(Schema)] ─────────────────────────

/// Options gathered from `#[schema(...)]` on the derive target struct.
#[derive(Default, Debug)]
pub(crate) struct SchemaStructAttrs {
    /// Field keys reserved against reuse (`#[schema(reserved("old_key"))]`). A
    /// reserved key may not be used by any field of this struct — the derive
    /// rejects a collision at expansion. Kept as `LitStr` so the span points at
    /// the offending literal in diagnostics.
    pub reserved: Vec<LitStr>,
    /// Checked-condition declarations scoped to this data record.
    pub conditions: Vec<(syn::Ident, Expr)>,
    /// What must hold for the record as a whole.
    pub rules: Vec<RecordRule>,
}

/// A rule over several fields of a record.
#[derive(Debug)]
pub(crate) enum RecordRule {
    /// `rule(C, message = "..")`.
    Condition {
        name: syn::Ident,
        condition: Expr,
        message: LitStr,
    },
    /// `at_least_one(a, b)`, `before(a, b)` and the like, with an optional message.
    Relation {
        name: syn::Ident,
        fields: Vec<syn::Ident>,
        message: Option<LitStr>,
    },
}

impl RecordRule {
    pub(crate) fn name(&self) -> &syn::Ident {
        match self {
            Self::Condition { name, .. } | Self::Relation { name, .. } => name,
        }
    }

    fn condition(name: syn::Ident, content: ParseStream) -> syn::Result<Self> {
        let condition = content.parse()?;
        nebula_macro_support::slot::validate_condition(
            &condition,
            nebula_macro_support::slot::ConditionScope::LocalRecord,
        )?;
        let message = if content.is_empty() {
            None
        } else {
            content.parse::<Token![,]>()?;
            parse_message(content)?
        };
        let Some(message) = message else {
            return Err(syn::Error::new(
                name.span(),
                "a rule needs the text that tells the person what to change: \
                 `rule(C, message = \"..\")`",
            ));
        };
        Ok(Self::Condition {
            name,
            condition,
            message,
        })
    }

    fn relation(name: syn::Ident, content: ParseStream) -> syn::Result<Self> {
        let mut fields: Vec<syn::Ident> = Vec::new();
        let mut message = None;
        while !content.is_empty() {
            if content.peek2(Token![=]) {
                message = parse_message(content)?;
                break;
            }
            let field = content.call(syn::Ident::parse_any)?;
            if fields.contains(&field) {
                return Err(syn::Error::new(
                    field.span(),
                    format!("`{name}` names this field twice"),
                ));
            }
            fields.push(field);
            if !content.is_empty() {
                content.parse::<Token![,]>()?;
            }
        }
        if fields.len() < 2 {
            return Err(syn::Error::new(
                name.span(),
                format!("`{name}` needs two or more fields, for example `{name}(email, phone)`"),
            ));
        }
        Ok(Self::Relation {
            name,
            fields,
            message,
        })
    }
}

/// `message = ".."` as the last setting of a rule; `None` at the end of input.
fn parse_message(content: ParseStream) -> syn::Result<Option<LitStr>> {
    if content.is_empty() {
        return Ok(None);
    }
    let key: syn::Ident = content.parse()?;
    if key != "message" {
        return Err(syn::Error::new(key.span(), "expected `message = \"..\"`"));
    }
    content.parse::<Token![=]>()?;
    let message: LitStr = content.parse()?;
    if message.value().trim().is_empty() {
        return Err(syn::Error::new(message.span(), "the message is empty"));
    }
    if content.peek(Token![,]) {
        content.parse::<Token![,]>()?;
    }
    if !content.is_empty() {
        return Err(content.error("`message` comes last"));
    }
    Ok(Some(message))
}

impl SchemaStructAttrs {
    pub(crate) fn from_attrs(attrs: &[Attribute]) -> syn::Result<Self> {
        let mut out = Self::default();
        for attr in attrs.iter().filter(|a| a.path().is_ident("schema")) {
            let entries: Punctuated<SchemaEntry, Token![,]> =
                attr.parse_args_with(Punctuated::parse_terminated)?;
            for entry in entries {
                entry.apply(&mut out)?;
            }
        }
        Ok(out)
    }
}

enum SchemaEntry {
    Reserved { keys: Vec<LitStr> },
    Condition { name: syn::Ident, expression: Expr },
    Rule(RecordRule),
}

impl SchemaEntry {
    fn apply(self, out: &mut SchemaStructAttrs) -> syn::Result<()> {
        match self {
            Self::Reserved { keys } => {
                out.reserved.extend(keys);
            },
            Self::Condition { name, expression } => {
                if out.conditions.iter().any(|(existing, _)| existing == &name) {
                    return Err(syn::Error::new(name.span(), "duplicate named condition"));
                }
                crate::derive_schema::check_field_key(&name.to_string(), name.span())?;
                nebula_macro_support::slot::validate_condition(
                    &expression,
                    nebula_macro_support::slot::ConditionScope::LocalRecord,
                )?;
                out.conditions.push((name, expression));
            },
            Self::Rule(rule) => out.rules.push(rule),
        }
        Ok(())
    }
}

impl Parse for SchemaEntry {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name: syn::Ident = input.parse()?;

        // List-form options: `reserved("a", "b")`.
        if input.peek(syn::token::Paren) {
            let content;
            syn::parenthesized!(content in input);
            if name == "condition" {
                let name = content.parse()?;
                content.parse::<Token![,]>()?;
                let expression = content.parse()?;
                if !content.is_empty() {
                    return Err(
                        content.error("condition requires a name and one checked expression")
                    );
                }
                return Ok(Self::Condition { name, expression });
            }
            if name == "rule" {
                return RecordRule::condition(name, &content).map(Self::Rule);
            }
            if crate::named_conditions::relation_kind(&name).is_some() {
                return RecordRule::relation(name, &content).map(Self::Rule);
            }
            let keys: Punctuated<LitStr, Token![,]> =
                content.parse_terminated(<LitStr as Parse>::parse, Token![,])?;
            return match name.to_string().as_str() {
                "reserved" => Ok(Self::Reserved {
                    keys: keys.into_iter().collect(),
                }),
                other => Err(syn::Error::new(
                    name.span(),
                    format!(
                        "unknown list-form #[schema(..)] option `{other}`; expected reserved, \
                         condition, rule, at_least_one, exactly_one, at_most_one, before or ordered"
                    ),
                )),
            };
        }

        // No option takes the assignment form; parse it anyway to point at the
        // right syntax.
        if !input.peek(Token![=]) {
            return Err(syn::Error::new(
                name.span(),
                "expected `#[schema(reserved(\"...\"))]` or `#[schema(condition(name, expr))]`",
            ));
        }
        input.parse::<Token![=]>()?;
        let _value: LitStr = input.parse()?;
        match name.to_string().as_str() {
            "custom" => Err(syn::Error::new(
                name.span(),
                "#[schema(custom)] was removed: no evaluator ever ran its expression, so \
                 every value of the schema failed full validation",
            )),
            // `reserved` is a valid option used with the wrong (assignment) form —
            // point at the list syntax instead of claiming the option is unknown.
            "reserved" => Err(syn::Error::new(
                name.span(),
                "#[schema(reserved)] requires list syntax: write `reserved(\"key\")`, \
                 not `reserved = \"key\"`",
            )),
            other => Err(syn::Error::new(
                name.span(),
                format!("unknown #[schema(..)] option `{other}`"),
            )),
        }
    }
}

// ── serde-attribute alignment (#[serde(rename / rename_all / skip / flatten)]) ──
//
// The schema key MUST equal the serde wire key, otherwise the validator checks a
// field the deserializer never produces. The derives read the relevant
// `#[serde(...)]` attributes directly. `rename_all` reproduces serde_derive's own
// case algorithm EXACTLY — `apply_to_field` for struct fields and the separate,
// naive `apply_to_variant` for enum variants (the two genuinely differ: serde's
// `snake_case` for a variant inserts `_` before every capital, so `HTTPProxy`
// becomes `h_t_t_p_proxy`, not `http_proxy`). Only an exact copy round-trips; a
// round-trip invariant test pins this. Unsupported rules are a compile error,
// never a silent guess.

/// serde `rename_all` case rule, restricted to serde's documented set.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RenameRule {
    Lower,
    Upper,
    Pascal,
    Camel,
    Snake,
    ScreamingSnake,
    Kebab,
    ScreamingKebab,
}

impl RenameRule {
    pub(crate) fn parse(value: &str, span: Span) -> syn::Result<Self> {
        Ok(match value {
            "lowercase" => Self::Lower,
            "UPPERCASE" => Self::Upper,
            "PascalCase" => Self::Pascal,
            "camelCase" => Self::Camel,
            "snake_case" => Self::Snake,
            "SCREAMING_SNAKE_CASE" => Self::ScreamingSnake,
            "kebab-case" => Self::Kebab,
            "SCREAMING-KEBAB-CASE" => Self::ScreamingKebab,
            other => {
                return Err(syn::Error::new(
                    span,
                    format!(
                        "#[serde(rename_all = \"{other}\")] is not supported by the schema derive; \
                         supported: lowercase, UPPERCASE, PascalCase, camelCase, snake_case, \
                         SCREAMING_SNAKE_CASE, kebab-case, SCREAMING-KEBAB-CASE"
                    ),
                ));
            },
        })
    }

    /// Apply the rule to a struct **field** name, exactly as serde_derive does
    /// (`serde_derive_internals::case::RenameRule::apply_to_field`). The caller
    /// strips any raw-ident prefix first.
    pub(crate) fn apply_to_field(self, field: &str) -> String {
        match self {
            // Fields are already lowercase snake_case, so serde leaves these as-is.
            Self::Lower | Self::Snake => field.to_owned(),
            Self::Upper | Self::ScreamingSnake => field.to_ascii_uppercase(),
            Self::Pascal => {
                let mut pascal = String::new();
                let mut capitalize = true;
                for ch in field.chars() {
                    if ch == '_' {
                        capitalize = true;
                    } else if capitalize {
                        pascal.push(ch.to_ascii_uppercase());
                        capitalize = false;
                    } else {
                        pascal.push(ch);
                    }
                }
                pascal
            },
            Self::Camel => lower_first(&Self::Pascal.apply_to_field(field)),
            Self::Kebab => field.replace('_', "-"),
            Self::ScreamingKebab => Self::ScreamingSnake.apply_to_field(field).replace('_', "-"),
        }
    }

    /// Apply the rule to an enum **variant** name, exactly as serde_derive does
    /// (`serde_derive_internals::case::RenameRule::apply_to_variant`). This is NOT
    /// the same as [`Self::apply_to_field`]: serde's `snake_case` for a variant
    /// inserts an underscore before *every* uppercase letter (no acronym
    /// grouping), so `HTTPProxy` becomes `h_t_t_p_proxy`. The caller strips any
    /// raw-ident prefix first.
    pub(crate) fn apply_to_variant(self, variant: &str) -> String {
        match self {
            Self::Pascal => variant.to_owned(),
            Self::Lower => variant.to_ascii_lowercase(),
            Self::Upper => variant.to_ascii_uppercase(),
            Self::Camel => lower_first(variant),
            Self::Snake => {
                let mut snake = String::new();
                for (i, ch) in variant.char_indices() {
                    if i > 0 && ch.is_uppercase() {
                        snake.push('_');
                    }
                    snake.push(ch.to_ascii_lowercase());
                }
                snake
            },
            Self::ScreamingSnake => Self::Snake.apply_to_variant(variant).to_ascii_uppercase(),
            Self::Kebab => Self::Snake.apply_to_variant(variant).replace('_', "-"),
            Self::ScreamingKebab => Self::ScreamingSnake
                .apply_to_variant(variant)
                .replace('_', "-"),
        }
    }
}

/// Lowercase only the first character (`UserName` → `userName`), char-boundary
/// safe — mirrors serde's `camelCase` first-letter lowering without its byte
/// slicing (which would panic on a non-ASCII leading char).
fn lower_first(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_ascii_lowercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

/// The subset of `#[serde(...)]` attributes the schema derive reads: the ones
/// that affect the schema key (`rename_all`, `rename`, `skip`, `flatten`) plus
/// `alias`, which does not change the key but is an alternative wire key serde
/// still deserializes into the field — so a reserved key must also reject it.
#[derive(Default)]
pub(crate) struct SerdeAttrs {
    pub rename_all: Option<RenameRule>,
    pub rename: Option<String>,
    pub skip: bool,
    /// `Some(span)` when `#[serde(flatten)]` is present: the fields of the member
    /// stand next to those of the record.
    pub flatten_span: Option<Span>,
    /// `#[serde(alias = "..")]` keys (deserialize-only alternative wire keys).
    /// Empty unless the field carries one or more aliases.
    pub aliases: Vec<String>,
    /// `#[serde(tag = "..")]` — the discriminant key. On an enum container this
    /// selects internally- (no `content`) or adjacently- (`with content`) tagged
    /// representation; the union derive reads it to record `SerdeTagging`.
    pub tag: Option<String>,
    /// `#[serde(content = "..")]` — the payload key for adjacent tagging.
    pub content: Option<String>,
    /// `#[serde(untagged)]` — present on the enum container.
    pub untagged: bool,
    /// `Some(span)` when `#[serde(rename_all_fields = ..)]` is present on an enum
    /// container. The union derive does not yet honor it (it would rename every
    /// struct-variant field), so it is rejected rather than silently ignored —
    /// ignoring it would desync the schema key from the wire key (a C1 break).
    pub rename_all_fields_span: Option<Span>,
    /// `#[serde(transparent)]` on the container.
    pub transparent: bool,
    /// `#[serde(default)]` or `#[serde(default = "..")]`.
    pub default: Option<SerdeDefault>,
    /// The first option that changes the wire shape in a way the schema cannot
    /// state.
    unsupported: Option<syn::Error>,
}

/// What serde puts in place of an absent key.
pub(crate) enum SerdeDefault {
    /// `Default::default()`.
    Trait(Span),
    /// A function named by path.
    Provider(syn::Path),
}

impl SerdeDefault {
    pub(crate) fn span(&self) -> Span {
        match self {
            Self::Trait(span) => *span,
            Self::Provider(path) => path.span(),
        }
    }
}

impl SerdeAttrs {
    /// Refuse an option that would let serde read or write another shape than
    /// the schema states.
    pub(crate) fn ensure_supported(&self) -> syn::Result<()> {
        self.unsupported.clone().map_or(Ok(()), Err)
    }

    pub(crate) fn from_attrs(attrs: &[Attribute]) -> syn::Result<Self> {
        let mut out = Self::default();
        for attr in attrs.iter().filter(|a| a.path().is_ident("serde")) {
            let metas: Punctuated<Meta, Token![,]> =
                attr.parse_args_with(Punctuated::parse_terminated)?;
            for meta in &metas {
                match meta {
                    Meta::NameValue(nv) if nv.path.is_ident("rename_all") => {
                        out.rename_all = Some(RenameRule::parse(
                            &expr_str(&nv.value, "rename_all")?,
                            nv.span(),
                        )?);
                    },
                    Meta::NameValue(nv) if nv.path.is_ident("rename") => {
                        out.rename = Some(expr_str(&nv.value, "rename")?);
                    },
                    Meta::NameValue(nv) if nv.path.is_ident("alias") => {
                        out.aliases.push(expr_str(&nv.value, "alias")?);
                    },
                    Meta::NameValue(nv) if nv.path.is_ident("tag") => {
                        out.tag = Some(expr_str(&nv.value, "tag")?);
                    },
                    Meta::NameValue(nv) if nv.path.is_ident("content") => {
                        out.content = Some(expr_str(&nv.value, "content")?);
                    },
                    Meta::Path(p) if p.is_ident("untagged") => {
                        out.untagged = true;
                    },
                    Meta::NameValue(nv) if nv.path.is_ident("rename_all_fields") => {
                        out.rename_all_fields_span = Some(nv.span());
                    },
                    Meta::Path(p) if p.is_ident("skip") || p.is_ident("skip_deserializing") => {
                        out.skip = true;
                    },
                    Meta::Path(p) if p.is_ident("flatten") => {
                        out.flatten_span = Some(p.span());
                    },
                    Meta::List(l) if l.path.is_ident("rename") => {
                        return Err(syn::Error::new_spanned(
                            l,
                            "#[serde(rename(serialize = .., deserialize = ..))] split names are not \
                             yet honored by the schema derive; use a single `#[serde(rename = \"..\")]`",
                        ));
                    },
                    Meta::List(l) if l.path.is_ident("rename_all") => {
                        return Err(syn::Error::new_spanned(
                            l,
                            "#[serde(rename_all(serialize = .., deserialize = ..))] split rules are \
                             not yet honored by the schema derive; use a single \
                             `#[serde(rename_all = \"..\")]`",
                        ));
                    },
                    Meta::Path(p) if p.is_ident("transparent") => out.transparent = true,
                    Meta::Path(p) if p.is_ident("default") => {
                        out.default = Some(SerdeDefault::Trait(p.span()));
                    },
                    Meta::NameValue(nv) if nv.path.is_ident("default") => {
                        let mut provider: syn::Path =
                            syn::parse_str(&expr_str(&nv.value, "default")?)?;
                        // Errors about the function point at the authored attribute.
                        for segment in &mut provider.segments {
                            segment.ident.set_span(nv.value.span());
                        }
                        out.default = Some(SerdeDefault::Provider(provider));
                    },
                    Meta::NameValue(nv) if nv.path.is_ident("skip_serializing_if") => {
                        if !asks_for_absence(&expr_str(&nv.value, "skip_serializing_if")?) {
                            out.refuse(
                                nv,
                                "skip_serializing_if takes only Option::is_none or Patch::is_keep here: \
                                 with another function a required field can be missing from the output",
                            );
                        }
                    },
                    // These do not change the shape on the wire.
                    meta if [
                        "borrow",
                        "bound",
                        "crate",
                        "deny_unknown_fields",
                        "skip_serializing",
                    ]
                    .iter()
                    .any(|name| meta.path().is_ident(name)) => {},
                    _ => out.refuse(
                        meta,
                        "the schema cannot state what this serde option does to the value; \
                         implement HasSchema by hand",
                    ),
                }
            }
        }
        Ok(out)
    }

    fn refuse(&mut self, option: &impl quote::ToTokens, message: &str) {
        self.unsupported
            .get_or_insert_with(|| syn::Error::new_spanned(option, message));
    }
}

/// Whether the path names `Option::is_none` or `Patch::is_keep`, in short or in
/// full.
fn asks_for_absence(path: &str) -> bool {
    let path = path.replace(' ', "");
    let path = path.trim_start_matches("::");
    matches!(
        path,
        "Option::is_none" | "std::option::Option::is_none" | "core::option::Option::is_none"
    ) || path == "Patch::is_keep"
        || path.ends_with("::Patch::is_keep")
}

/// Extract a string literal from a `name = "value"` serde meta.
fn expr_str(value: &Expr, attr_name: &str) -> syn::Result<String> {
    if let Expr::Lit(ExprLit {
        lit: Lit::Str(s), ..
    }) = value
    {
        Ok(s.value())
    } else {
        Err(syn::Error::new_spanned(
            value,
            format!("#[serde({attr_name} = ..)] expects a string literal"),
        ))
    }
}
