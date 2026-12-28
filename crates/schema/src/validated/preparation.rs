//! Consuming admission and preparation. No predicate observes raw input.

use indexmap::IndexMap;
use serde_json::Value;

use super::{Declaration, ValidSchema, scalar::exact_integer};
use crate::{
    AuthoredValue, CompiledValue, Expression, ExpressionMode, ProgramSyntax, Property,
    ResolvedValue, ScalarValue, SchemaKind, SecretValue, ValidationError, ValidationReport,
    ValuePath, ValueTree,
};

/// The declaration governing this exact data node. Inherited expression
/// prohibitions are tracked separately from a node's permission to execute.
#[derive(Clone, Copy)]
pub(super) enum Scope<'a> {
    Root(&'a [Property]),
    /// The root of an untyped input. It is not computed as a whole; the values
    /// in it may be.
    AnyRoot,
    Property(&'a Property),
    /// Inside a value of any shape, a record that declares no fields, or a record
    /// whose fields a loader describes while the form is open. The schema cannot
    /// name what is in there, so the policy of the field around it speaks for all
    /// of it.
    Open,
    Opaque,
}

#[derive(Clone, Copy)]
pub(super) enum Properties<'a> {
    Fields(&'a [Property]),
    Mode(Option<&'a Property>),
    Open,
    Opaque,
}

impl<'a> Scope<'a> {
    pub(super) fn root(schema: &'a ValidSchema) -> Self {
        match schema.kind() {
            SchemaKind::Any => Self::AnyRoot,
            _ => Self::Root(schema.properties()),
        }
    }

    pub(super) fn field(self) -> Option<&'a Property> {
        match self {
            Self::Property(field) => Some(field),
            _ => None,
        }
    }

    pub(super) fn declaration(self) -> Option<Declaration<'a>> {
        match self {
            Self::Property(field) => Some(Declaration::Field(field)),
            Self::AnyRoot | Self::Open => Some(Declaration::Open),
            Self::Root(_) | Self::Opaque => None,
        }
    }

    fn permits_expression(self) -> bool {
        match self {
            // Whose login a run uses is chosen, never computed.
            Self::Property(Property::Use(_)) => false,
            Self::Property(field) => !matches!(field.expression(), ExpressionMode::Forbidden),
            Self::Open => true,
            Self::Root(_) | Self::AnyRoot | Self::Opaque => false,
        }
    }

    /// Fold the read aliases of a record and tell how its fields are declared.
    pub(super) fn properties<E>(
        self,
        values: &mut IndexMap<String, ValueTree<E>>,
    ) -> Properties<'a> {
        if let Properties::Fields(fields) = self.declared(values) {
            fold_aliases(fields, values);
        }
        self.declared(values)
    }

    /// How the fields of a record are declared whose aliases are folded.
    pub(super) fn declared<E>(self, values: &IndexMap<String, ValueTree<E>>) -> Properties<'a> {
        match self {
            Self::Root(fields) => Properties::Fields(fields),
            Self::Property(Property::Object(object)) if !object.fields.is_empty() => {
                Properties::Fields(&object.fields)
            },
            Self::Property(Property::Mode(mode)) => {
                let selected = values.get("mode").and_then(ValueTree::as_str).or_else(|| {
                    (!values.contains_key("mode"))
                        .then_some(mode.default_variant.as_deref())
                        .flatten()
                });
                Properties::Mode(selected.and_then(|key| {
                    mode.variants
                        .iter()
                        .find(|variant| variant.key == key)
                        .map(|variant| variant.field.as_ref())
                }))
            },
            Self::AnyRoot
            | Self::Open
            | Self::Property(Property::Object(_) | Property::Json(_) | Property::Dynamic(_)) => {
                Properties::Open
            },
            _ => Properties::Opaque,
        }
    }

    pub(super) fn item(self) -> Self {
        match self {
            Self::Property(Property::List(list)) => {
                list.item.as_deref().map_or(Self::Opaque, Self::Property)
            },
            Self::AnyRoot
            | Self::Open
            | Self::Property(Property::Json(_) | Property::Dynamic(_)) => Self::Open,
            _ => Self::Opaque,
        }
    }
}

impl<'a> Properties<'a> {
    pub(super) fn child(self, key: &str) -> Scope<'a> {
        self.child_that(key, |field| field.key().as_str() == key)
    }

    /// Like [`child`](Self::child), for a record whose aliases are not folded.
    fn child_by_any_name(self, name: &str) -> Scope<'a> {
        match self.child(name) {
            Scope::Opaque => self.child_that(name, |field| {
                field.read_aliases().iter().any(|it| it.as_str() == name)
            }),
            child => child,
        }
    }

    fn child_that(self, key: &str, is_it: impl Fn(&Property) -> bool) -> Scope<'a> {
        match self {
            Self::Fields(fields) => fields
                .iter()
                .find(|field| is_it(field))
                .map_or(Scope::Opaque, Scope::Property),
            Self::Mode(Some(field)) if key == "value" => Scope::Property(field),
            Self::Open => Scope::Open,
            _ => Scope::Opaque,
        }
    }
}

/// What governs `place` in `values`. The place itself may still be missing, the
/// values around it may not.
pub(super) fn scope_at<'a, E>(
    schema: &'a ValidSchema,
    values: &ValueTree<E>,
    place: &ValuePath,
) -> Scope<'a> {
    scope_along(schema, values, place, Properties::child)
}

/// Like [`scope_at`], but a field may stand in `values` under a read alias.
pub(super) fn scope_by_any_name<'a, E>(
    schema: &'a ValidSchema,
    values: &ValueTree<E>,
    place: &ValuePath,
) -> Scope<'a> {
    scope_along(schema, values, place, Properties::child_by_any_name)
}

fn scope_along<'a, E>(
    schema: &'a ValidSchema,
    values: &ValueTree<E>,
    place: &ValuePath,
    child: impl Fn(Properties<'a>, &str) -> Scope<'a>,
) -> Scope<'a> {
    let mut scope = Scope::root(schema);
    let mut around = Some(values);
    let mut here = ValuePath::root();
    for segment in place.segments() {
        scope = match around {
            Some(ValueTree::Object(values)) => child(scope.declared(values), &segment),
            Some(ValueTree::List(_)) => scope.item(),
            _ => return Scope::Opaque,
        };
        here = here.push(&segment);
        around = values.get_path(&here);
    }
    scope
}

/// Canonical key wins; otherwise the first declared alias wins. All aliases
/// are consumed, including losing aliases that might contain secret data.
pub(super) fn fold_aliases<V>(fields: &[Property], values: &mut IndexMap<String, V>) {
    for field in fields {
        let canonical = field.key().as_str();
        for alias in field.read_aliases() {
            if let Some(value) = values.shift_remove(alias.as_str()) {
                values.entry(canonical.to_owned()).or_insert(value);
            }
        }
    }
}

pub(super) struct PreparedValues {
    pub(super) values: CompiledValue,
    pub(super) expression_paths: Vec<ValuePath>,
}

/// Admission of one authored tree.
struct Admission<'a> {
    /// Places whose data another node supplies at run time.
    later: &'a [ValuePath],
    expression_paths: Vec<ValuePath>,
    /// What is wrong inside containers, so that one bad value does not hide the
    /// others.
    refused: ValidationReport,
}

impl Admission<'_> {
    fn child(&mut self, child: Result<CompiledValue, ValidationError>) -> Option<CompiledValue> {
        child.map_err(|error| self.refused.push(error)).ok()
    }
}

/// `later` names the places whose data is not there yet: they are pending like
/// an expression, whatever stands there now and whether or not the field takes
/// expressions.
#[tracing::instrument(level = "debug", skip_all, fields(property_count = schema.properties().len(), later = later.len()))]
pub(super) fn prepare_input(
    values: AuthoredValue,
    schema: &ValidSchema,
    later: &[ValuePath],
) -> Result<PreparedValues, ValidationReport> {
    values.check_budget(|expression| expression.source())?;
    let values = match schema.scalar_schema() {
        Some(scalar) => scalar.prepare_value(values, &ValuePath::root())?,
        None => values,
    };
    let mut admission = Admission {
        later,
        expression_paths: Vec::new(),
        refused: ValidationReport::new(),
    };
    let values = compile_node(
        values,
        Scope::root(schema),
        &ValuePath::root(),
        &mut admission,
        false,
    )?;
    if admission.refused.has_errors() {
        return Err(admission.refused);
    }
    values.check_budget(|program| program.source())?;
    Ok(PreparedValues {
        values,
        expression_paths: admission.expression_paths,
    })
}

fn compile_node(
    value: AuthoredValue,
    scope: Scope<'_>,
    path: &ValuePath,
    admission: &mut Admission<'_>,
    ancestor_forbids_expressions: bool,
) -> Result<CompiledValue, ValidationError> {
    let expressions_forbidden = ancestor_forbids_expressions
        || scope
            .field()
            .is_some_and(|field| matches!(field.expression(), ExpressionMode::Forbidden));
    if !matches!(&value, ValueTree::Expression(_))
        && scope
            .field()
            .is_some_and(|field| matches!(field.expression(), ExpressionMode::Required))
    {
        return Err(ValidationError::builder("expression.required")
            .at(path.clone())
            .message("field requires an authored expression")
            .build());
    }
    let later = admission.later.contains(path);
    check_choice(&value, later, scope, path)?;
    if later {
        let stand_in = Expression::with_syntax("null", ProgramSyntax::Expression);
        admission.expression_paths.push(path.clone());
        return Ok(ValueTree::Expression(stand_in.parse_at(path)?.clone()));
    }
    match value {
        ValueTree::Literal(value) => prepare_scalar(value, scope, path),
        ValueTree::Secret(secret) => prepare_secret(secret, scope, path),
        ValueTree::Use(chosen) => Ok(ValueTree::Use(chosen)),
        ValueTree::Object(mut values) => {
            let properties = scope.properties(&mut values);
            let mut compiled = IndexMap::with_capacity(values.len());
            for (key, value) in values {
                let child = compile_node(
                    value,
                    properties.child(&key),
                    &path.push(&key),
                    admission,
                    expressions_forbidden,
                );
                compiled.extend(admission.child(child).map(|child| (key, child)));
            }
            Ok(ValueTree::Object(compiled))
        },
        ValueTree::List(values) => {
            let mut compiled = Vec::with_capacity(values.len());
            for (index, value) in values.into_iter().enumerate() {
                let child = compile_node(
                    value,
                    scope.item(),
                    &path.push(index.to_string()),
                    admission,
                    expressions_forbidden,
                );
                compiled.extend(admission.child(child));
            }
            Ok(ValueTree::List(compiled))
        },
        ValueTree::Expression(expression) => {
            if expressions_forbidden || !scope.permits_expression() {
                return Err(ValidationError::builder("expression.forbidden")
                    .at(path.clone())
                    .message("expression has no permitting field declaration")
                    .build());
            }
            let program = expression.parse_at(path)?.clone();
            admission.expression_paths.push(path.clone());
            Ok(ValueTree::Expression(program))
        },
    }
}

/// Results are decoded as data, never as authoring syntax, and prepared once.
pub(super) fn prepare_result(
    scope: Scope<'_>,
    value: Value,
    path: &ValuePath,
) -> Result<ResolvedValue, ValidationError> {
    let depth = u8::try_from(path.depth()).map_err(|_| {
        ValidationError::builder("recursion_limit")
            .at(path.clone())
            .message("expression result exceeds the value depth limit")
            .build()
    })?;
    let value = ResolvedValue::from_data_at(value, path, depth)?;
    prepare_data(value, scope, path)
}

fn prepare_data(
    value: ResolvedValue,
    scope: Scope<'_>,
    path: &ValuePath,
) -> Result<ResolvedValue, ValidationError> {
    check_choice(&value, false, scope, path)?;
    match value {
        ValueTree::Literal(value) => prepare_scalar(value, scope, path),
        ValueTree::Secret(secret) => prepare_secret(secret, scope, path),
        ValueTree::Use(chosen) => Ok(ValueTree::Use(chosen)),
        ValueTree::Object(mut values) => {
            let properties = scope.properties(&mut values);
            values
                .into_iter()
                .map(|(key, value)| {
                    let child = prepare_data(value, properties.child(&key), &path.push(&key))?;
                    Ok((key, child))
                })
                .collect::<Result<_, _>>()
                .map(ValueTree::Object)
        },
        ValueTree::List(values) => values
            .into_iter()
            .enumerate()
            .map(|(index, value)| prepare_data(value, scope.item(), &path.push(index.to_string())))
            .collect::<Result<_, _>>()
            .map(ValueTree::List),
        ValueTree::Expression(impossible) => match impossible {},
    }
}

/// Refuses a chosen component where the schema has no place for it, and anything
/// else where it has one. `later` says that another node supplies the value.
fn check_choice<E>(
    value: &ValueTree<E>,
    later: bool,
    scope: Scope<'_>,
    path: &ValuePath,
) -> Result<(), ValidationError> {
    let takes = match scope.field() {
        Some(Property::Use(field)) => Some(&field.takes),
        _ => None,
    };
    let refused = match (takes, value) {
        (Some(_), ValueTree::Expression(_)) if !later => return Ok(()),
        (Some(takes), ValueTree::Use(chosen)) if !later => {
            if !takes.refuses(chosen) {
                return Ok(());
            }
            ValidationError::builder("use.other_component")
                .param("takes", takes.to_string())
                .param("chosen", chosen.of().to_owned())
                .message(format!(
                    "the field takes `{takes}`, and the chosen component is `{}`",
                    chosen.of()
                ))
        },
        (Some(takes), value) => {
            if !later && value.as_literal().is_some_and(Value::is_null) {
                return Ok(());
            }
            ValidationError::builder("use.value_given")
                .param("takes", takes.to_string())
                .message("a component is chosen in the form; data cannot name one")
        },
        (None, ValueTree::Use(_)) => ValidationError::builder("use.no_place")
            .message("the schema declares no place for a component here"),
        (None, _) => return Ok(()),
    };
    Err(refused.at(path.clone()).build())
}

fn prepare_scalar<E>(
    value: ScalarValue,
    scope: Scope<'_>,
    path: &ValuePath,
) -> Result<ValueTree<E>, ValidationError> {
    let mut value = value.into_json();
    if let Some(field) = scope.field() {
        for transformer in field.transformers() {
            value = transformer.apply(&value);
        }
        if matches!(field, Property::Secret(_))
            && let Value::String(text) = value
        {
            return Ok(ValueTree::Secret(SecretValue::string(text)));
        }
        // `10 / 2` is `5.0`, and an integer type does not read that spelling.
        if matches!(field, Property::Number(number) if number.integer)
            && let Some(integer) = value.as_number().and_then(exact_integer)
        {
            value = Value::Number(integer);
        }
    }
    ScalarValue::try_from(value)
        .map(ValueTree::Literal)
        .map_err(|error| error.at(path.clone()))
}

fn prepare_secret<E>(
    secret: SecretValue,
    scope: Scope<'_>,
    path: &ValuePath,
) -> Result<ValueTree<E>, ValidationError> {
    if let Some(field) = scope.field()
        && !field.transformers().is_empty()
        && let SecretValue::String(text) = &secret
    {
        let mut value = Value::String(text.expose().to_owned());
        for transformer in field.transformers() {
            value = transformer.apply(&value);
        }
        let Value::String(text) = value else {
            return Err(ValidationError::builder("type_mismatch")
                .at(path.clone())
                .message("a secret transformer must preserve its string type")
                .build());
        };
        return Ok(ValueTree::Secret(SecretValue::string(text)));
    }
    Ok(ValueTree::Secret(secret))
}
