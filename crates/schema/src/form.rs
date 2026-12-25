//! Renderable form descriptions projected from admitted schemas.
//!
//! [`ValidSchema::form`] is the contract a client needs to draw the
//! configuration form of a credential, an action or a resource without knowing
//! the Rust type behind it: fields in declaration order, labels, groups,
//! widgets, defaults, checkable constraints, and the conditions under which a
//! field is shown or required.
//!
//! It is a projection, not a second schema. JSON Schema stays the
//! interoperability export; it has no place for field order, groups, widgets or
//! conditions. Neither one replaces server validation: a submitted value is
//! still validated against the admitted schema.
//!
//! The wire format is described in `docs/FORM_SCHEMA.md`.

use std::cmp::Ordering;

use nebula_validator::{
    DeferredRule, DiagnosticDisclosure, Predicate, RelationKind, RuleRef, RuleView, TextFormat,
    ValueRule, foundation::FieldPath as DataPath,
};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};

use crate::{
    BooleanWidget, CodeWidget, ExpressionMode, FieldPath, InputHint, ListWidget, NoticeSeverity,
    NumberWidget, ObjectWidget, Property, RequiredMode, RootShape, Rule, ScalarKind, SecretWidget,
    SelectOption, SelectWidget, SerdeTagging, StringWidget, UseTarget, ValidSchema,
    ValidationReport, VisibilityMode,
    context::field_subtree_has_secret,
    embed::{MODE_PAYLOAD_KEY, MODE_SELECTOR_KEY},
    field::{ModeField, ModeVariant},
    field_tree::declared_value_path,
};

/// Version of the serialized [`FormSchema`] contract.
///
/// It is independent of [`SCHEMA_WIRE_VERSION`](crate::SCHEMA_WIRE_VERSION):
/// the stored schema can evolve without changing what a form client reads.
pub const FORM_SCHEMA_VERSION: u16 = 2;

/// A complete, ordered description of a configuration form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FormSchema {
    /// The [`FORM_SCHEMA_VERSION`] this document was written with.
    pub version: u16,
    /// What the form edits.
    pub root: FormRoot,
    /// What must hold between the fields of the value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<FormRule>,
    /// The server also checks rules about the value as a whole that this
    /// document does not describe, so a locally valid form can be rejected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub server_rules: bool,
}

/// The shape of the value a form produces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum FormRoot {
    /// Nothing to configure: the submitted value is `null`.
    None,
    /// An object with these fields, in display order.
    Fields {
        /// The declared fields.
        fields: Vec<FormField>,
    },
    /// Exactly one of several alternatives.
    Choice {
        /// How the chosen alternative is written on the wire.
        tagging: SerdeTagging,
        /// The alternative to preselect.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_variant: Option<String>,
        /// The alternatives, in display order.
        variants: Vec<FormVariant>,
    },
    /// A single scalar without field names.
    Value {
        /// The scalar type.
        scalar: ScalarKind,
        /// Checkable constraints.
        #[serde(default, skip_serializing_if = "FormConstraints::is_empty")]
        constraints: Box<FormConstraints>,
    },
    /// Any JSON value; offer a raw editor.
    Any,
}

/// One alternative of a [`FormRoot::Choice`] or [`FormInput::Mode`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FormVariant {
    /// The wire key that selects the alternative.
    pub key: String,
    /// The author's label.
    pub label: String,
    /// The input for the alternative's payload; absent when it carries none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Box<FormField>>,
}

/// One input of a form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FormField {
    /// The key to submit the value under.
    pub key: String,
    /// The author's label, or a readable form of the key when none was given.
    pub label: String,
    /// Help text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Text for an empty input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// The value to prefill and submit. Never present for a secret or for a
    /// field that contains one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    /// Section the field belongs to; adjacent fields share a section by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// When the field is shown.
    pub visible: FormPolicy,
    /// When a value must be supplied, whether or not the field is shown.
    pub required: FormPolicy,
    /// Whether the value may be, or must be, an expression.
    pub expression: ExpressionMode,
    /// Constraints a client can check before submitting.
    #[serde(default, skip_serializing_if = "FormConstraints::is_empty")]
    pub constraints: Box<FormConstraints>,
    /// What must hold when this field has a value, mostly between the fields of
    /// an object.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<FormRule>,
    /// The server also checks rules on this field that `constraints` and `rules`
    /// do not describe.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub server_rules: bool,
    /// The kind of input and its presentation.
    pub input: FormInput,
}

/// Whether something applies always, never, or under a condition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FormPolicy {
    /// Applies unconditionally.
    Always,
    /// Does not apply.
    Never,
    /// Applies while the condition holds.
    When(FormCondition),
}

/// Something that must hold for the submitted value, else the server refuses it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FormRule {
    /// What must hold.
    pub condition: FormCondition,
    /// The author's text for the person when it does not. Without one a client
    /// explains the condition itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// A condition over the submitted value.
///
/// Every `path` is a JSON Pointer from the root of the value the form submits,
/// in which a segment `*` is the list row that holds the field: for the field at
/// `/to/1/address` the path `/to/*/kind` reads `/to/1/kind`.
/// A missing value satisfies only `ne` and `empty`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
#[non_exhaustive]
#[expect(
    missing_docs,
    reason = "operand names repeat the operator documented on each variant"
)]
pub enum FormCondition {
    /// The value equals `value`.
    Eq { path: String, value: Value },
    /// The value is missing or differs from `value`.
    Ne { path: String, value: Value },
    /// The number is greater than `value`.
    Gt { path: String, value: Number },
    /// The number is at least `value`.
    Gte { path: String, value: Number },
    /// The number is less than `value`.
    Lt { path: String, value: Number },
    /// The number is at most `value`.
    Lte { path: String, value: Number },
    /// The value is one of `values`.
    In { path: String, values: Vec<Value> },
    /// The value is `true`.
    IsTrue { path: String },
    /// The value is `false`.
    IsFalse { path: String },
    /// The value is present and is not null, `""` or `[]`.
    Set { path: String },
    /// The value is missing, null, `""` or `[]`.
    Empty { path: String },
    /// The string contains the substring, or the array contains the item.
    Contains { path: String, value: Value },
    /// The string matches the regular expression.
    Matches { path: String, pattern: String },
    /// One or more of the values are there, as `set` understands it.
    AtLeastOne { paths: Vec<String> },
    /// One of the values is there and the others are not.
    ExactlyOne { paths: Vec<String> },
    /// None of the values or one of them is there.
    AtMostOne { paths: Vec<String> },
    /// Of the values that are there, each comes before the next one.
    Before { paths: Vec<String> },
    /// Of the values that are there, none comes after the next one.
    Ordered { paths: Vec<String> },
    /// Every condition holds.
    All { conditions: Vec<FormCondition> },
    /// At least one condition holds.
    Any { conditions: Vec<FormCondition> },
    /// The condition does not hold.
    Not { condition: Box<FormCondition> },
}

/// Constraints a client can check without the server.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct FormConstraints {
    /// Minimum string length in characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_length: Option<usize>,
    /// Maximum string length in characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_length: Option<usize>,
    /// Most bytes that the string may take in UTF-8.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
    /// Regular expression the string must match.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Well-known string format.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<FormFormat>,
    /// Inclusive minimum.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<Number>,
    /// Inclusive maximum.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<Number>,
    /// Exclusive minimum.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub greater_than: Option<Number>,
    /// Exclusive maximum.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub less_than: Option<Number>,
    /// Closed set of accepted values.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub one_of: Option<Vec<Value>>,
    /// Minimum number of list items.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_items: Option<usize>,
    /// Maximum number of list items.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_items: Option<usize>,
    /// Pointer inside a list item to a value that no two items may share.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique_by: Option<String>,
}

/// Well-known string formats of [`FormConstraints`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FormFormat {
    /// An email address.
    Email,
    /// An `http://` or `https://` address whose host contains a dot, so
    /// `http://localhost` is refused.
    Url,
    /// A calendar date: `2026-12-23`.
    Date,
    /// A time of day without a zone: `09:30:00`. The seconds are required.
    Time,
    /// An instant with its offset: `2026-12-23T09:30:00+03:00`.
    DateTime,
    /// A length of time: `P2W`, `P1DT12H`, `PT30S`.
    Duration,
    /// An exact decimal number: `-12.50`.
    Decimal,
    /// A whole number that fits 64 bits.
    Int64,
    /// A hyphenated UUID.
    Uuid,
}

impl FormFormat {
    const fn of(format: TextFormat) -> Option<Self> {
        Some(match format {
            TextFormat::Date => Self::Date,
            TextFormat::Time => Self::Time,
            TextFormat::DateTime => Self::DateTime,
            TextFormat::Duration => Self::Duration,
            TextFormat::Decimal => Self::Decimal,
            TextFormat::Int64 => Self::Int64,
            TextFormat::Uuid => Self::Uuid,
            _ => return None,
        })
    }
}

/// The kind of input that edits a field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum FormInput {
    /// Text.
    String {
        /// What the text means.
        hint: InputHint,
        /// Presentation.
        widget: StringWidget,
    },
    /// Text that must be masked and never echoed back.
    Secret {
        /// Presentation.
        widget: SecretWidget,
        /// How many trailing characters a stored value may reveal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reveal_last: Option<u8>,
    },
    /// A number.
    Number {
        /// Only whole numbers are accepted.
        integer: bool,
        /// Presentation.
        widget: NumberWidget,
        /// Increment for steppers and sliders.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<Number>,
    },
    /// True or false.
    Boolean {
        /// Presentation.
        widget: BooleanWidget,
    },
    /// A choice from a list of options.
    Select {
        /// Options known in advance.
        options: Vec<SelectOption>,
        /// Where the remaining options come from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<FormOptionSource>,
        /// The value is an array of chosen options.
        multiple: bool,
        /// Values outside the options are accepted.
        allow_custom: bool,
        /// The type of a value outside the options, when it is declared.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_type: Option<ScalarKind>,
        /// Offer a search box.
        searchable: bool,
        /// Presentation.
        widget: SelectWidget,
    },
    /// A nested object.
    Object {
        /// The nested fields, in display order.
        fields: Vec<FormField>,
        /// Presentation.
        widget: ObjectWidget,
    },
    /// A list.
    List {
        /// The input for one item; its key is not part of the value.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<Box<FormField>>,
        /// Items must differ.
        unique: bool,
        /// Presentation.
        widget: ListWidget,
    },
    /// One of several alternatives, submitted as `{"mode": key, "value": payload}`.
    Mode {
        /// The alternative to preselect.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_variant: Option<String>,
        /// The alternatives, in display order.
        variants: Vec<FormVariant>,
    },
    /// Source code.
    Code {
        /// Language identifier for highlighting.
        language: String,
        /// Presentation.
        widget: CodeWidget,
    },
    /// A file.
    File {
        /// Accepted types, as in the `accept` attribute of an HTML file input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accept: Option<String>,
        /// Maximum size of the content in bytes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_size: Option<u64>,
        /// The value is an array of files.
        multiple: bool,
    },
    /// A saved component, such as a connection or a login; offer those that fit
    /// and a way to add one. The choice is not a value of this document: send it
    /// beside the data, whose place for it stays empty.
    Use {
        /// What fits.
        takes: UseTarget,
    },
    /// Any JSON value; offer a JSON editor.
    Json,
    /// A record whose fields are known only at run time. Load them from `source`;
    /// without one, or until they are loaded, offer a JSON editor.
    Dynamic {
        /// Where the fields come from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<FormOptionSource>,
    },
    /// Text for the reader; it has no value to submit.
    Notice {
        /// How prominent the text is.
        severity: NoticeSeverity,
    },
}

/// A server-side source of options or fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FormOptionSource {
    /// The registered loader key, when the author named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<String>,
    /// JSON Pointers of the values the result depends on, with the segment `*`
    /// of [`FormCondition`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// Key of the credential type that the owner of the form has to be given
    /// before the source can load anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

/// Why a schema has no form description.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FormExportError {
    /// The schema has historical semantics or an unknown property kind.
    #[error("the schema does not have current semantics")]
    UnsupportedSchema(#[source] ValidationReport),
    /// A field condition is not a test over other fields.
    #[error("the condition on field `{field}` is not a predicate")]
    UnsupportedCondition {
        /// Key of the field that declares the condition.
        field: String,
    },
    /// A field condition compares a value that contains a secret, so the
    /// document would have to carry the secret it is compared with.
    #[error("the condition on field `{field}` compares a value that contains a secret")]
    SecretComparison {
        /// Key of the field that declares the condition.
        field: String,
    },
    /// A field refers to a location that has no address in the submitted value.
    #[error("field `{field}` refers to a location outside the submitted value")]
    UnaddressableReference {
        /// Key of the field that declares the reference.
        field: String,
    },
}

impl FormSchema {
    /// The form for a value whose owner stores and reads it as literal data.
    ///
    /// A schema says where an expression may stand, but credentials and stored
    /// resource configurations never evaluate one: text offered as an
    /// expression would be kept verbatim. Fields that merely allow expressions
    /// become [`ExpressionMode::Forbidden`]; a field that requires one keeps
    /// saying so, because no literal satisfies it.
    #[must_use]
    pub fn literal_only(mut self) -> Self {
        match &mut self.root {
            FormRoot::Fields { fields } => fields.iter_mut().for_each(FormField::forbid_expression),
            FormRoot::Choice { variants, .. } => {
                variants.iter_mut().for_each(FormVariant::forbid_expression);
            },
            FormRoot::None | FormRoot::Value { .. } | FormRoot::Any => {},
        }
        self
    }
}

impl FormVariant {
    fn forbid_expression(&mut self) {
        if let Some(payload) = &mut self.payload {
            payload.forbid_expression();
        }
    }
}

impl FormField {
    fn forbid_expression(&mut self) {
        if self.expression == ExpressionMode::Allowed {
            self.expression = ExpressionMode::Forbidden;
        }
        match &mut self.input {
            FormInput::Object { fields, .. } => {
                fields.iter_mut().for_each(Self::forbid_expression);
            },
            FormInput::List {
                item: Some(item), ..
            } => item.forbid_expression(),
            FormInput::Mode { variants, .. } => {
                variants.iter_mut().for_each(FormVariant::forbid_expression);
            },
            _ => {},
        }
    }
}

impl ValidSchema {
    /// Describe this schema as a form.
    ///
    /// Values that contain a secret are never included. Rules the document
    /// cannot express are announced by `server_rules` instead of being dropped
    /// silently.
    ///
    /// ```
    /// use nebula_schema::{HasSchema, Schema};
    /// use serde_json::json;
    ///
    /// #[derive(Schema)]
    /// struct Delivery {
    ///     #[property(display(label = "Preset"))]
    ///     preset: String,
    ///     #[property(
    ///         display(label = "Template", visible_when(eq(field(preset), "custom"))),
    ///         input(required_when(eq(field(preset), "custom")))
    ///     )]
    ///     template: Option<String>,
    /// }
    ///
    /// let form = serde_json::to_value(Delivery::schema()?.form()?)?;
    /// assert_eq!(
    ///     form["root"]["fields"][1]["visible"],
    ///     json!({"when": {"op": "eq", "path": "/preset", "value": "custom"}})
    /// );
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`FormExportError`] for historical or unknown declarations and
    /// for a condition or dependency that cannot be expressed over the value
    /// the form submits, or that would publish a secret.
    #[tracing::instrument(
        name = "schema.form.export",
        level = "debug",
        skip(self),
        fields(root_kind = ?self.kind(), form_version = FORM_SCHEMA_VERSION)
    )]
    pub fn form(&self) -> Result<FormSchema, FormExportError> {
        let form = self.project_form();
        if let Err(error) = &form {
            tracing::debug!(%error, "schema has no form description");
        }
        form
    }

    fn project_form(&self) -> Result<FormSchema, FormExportError> {
        self.ensure_current_semantics()
            .map_err(FormExportError::UnsupportedSchema)?;
        let mut server_rules = false;
        let mut rules = Vec::new();
        let root = match self.root_shape() {
            RootShape::Any => FormRoot::Any,
            RootShape::Scalar(scalar) if scalar.kind() == ScalarKind::Null => {
                server_rules = !scalar.root_rules().is_empty();
                FormRoot::None
            },
            RootShape::Scalar(scalar) => {
                let mut constraints = FormConstraints {
                    min: scalar.minimum().cloned(),
                    max: scalar.maximum().cloned(),
                    ..FormConstraints::default()
                };
                server_rules = !constraints.absorb_all(scalar.root_rules());
                FormRoot::Value {
                    scalar: scalar.kind(),
                    constraints: Box::new(constraints),
                }
            },
            RootShape::Record(record) => {
                let addresses = Addresses {
                    properties: record.properties(),
                    union: None,
                };
                server_rules = !addresses.rules(record.root_rules(), None, &mut rules);
                FormRoot::Fields {
                    fields: addresses.fields(record.properties())?,
                }
            },
            RootShape::Union(union) => {
                server_rules = !union.property().rules().is_empty();
                let (default_variant, variants) = match union.property() {
                    Property::Mode(mode) => {
                        (mode.default_variant.clone(), mode.variants.as_slice())
                    },
                    _ => (None, [].as_slice()),
                };
                FormRoot::Choice {
                    tagging: union.tagging().clone(),
                    default_variant,
                    variants: variants
                        .iter()
                        .map(|variant| {
                            Addresses {
                                properties: self.properties(),
                                union: Some(UnionAddress {
                                    root: union.property().key().as_str(),
                                    variant: &variant.key,
                                    tagging: union.tagging(),
                                }),
                            }
                            .variant(variant)
                        })
                        .collect::<Result<_, _>>()?,
                }
            },
        };
        Ok(FormSchema {
            version: FORM_SCHEMA_VERSION,
            root,
            rules,
            server_rules,
        })
    }
}

/// Translates schema references into pointers over the submitted value.
struct Addresses<'a> {
    properties: &'a [Property],
    union: Option<UnionAddress<'a>>,
}

/// A union is evaluated in a `{mode, value}` envelope but submitted in serde's
/// tagged shape, so its references need the variant they are declared in.
struct UnionAddress<'a> {
    root: &'a str,
    variant: &'a str,
    tagging: &'a SerdeTagging,
}

/// Why a rule has no form as a [`FormCondition`].
enum Untranslated {
    /// It checks the value it stands on, not the value at an address.
    NotATest,
    /// It would show what a secret is compared with.
    SecretComparison,
    /// A path leads outside the submitted value.
    NoAddress,
}

impl Addresses<'_> {
    fn fields(&self, properties: &[Property]) -> Result<Vec<FormField>, FormExportError> {
        properties
            .iter()
            .map(|property| self.field(property))
            .collect()
    }

    fn field(&self, property: &Property) -> Result<FormField, FormExportError> {
        let mut constraints = FormConstraints::default();
        if let Property::List(list) = property {
            constraints.min_items = list.min_items.map(|count| count as usize);
            constraints.max_items = list.max_items.map(|count| count as usize);
        }
        let mut rules = Vec::new();
        let described = self.rules(property.rules(), Some(&mut constraints), &mut rules);
        // Accepted values that contain a secret are themselves secret.
        let secret_bearing = field_subtree_has_secret(property);
        let withheld = secret_bearing && constraints.one_of.take().is_some();
        Ok(FormField {
            key: property.key().as_str().to_owned(),
            label: property
                .label()
                .cloned()
                .unwrap_or_else(|| readable_key(property.key().as_str())),
            description: property.description().cloned(),
            placeholder: property.placeholder().cloned(),
            default: property.default().filter(|_| !secret_bearing).cloned(),
            group: property.group().cloned(),
            visible: match property.visible() {
                VisibilityMode::Always => FormPolicy::Always,
                VisibilityMode::Never => FormPolicy::Never,
                VisibilityMode::When(rule) => FormPolicy::When(self.condition(property, rule)?),
            },
            required: match property.required() {
                RequiredMode::Always => FormPolicy::Always,
                RequiredMode::Never => FormPolicy::Never,
                RequiredMode::When(rule) => FormPolicy::When(self.condition(property, rule)?),
            },
            expression: *property.expression(),
            constraints: Box::new(constraints),
            rules,
            server_rules: !described || withheld,
            input: self.input(property)?,
        })
    }

    fn input(&self, property: &Property) -> Result<FormInput, FormExportError> {
        Ok(match property {
            Property::String(field) => FormInput::String {
                hint: field.hint,
                widget: field.widget,
            },
            Property::Secret(field) => FormInput::Secret {
                widget: field.widget,
                reveal_last: field.reveal_last,
            },
            Property::Number(field) => FormInput::Number {
                integer: field.integer,
                widget: field.widget,
                step: field.step.clone(),
            },
            Property::Boolean(field) => FormInput::Boolean {
                widget: field.widget,
            },
            Property::Select(field) => FormInput::Select {
                options: field.options.clone(),
                source: (field.dynamic || field.loader.is_some())
                    .then(|| self.source(property))
                    .transpose()?,
                multiple: field.multiple,
                allow_custom: !field.is_closed(),
                value_type: field.value_type.filter(|_| !field.is_closed()),
                searchable: field.searchable,
                widget: field.widget,
            },
            Property::Object(field) => FormInput::Object {
                fields: self.fields(&field.fields)?,
                widget: field.widget,
            },
            Property::List(field) => FormInput::List {
                item: field
                    .item
                    .as_deref()
                    .map(|item| self.field(item).map(Box::new))
                    .transpose()?,
                unique: field.unique,
                widget: field.widget,
            },
            Property::Mode(field) => FormInput::Mode {
                default_variant: field.default_variant.clone(),
                variants: field
                    .variants
                    .iter()
                    .map(|variant| self.variant(variant))
                    .collect::<Result<_, _>>()?,
            },
            Property::Code(field) => FormInput::Code {
                language: field.language.clone(),
                widget: field.widget,
            },
            Property::File(field) => FormInput::File {
                accept: field.accept.clone(),
                max_size: field.max_size,
                multiple: field.multiple,
            },
            Property::Json(_) => FormInput::Json,
            Property::Dynamic(field) => FormInput::Dynamic {
                source: field
                    .loader
                    .is_some()
                    .then(|| self.source(property))
                    .transpose()?,
            },
            Property::Use(field) => FormInput::Use {
                takes: field.takes.clone(),
            },
            Property::Notice(field) => FormInput::Notice {
                severity: field.severity,
            },
            Property::Unknown(_) => {
                return Err(FormExportError::UnaddressableReference {
                    field: property.key().as_str().to_owned(),
                });
            },
        })
    }

    fn variant(&self, variant: &ModeVariant) -> Result<FormVariant, FormExportError> {
        let empty = variant.field.key().as_str() == ModeField::EMPTY_PLACEHOLDER_KEY;
        Ok(FormVariant {
            key: variant.key.clone(),
            label: variant.label.clone(),
            payload: (!empty)
                .then(|| self.field(&variant.field).map(Box::new))
                .transpose()?,
        })
    }

    fn source(&self, property: &Property) -> Result<FormOptionSource, FormExportError> {
        Ok(FormOptionSource {
            loader: property.loader_key().map(str::to_owned),
            depends_on: property
                .loader_dependencies()
                .iter()
                .map(|path| {
                    self.declaration(path)
                        .ok_or_else(|| unaddressable(property))
                })
                .collect::<Result<_, _>>()?,
            credential: property.loader_credential().map(str::to_owned),
        })
    }

    fn condition(
        &self,
        property: &Property,
        rule: &Rule,
    ) -> Result<FormCondition, FormExportError> {
        self.test(rule.root()).map_err(|reason| {
            let field = property.key().as_str().to_owned();
            match reason {
                Untranslated::NotATest => FormExportError::UnsupportedCondition { field },
                Untranslated::SecretComparison => FormExportError::SecretComparison { field },
                Untranslated::NoAddress => FormExportError::UnaddressableReference { field },
            }
        })
    }

    /// Describe `rules`, those over the value itself in `constraints` when there
    /// are any; false when at least one is not described.
    fn rules(
        &self,
        rules: &[Rule],
        mut constraints: Option<&mut FormConstraints>,
        described: &mut Vec<FormRule>,
    ) -> bool {
        let mut complete = true;
        let mut pending: Vec<_> = rules.iter().rev().map(Rule::root).collect();
        while let Some(rule) = pending.pop() {
            if let RuleView::All(children) = rule.view() {
                let first = pending.len();
                pending.extend(children);
                pending[first..].reverse();
                continue;
            }
            let absorbed = constraints
                .as_deref_mut()
                .is_some_and(|constraints| constraints.absorb(rule));
            if absorbed {
                continue;
            }
            match self.test(rule) {
                Ok(condition) => described.push(FormRule {
                    condition,
                    message: match rule.view() {
                        RuleView::Described { message, .. } => Some(message.to_owned()),
                        _ => None,
                    },
                }),
                Err(_) => complete = false,
            }
        }
        complete
    }

    /// The rule as a test over the submitted value.
    fn test(&self, rule: RuleRef<'_>) -> Result<FormCondition, Untranslated> {
        match rule.view() {
            RuleView::Predicate(predicate) => {
                let presence = matches!(predicate, Predicate::Set(_) | Predicate::Empty(_));
                if !presence && self.contains_secret(predicate.field()) {
                    return Err(Untranslated::SecretComparison);
                }
                self.predicate(predicate).ok_or(Untranslated::NoAddress)
            },
            RuleView::Relation(relation) => {
                if relation.kind().compares_values()
                    && relation
                        .fields()
                        .iter()
                        .any(|field| self.contains_secret(field))
                {
                    return Err(Untranslated::SecretComparison);
                }
                let paths = relation
                    .fields()
                    .iter()
                    .map(|field| self.pointer(field))
                    .collect::<Option<_>>()
                    .ok_or(Untranslated::NoAddress)?;
                match relation.kind() {
                    RelationKind::AtLeastOne => Ok(FormCondition::AtLeastOne { paths }),
                    RelationKind::ExactlyOne => Ok(FormCondition::ExactlyOne { paths }),
                    RelationKind::AtMostOne => Ok(FormCondition::AtMostOne { paths }),
                    RelationKind::Before => Ok(FormCondition::Before { paths }),
                    RelationKind::Ordered => Ok(FormCondition::Ordered { paths }),
                    _ => Err(Untranslated::NotATest),
                }
            },
            RuleView::All(children) => Ok(FormCondition::All {
                conditions: children
                    .map(|child| self.test(child))
                    .collect::<Result<_, _>>()?,
            }),
            RuleView::Any(children) => Ok(FormCondition::Any {
                conditions: children
                    .map(|child| self.test(child))
                    .collect::<Result<_, _>>()?,
            }),
            RuleView::Not(inner) => Ok(FormCondition::Not {
                condition: Box::new(self.test(inner)?),
            }),
            // The message explains a failed validation; it does not change the test.
            RuleView::Described { inner, .. } => self.test(inner),
            _ => Err(Untranslated::NotATest),
        }
    }

    fn predicate(&self, predicate: &Predicate) -> Option<FormCondition> {
        let path = self.pointer(predicate.field())?;
        Some(match predicate {
            Predicate::Eq(_, value) => FormCondition::Eq {
                path,
                value: value.clone(),
            },
            Predicate::Ne(_, value) => FormCondition::Ne {
                path,
                value: value.clone(),
            },
            Predicate::Gt(_, value) => FormCondition::Gt {
                path,
                value: value.clone(),
            },
            Predicate::Gte(_, value) => FormCondition::Gte {
                path,
                value: value.clone(),
            },
            Predicate::Lt(_, value) => FormCondition::Lt {
                path,
                value: value.clone(),
            },
            Predicate::Lte(_, value) => FormCondition::Lte {
                path,
                value: value.clone(),
            },
            Predicate::In(_, values) => FormCondition::In {
                path,
                values: values.clone(),
            },
            Predicate::IsTrue(_) => FormCondition::IsTrue { path },
            Predicate::IsFalse(_) => FormCondition::IsFalse { path },
            Predicate::Set(_) => FormCondition::Set { path },
            Predicate::Empty(_) => FormCondition::Empty { path },
            Predicate::Contains(_, value) => FormCondition::Contains {
                path,
                value: value.clone(),
            },
            Predicate::Matches(_, pattern) => FormCondition::Matches {
                path,
                pattern: pattern.as_str().to_owned(),
            },
            _ => return None,
        })
    }

    /// Whether the value at `path` may contain a secret, in any mode variant.
    fn contains_secret(&self, path: &DataPath) -> bool {
        let mut segments = path.segments();
        let Some(root) = segments.next() else {
            return self.properties.iter().any(field_subtree_has_secret);
        };
        let mut targets: Vec<&Property> = named(self.properties, &root).into_iter().collect();
        for segment in segments {
            targets = targets
                .into_iter()
                .flat_map(|target| match target {
                    Property::Object(object) => {
                        named(&object.fields, &segment).into_iter().collect()
                    },
                    Property::List(list) => list.item.as_deref().into_iter().collect(),
                    Property::Mode(mode) if segment == MODE_PAYLOAD_KEY => mode
                        .variants
                        .iter()
                        .map(|variant| variant.field.as_ref())
                        .collect(),
                    _ => Vec::new(),
                })
                .collect();
        }
        targets.into_iter().any(field_subtree_has_secret)
    }

    /// Pointer over the submitted value for a reference over the evaluated one.
    fn pointer(&self, path: &DataPath) -> Option<String> {
        let Some(union) = &self.union else {
            return Some(path.as_str().to_owned());
        };
        let mut segments = path.segments();
        if segments.next()? != union.root {
            return None;
        }
        let start = match (segments.next()?.as_ref(), union.tagging) {
            (MODE_PAYLOAD_KEY, SerdeTagging::External) => union.variant,
            (MODE_PAYLOAD_KEY, SerdeTagging::Adjacent { content, .. }) => content,
            (MODE_SELECTOR_KEY, SerdeTagging::Adjacent { tag, .. }) => tag,
            // An externally tagged variant is an object key, not a value.
            _ => return None,
        };
        let pointer = segments.fold(DataPath::single(start), |path, segment| path.push(segment));
        Some(pointer.as_str().to_owned())
    }

    /// Pointer over the submitted value for a declaration path.
    fn declaration(&self, path: &FieldPath) -> Option<String> {
        self.pointer(&declared_value_path(self.properties, path)?)
    }
}

impl FormConstraints {
    /// True when no constraint is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Record the rules; false when at least one is not represented.
    fn absorb_all(&mut self, rules: &[Rule]) -> bool {
        self.absorb_each(rules.iter().map(Rule::root))
    }

    /// Every rule is visited even after one could not be represented.
    fn absorb_each<'a>(&mut self, rules: impl Iterator<Item = RuleRef<'a>>) -> bool {
        let mut complete = true;
        for rule in rules {
            complete &= self.absorb(rule);
        }
        complete
    }

    fn absorb(&mut self, rule: RuleRef<'_>) -> bool {
        match rule.view() {
            RuleView::Value(value) => self.absorb_value(value),
            RuleView::All(children) => self.absorb_each(children),
            RuleView::Described { inner, .. } => self.absorb(inner),
            RuleView::Deferred(DeferredRule::UniqueBy(path)) => {
                set_once(&mut self.unique_by, path.as_str().to_owned())
            },
            _ => false,
        }
    }

    fn absorb_value(&mut self, rule: &ValueRule) -> bool {
        match rule {
            ValueRule::MinLength(count) => at_least(&mut self.min_length, *count),
            ValueRule::MaxLength(count) => at_most(&mut self.max_length, *count),
            ValueRule::MaxBytes(count) => at_most(&mut self.max_bytes, *count),
            ValueRule::MinItems(count) => at_least(&mut self.min_items, *count),
            ValueRule::MaxItems(count) => at_most(&mut self.max_items, *count),
            ValueRule::Min(bound) => tighten(&mut self.min, bound, Ordering::Greater),
            ValueRule::Max(bound) => tighten(&mut self.max, bound, Ordering::Less),
            ValueRule::GreaterThan(bound) => {
                tighten(&mut self.greater_than, bound, Ordering::Greater)
            },
            ValueRule::LessThan(bound) => tighten(&mut self.less_than, bound, Ordering::Less),
            ValueRule::Pattern(pattern) => set_once(&mut self.pattern, pattern.as_str().to_owned()),
            ValueRule::Email => set_once(&mut self.format, FormFormat::Email),
            ValueRule::Url => set_once(&mut self.format, FormFormat::Url),
            ValueRule::Format(format) => {
                FormFormat::of(*format).is_some_and(|format| set_once(&mut self.format, format))
            },
            ValueRule::OneOf(values) => set_once(&mut self.one_of, values.clone()),
            _ => false,
        }
    }
}

fn at_least(slot: &mut Option<usize>, count: usize) -> bool {
    *slot = Some(slot.map_or(count, |current| current.max(count)));
    true
}

fn at_most(slot: &mut Option<usize>, count: usize) -> bool {
    *slot = Some(slot.map_or(count, |current| current.min(count)));
    true
}

/// Keep the stricter of two bounds: every numeric type declares its own range
/// before the author narrows it.
fn tighten(slot: &mut Option<Number>, bound: &Number, stricter: Ordering) -> bool {
    let Some(current) = slot else {
        *slot = Some(bound.clone());
        return true;
    };
    match compare(bound, current) {
        Some(ordering) => {
            if ordering == stricter {
                *slot = Some(bound.clone());
            }
            true
        },
        None => false,
    }
}

/// Order two bounds by the validator's own comparison, which stays exact where
/// an integer and a float would round to the same number.
fn compare(left: &Number, right: &Number) -> Option<Ordering> {
    let left = Value::Number(left.clone());
    let accepts = |rule: ValueRule| {
        rule.validate_value(&left, DiagnosticDisclosure::OmitValue)
            .is_ok()
    };
    match (
        accepts(ValueRule::Min(right.clone())),
        accepts(ValueRule::Max(right.clone())),
    ) {
        (true, true) => Some(Ordering::Equal),
        (true, false) => Some(Ordering::Greater),
        (false, true) => Some(Ordering::Less),
        (false, false) => None,
    }
}

/// These constraints do not combine, so a second, different one stays a server
/// check.
fn set_once<T: PartialEq>(slot: &mut Option<T>, value: T) -> bool {
    if let Some(existing) = slot {
        *existing == value
    } else {
        *slot = Some(value);
        true
    }
}

fn named<'a>(fields: &'a [Property], key: &str) -> Option<&'a Property> {
    fields.iter().find(|field| field.key().as_str() == key)
}

fn unaddressable(property: &Property) -> FormExportError {
    FormExportError::UnaddressableReference {
        field: property.key().as_str().to_owned(),
    }
}

/// `tz_offsetSeconds` becomes `Tz offset seconds`.
fn readable_key(key: &str) -> String {
    let mut label = String::with_capacity(key.len() + 4);
    let mut after_lowercase = false;
    for character in key.chars() {
        if character == '_' {
            after_lowercase = false;
            if !label.is_empty() && !label.ends_with(' ') {
                label.push(' ');
            }
            continue;
        }
        if label.is_empty() {
            label.push(character.to_ascii_uppercase());
        } else if after_lowercase && character.is_ascii_uppercase() {
            label.push(' ');
            label.push(character.to_ascii_lowercase());
        } else {
            label.push(character);
        }
        after_lowercase = character.is_ascii_lowercase() || character.is_ascii_digit();
    }
    if label.trim_end().is_empty() {
        key.to_owned()
    } else {
        label.truncate(label.trim_end().len());
        label
    }
}

#[cfg(test)]
mod tests {
    use super::readable_key;

    #[test]
    fn keys_become_readable_labels() {
        for (key, label) in [
            ("tz_offset_seconds", "Tz offset seconds"),
            ("apiKey", "Api key"),
            ("base64Value", "Base64 value"),
            ("_private_", "Private"),
            ("URL", "URL"),
            ("__", "__"),
        ] {
            assert_eq!(readable_key(key), label);
        }
    }
}
