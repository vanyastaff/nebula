//! A form that the author of a workflow puts together, as data.
//!
//! A type that derives [`HasSchema`](crate::HasSchema) has its fields when it is compiled. The
//! fields of a [`FormDesign`] are known only when a workflow is written: a
//! question to a person says what the person has to fill in, and a request to a
//! model says what the model has to give. Both take the design as a parameter
//! ([`FormDesign::property`]), show the form of its schema
//! ([`FormDesign::schema`]) and check what comes back ([`FormDesign::read`]).
//!
//! ```rust
//! use nebula_schema::{DesignedField, DesignedKind, FormDesign};
//! use serde_json::json;
//!
//! let design = FormDesign::new([
//!     DesignedField::new("cost_centre", "Cost centre", DesignedKind::Text).required(),
//!     DesignedField::new("pay_on", "Pay on", DesignedKind::Date),
//! ]);
//! let values = design.read(json!({"cost_centre": "4711"})).unwrap();
//! assert_eq!(values["pay_on"], json!(null));
//!
//! let report = design.read(json!({"pay_on": "tomorrow"})).unwrap_err();
//! let places: Vec<_> = report.errors().map(|error| error.path().as_str()).collect();
//! assert_eq!(places, ["/cost_centre", "/pay_on"]);
//! ```

use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value, json};

use crate::{
    FieldKey, ListField, NumberField, ObjectField, Predicate, Property, Rule, Schema, StringField,
    StringWidget, TextFormat, ValidSchema, ValidationError, ValidationReport, ValuePath, field_key,
};

/// Most fields of one design.
pub const MAX_DESIGNED_FIELDS: u32 = 50;
/// Most options of one choice.
pub const MAX_DESIGNED_OPTIONS: u32 = 100;
/// Longest label of a field or an option, in characters.
pub const MAX_DESIGNED_LABEL_CHARS: usize = 100;
/// Longest help of a field, in characters.
pub const MAX_DESIGNED_HELP_CHARS: usize = 500;
/// Largest design, encoded as JSON, in bytes.
pub const MAX_DESIGN_BYTES: usize = 96 * 1024;
/// Largest proposal for a form, encoded as JSON, in bytes.
pub const MAX_PROPOSAL_BYTES: usize = 128 * 1024;
/// Longest value of a [`DesignedKind::Text`], in characters, unless the field
/// says less.
pub const MAX_DESIGNED_TEXT_CHARS: usize = 1_000;
/// Longest value of a [`DesignedKind::LongText`], in characters, unless the
/// field says less.
pub const MAX_DESIGNED_LONG_TEXT_CHARS: usize = 16_000;

/// The spelling of a name, as [`FieldKey`] admits it.
const NAME_PATTERN: &str = "^[A-Za-z_][A-Za-z0-9_]*$";
/// Longest name, as [`FieldKey`] admits it.
const MAX_NAME_CHARS: usize = 64;

/// What a designed field holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DesignedKind {
    /// One line of text.
    Text,
    /// Text with several lines.
    LongText,
    /// A whole number.
    Integer,
    /// A number.
    Number,
    /// An exact decimal number as text, `"12.50"`. For money.
    Decimal,
    /// Yes or no.
    Boolean,
    /// One of the options of the field.
    Choice,
    /// A calendar date, `"2026-12-24"`.
    Date,
}

impl DesignedKind {
    const LABELS: [(Self, &'static str, &'static str); 8] = [
        (Self::Text, "text", "Text"),
        (Self::LongText, "long_text", "Long text"),
        (Self::Integer, "integer", "Whole number"),
        (Self::Number, "number", "Number"),
        (Self::Decimal, "decimal", "Amount of money"),
        (Self::Boolean, "boolean", "Yes or no"),
        (Self::Choice, "choice", "One of several"),
        (Self::Date, "date", "Date"),
    ];
}

/// One option of a [`DesignedKind::Choice`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesignedOption {
    /// What the workflow gets.
    pub value: String,
    /// What the form shows.
    pub label: String,
}

/// One field of a [`FormDesign`].
///
/// A setting that does not belong to the kind of the field, such as the options
/// of a text, has no effect, as long as it is complete in itself: an editor may
/// keep it while its user tries kinds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DesignedField {
    /// The key of the value.
    pub name: String,
    /// What the form shows.
    pub label: String,
    /// What the field holds.
    #[serde(rename = "type")]
    pub kind: DesignedKind,
    /// Whether the value may be left out.
    #[serde(default)]
    pub required: bool,
    /// What to write into the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// The options of a choice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<DesignedOption>,
    /// Smallest value of an integer or a number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<Number>,
    /// Largest value of an integer or a number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<Number>,
    /// Longest value of a text, in characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<u32>,
}

impl DesignedField {
    /// The optional field `name`.
    #[must_use]
    pub fn new(name: impl Into<String>, label: impl Into<String>, kind: DesignedKind) -> Self {
        Self {
            name: name.into(),
            label: label.into(),
            kind,
            required: false,
            help: None,
            options: Vec::new(),
            min: None,
            max: None,
            max_length: None,
        }
    }

    /// The value cannot be left out.
    #[must_use]
    pub const fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Add an option of a choice.
    #[must_use]
    pub fn option(mut self, value: impl Into<String>, label: impl Into<String>) -> Self {
        self.options.push(DesignedOption {
            value: value.into(),
            label: label.into(),
        });
        self
    }

    fn property(&self) -> Result<Property, ValidationError> {
        let key = FieldKey::new(&self.name)?;
        if self.kind == DesignedKind::Choice && self.options.is_empty() {
            return Err(design_error("a choice needs options"));
        }
        if self.kind == DesignedKind::Choice
            && self
                .options
                .iter()
                .any(|option| option.value.trim().is_empty())
        {
            return Err(design_error("an option needs a value"));
        }
        if self.texts().any(|text| text.contains('\0')) {
            return Err(design_error("a text of the form holds a NUL character"));
        }
        if let (Some(min), Some(max)) = (&self.min, &self.max)
            && let (Some(min), Some(max)) = (min.as_f64(), max.as_f64())
            && match self.kind {
                DesignedKind::Integer => min.ceil() > max.floor(),
                DesignedKind::Number => min > max,
                _ => false,
            }
        {
            return Err(design_error("no value fits the limits"));
        }
        macro_rules! finish {
            ($field:expr) => {{
                let mut field = $field.label(&self.label).no_expression();
                if let Some(help) = &self.help {
                    field = field.description(help);
                }
                if self.required {
                    field = field.required();
                }
                field.into_property()
            }};
        }
        Ok(match self.kind {
            DesignedKind::Text => {
                finish!(self.text(Property::string(key), MAX_DESIGNED_TEXT_CHARS))
            },
            DesignedKind::LongText => finish!(self.text(
                Property::string(key).widget(StringWidget::Multiline),
                MAX_DESIGNED_LONG_TEXT_CHARS,
            )),
            DesignedKind::Integer => finish!(self.bounds(Property::integer(key))),
            DesignedKind::Number => finish!(self.bounds(Property::number(key))),
            DesignedKind::Decimal => finish!(Property::string(key).format(TextFormat::Decimal)),
            DesignedKind::Date => finish!(Property::string(key).format(TextFormat::Date)),
            DesignedKind::Boolean => finish!(Property::boolean(key)),
            DesignedKind::Choice => finish!(
                self.options
                    .iter()
                    .fold(Property::select(key), |field, option| {
                        field.option(option.value.as_str(), option.label.as_str())
                    })
            ),
        })
    }

    fn texts(&self) -> impl Iterator<Item = &String> {
        let options = self.options.iter();
        [Some(&self.label), self.help.as_ref()]
            .into_iter()
            .flatten()
            .chain(options.flat_map(|option| [&option.value, &option.label]))
    }

    fn text(&self, field: StringField, limit: usize) -> StringField {
        let own = self
            .max_length
            .and_then(|length| usize::try_from(length).ok());
        field.max_length(own.map_or(limit, |own| own.min(limit)))
    }

    fn bounds(&self, mut field: NumberField) -> NumberField {
        if let Some(min) = &self.min {
            field = field.min(min.clone());
        }
        if let Some(max) = &self.max {
            field = field.max(max.clone());
        }
        field
    }
}

/// Whether `value` is what a form sends for a field that was left empty.
fn is_left_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        _ => false,
    }
}

/// `value` as every database gives it back.
///
/// One keeps the text of a number, another its value: `1e16` comes back as
/// `10000000000000000`, which is an integer. So a whole number is one from the
/// start, or the same answer sent twice would not look the same.
fn as_stored(value: &mut Value) {
    if let Value::Number(number) = value
        && number.is_f64()
        && let Some(float) = number.as_f64().filter(|float| float.fract() == 0.0)
        && let Ok(whole) = format!("{float:.0}").parse()
    {
        *number = whole;
    }
}

/// The size of `value` as JSON.
fn encoded_len(value: &impl Serialize) -> usize {
    serde_json::to_string(value).map_or(usize::MAX, |text| text.len())
}

fn design_error(message: &'static str) -> ValidationError {
    ValidationError::builder("form_design.invalid")
        .message(message)
        .build()
}

/// The fields of a form that the author of a workflow puts together.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FormDesign {
    fields: Vec<DesignedField>,
}

impl FormDesign {
    /// A form with these fields.
    #[must_use]
    pub fn new(fields: impl IntoIterator<Item = DesignedField>) -> Self {
        Self {
            fields: fields.into_iter().collect(),
        }
    }

    /// The fields, in the order of the form.
    #[must_use]
    pub fn fields(&self) -> &[DesignedField] {
        &self.fields
    }

    /// Whether the form has no field.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// The parameter `key` in which an author writes a design.
    ///
    /// Its rules refuse at activation what [`Self::schema`] would refuse later,
    /// except limits that no value fits and a design over [`MAX_DESIGN_BYTES`].
    /// It takes no expression, so that the form is known before the workflow
    /// runs.
    ///
    /// # Errors
    ///
    /// Returns a [`ValidationReport`] if the parameter cannot be declared.
    pub fn property(key: FieldKey) -> Result<ListField, ValidationReport> {
        let of_kind = |kinds: &[&str]| -> Result<Rule, ValidationReport> {
            let place = ValuePath::root().push(key.as_str()).push("*").push("type");
            let kinds = kinds.iter().map(|kind| Value::from(*kind)).collect();
            admit(Rule::predicate(Predicate::In(place, kinds)))
        };
        let unique = |name| admit(Rule::unique_by(name));
        let label = || {
            Property::string(field_key!("label"))
                .label("Label")
                .max_length(MAX_DESIGNED_LABEL_CHARS)
                .required()
        };
        let option = Property::object(field_key!("item"))
            .property(label())
            .property(
                Property::string(field_key!("value"))
                    .label("Value")
                    .description("What the workflow gets.")
                    .pattern(r"\S")?
                    .max_length(MAX_DESIGNED_LABEL_CHARS)
                    .required(),
            );
        let kinds = DesignedKind::LABELS.iter().fold(
            Property::select(field_key!("type")).label("Type"),
            |field, (_, name, label)| field.option(*name, *label),
        );
        let field: ObjectField = Property::object(field_key!("item"))
            .property(label())
            .property(
                Property::string(field_key!("name"))
                    .label("Name")
                    .description("The key under which the workflow finds the value.")
                    .placeholder("cost_centre")
                    .pattern(NAME_PATTERN)?
                    .max_length(MAX_NAME_CHARS)
                    .required(),
            )
            .property(kinds.required())
            .property(
                Property::list(field_key!("options"))
                    .label("Options")
                    .item(option)
                    .max_items(MAX_DESIGNED_OPTIONS)
                    .with_rule(unique("value")?)
                    .active_when(of_kind(&["choice"])?),
            )
            .property(Property::boolean(field_key!("required")).label("Required"))
            .property(
                Property::string(field_key!("help"))
                    .label("Help")
                    .max_length(MAX_DESIGNED_HELP_CHARS),
            )
            .property(
                Property::number(field_key!("min"))
                    .label("Smallest value")
                    .visible_when(of_kind(&["integer", "number"])?),
            )
            .property(
                Property::number(field_key!("max"))
                    .label("Largest value")
                    .visible_when(of_kind(&["integer", "number"])?),
            )
            .property(
                Property::integer(field_key!("max_length"))
                    .label("Longest text")
                    .min_int(1)
                    .max(MAX_DESIGNED_LONG_TEXT_CHARS as u64)
                    .visible_when(of_kind(&["text", "long_text"])?),
            );
        Ok(Property::list(key.clone())
            .item(field)
            .max_items(MAX_DESIGNED_FIELDS)
            .with_rule(unique("name")?)
            .no_expression())
    }

    /// The schema of the values that the form asks for.
    ///
    /// # Errors
    ///
    /// Returns a [`ValidationReport`] with the place of each field that cannot
    /// be declared: a bad or repeated name, a choice without options, limits
    /// that exclude every value.
    pub fn schema(&self) -> Result<ValidSchema, ValidationReport> {
        let mut report = ValidationReport::new();
        let mut schema = Schema::builder();
        if u32::try_from(self.fields.len()).map_or(true, |count| count > MAX_DESIGNED_FIELDS) {
            report.push(design_error("the form has too many fields"));
        } else if encoded_len(self) > MAX_DESIGN_BYTES {
            report.push(design_error("the form is too large"));
        }
        for (index, field) in self.fields.iter().enumerate() {
            match field.property() {
                Ok(property) => schema = schema.property(property),
                Err(error) => report.push(error.at(ValuePath::root().push(index.to_string()))),
            }
        }
        if report.has_errors() {
            return Err(report);
        }
        schema.build()
    }

    /// Check what somebody filled in.
    ///
    /// The result has every field of the form, `null` where nothing was given.
    /// An empty text and `null` count as nothing.
    ///
    /// # Errors
    ///
    /// Returns a [`ValidationReport`] with the place of each value that does not
    /// fit, `unknown_field` for a value that the form does not ask for,
    /// `nul_character` for a text that not every database can store, or what
    /// [`Self::schema`] returns.
    pub fn read(&self, values: Value) -> Result<Map<String, Value>, ValidationReport> {
        let schema = self.schema()?;
        let Value::Object(mut given) = values else {
            return Err(ValidationError::builder("type_mismatch")
                .message("the values of a form are an object")
                .build()
                .into());
        };
        given.retain(|_, value| !is_left_empty(value));
        given.values_mut().for_each(as_stored);
        let mut report = ValidationReport::new();
        // As many as a form can have, or a large request gets a larger answer.
        let unknown = given.keys().filter(|name| self.field(name).is_none());
        for name in unknown.take(MAX_DESIGNED_FIELDS as usize) {
            report.push(
                ValidationError::builder("unknown_field")
                    .message("the form has no such field")
                    .at(ValuePath::single(name))
                    .build(),
            );
        }
        // Not every database can store one.
        for (name, _) in given
            .iter()
            .filter(|(_, value)| value.as_str().is_some_and(|text| text.contains('\0')))
        {
            report.push(
                ValidationError::builder("nul_character")
                    .message("the text holds a NUL character")
                    .at(ValuePath::single(name))
                    .build(),
            );
        }
        let checked = schema
            .values_from_wire(Value::Object(given))
            .map_err(ValidationReport::from)
            .and_then(|values| schema.validate(values))
            .and_then(crate::ValidValues::resolve_data);
        let mut values = match checked.map(crate::ResolvedValues::into_json) {
            Ok(Value::Object(values)) if !report.has_errors() => values,
            Ok(_) => return Err(report),
            Err(found) => {
                found.iter().cloned().for_each(|error| report.push(error));
                return Err(report);
            },
        };
        for (name, nothing) in self.blank() {
            values.entry(name).or_insert(nothing);
        }
        Ok(values)
    }

    /// The values of a form that nobody filled in: `null` for every field.
    #[must_use]
    pub fn blank(&self) -> Map<String, Value> {
        self.fields
            .iter()
            .map(|field| (field.name.clone(), Value::Null))
            .collect()
    }

    /// What of `values` can stand in the form before somebody fills it in.
    ///
    /// A proposal comes from data that nobody has checked. So a value that does
    /// not fit its field, or that the form does not ask for, is left out, and so
    /// is what goes over [`MAX_PROPOSAL_BYTES`].
    #[must_use]
    pub fn proposal(&self, values: &Value) -> Map<String, Value> {
        let mut size = 0;
        let fitting = self.fields.iter().filter_map(|field| {
            let value = values.get(&field.name)?;
            let alone = Self::new([field.clone()]);
            let read = alone.read(json!({ field.name.as_str(): value })).ok()?;
            read.into_iter().find(|(_, value)| !value.is_null())
        });
        let within = fitting.filter(|entry| {
            let with = encoded_len(entry).saturating_add(size);
            let fits = with <= MAX_PROPOSAL_BYTES;
            if fits {
                size = with;
            }
            fits
        });
        within.collect()
    }

    /// Whether `values` say nothing: every one is `null` or an empty text.
    #[must_use]
    pub fn says_nothing(values: &Map<String, Value>) -> bool {
        values.values().all(is_left_empty)
    }

    fn field(&self, name: &str) -> Option<&DesignedField> {
        self.fields.iter().find(|field| field.name == name)
    }
}

fn admit<E>(rule: Result<Rule, E>) -> Result<Rule, ValidationReport>
where
    E: std::error::Error + Send + Sync + 'static,
{
    rule.map_err(|error| {
        ValidationError::builder("form_design.rule")
            .message("a rule of the form designer cannot be declared")
            .source(error)
            .build()
            .into()
    })
}

#[cfg(test)]
#[path = "form_design_tests.rs"]
mod tests;
