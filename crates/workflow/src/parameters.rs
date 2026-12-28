//! Node parameters: plain data, and where the values that are not there yet
//! come from.

use nebula_core::NodeKey;
use nebula_schema::{
    AuthoredValue, ComponentRef, Expression, ProgramSyntax, ValidationError, ValuePath, ValueTree,
};
use serde::{Deserialize, Serialize, de};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::upgrade::SourcedTree;

/// The parameters of a node.
///
/// `data` is what the action receives. It never turns into code, whatever it
/// looks like. A value that has to be computed is `null` in `data`, and an entry
/// of `sources` says, by address, where it comes from:
///
/// ```json
/// {
///   "data": {"to": "ops@example.com", "order": {"id": null}, "subject": null, "mail": null},
///   "sources": [
///     {"kind": "reference", "path": "/order/id", "node": "load", "output": "/body/id"},
///     {"kind": "template", "path": "/subject", "text": "Order {{ $input.number }}"},
///     {"kind": "use", "path": "/mail", "id": "n2", "of": "smtp.server"}
///   ]
/// }
/// ```
///
/// Every source has a place of its own inside `data`. The type holds this: a
/// record that breaks it is refused with a [`ParametersError`], also when it is
/// read from JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ParametersWire")]
pub struct NodeParameters {
    data: Map<String, Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sources: Vec<ValueSource>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ParametersWire {
    #[serde(default)]
    data: Map<String, Value>,
    #[serde(default)]
    sources: Vec<ValueSource>,
}

impl TryFrom<ParametersWire> for NodeParameters {
    type Error = ParametersError;

    fn try_from(wire: ParametersWire) -> Result<Self, Self::Error> {
        Self::new(wire.data, wire.sources)
    }
}

/// Where a value of [`NodeParameters`] comes from when the node runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum ValueSource {
    /// The result of an expression, of whatever type it is.
    Expression {
        /// The place of the value in `data`.
        path: ValuePath,
        /// The expression, without `{{ }}` around it.
        text: String,
    },
    /// Text with `{{ }}` parts filled in.
    Template {
        /// The place of the value in `data`.
        path: ValuePath,
        /// The template.
        text: String,
    },
    /// A value from the output of another node.
    Reference {
        /// The place of the value in `data`.
        path: ValuePath,
        /// The node that produces the output. A connection has to lead from it.
        #[serde(deserialize_with = "node_key")]
        node: NodeKey,
        /// The place in the output; the empty path takes all of it.
        output: ValuePath,
    },
    /// A saved component, such as a connection or a login, that somebody chose
    /// for this place. Only a field that takes one has a place for it, and no
    /// other source can fill that field.
    Use {
        /// The place of the value in `data`.
        path: ValuePath,
        /// The saved component.
        id: String,
        /// Key of its type, such as `postgres.database`. The workflow says what
        /// it was made for even where the component is not known.
        of: String,
    },
}

/// `NodeKey` itself reads only from borrowed text, which a JSON tree in memory
/// does not have.
fn node_key<'de, D: de::Deserializer<'de>>(deserializer: D) -> Result<NodeKey, D::Error> {
    String::deserialize(deserializer)?
        .parse()
        .map_err(de::Error::custom)
}

impl ValueSource {
    /// The place in `data` this source fills.
    #[must_use]
    pub const fn path(&self) -> &ValuePath {
        match self {
            Self::Expression { path, .. }
            | Self::Template { path, .. }
            | Self::Reference { path, .. }
            | Self::Use { path, .. } => path,
        }
    }

    /// The same source for another place.
    fn at(self, path: ValuePath) -> Self {
        match self {
            Self::Expression { text, .. } => Self::Expression { path, text },
            Self::Template { text, .. } => Self::Template { path, text },
            Self::Reference { node, output, .. } => Self::Reference { path, node, output },
            Self::Use { id, of, .. } => Self::Use { path, id, of },
        }
    }

    /// The program that computes the value. A reference and a chosen component
    /// have none.
    #[must_use]
    pub fn program(&self) -> Option<Expression> {
        let (text, syntax) = match self {
            Self::Expression { text, .. } => (text, ProgramSyntax::Expression),
            Self::Template { text, .. } => (text, ProgramSyntax::Template),
            Self::Reference { .. } | Self::Use { .. } => return None,
        };
        Some(Expression::with_syntax(text.as_str(), syntax))
    }

    /// What stands at the place before the node runs, unless another node
    /// supplies it.
    fn authored(&self) -> Option<AuthoredValue> {
        match self {
            Self::Use { id, of, .. } => Some(ValueTree::Use(ComponentRef::new(id, of))),
            _ => self.program().map(ValueTree::Expression),
        }
    }
}

/// Why `data` and `sources` do not fit together.
#[derive(Debug, Clone, PartialEq, Eq, Error, nebula_error::Classify)]
#[non_exhaustive]
pub enum ParametersError {
    /// A source for the whole input. The input of a node without parameters is
    /// what the previous node sent.
    #[classify(category = "validation", code = "WORKFLOW:PARAMETER_SOURCE_ROOT")]
    #[error("a source needs a place inside `data`")]
    Root,

    /// `data` has no such place.
    #[classify(category = "validation", code = "WORKFLOW:PARAMETER_SOURCE_PLACE")]
    #[error("`data` has no place {0} for its source")]
    NoPlace(ValuePath),

    /// `data` already has a value where a source says it has to be computed.
    #[classify(category = "validation", code = "WORKFLOW:PARAMETER_SOURCE_OCCUPIED")]
    #[error("{0} has both a value and a source")]
    Occupied(ValuePath),

    /// Two sources for one place.
    #[classify(category = "validation", code = "WORKFLOW:PARAMETER_SOURCE_DUPLICATE")]
    #[error("{0} has two sources")]
    Duplicate(ValuePath),
}

impl ParametersError {
    /// The place in the parameters the error is about.
    #[must_use]
    pub fn path(&self) -> ValuePath {
        match self {
            Self::Root => ValuePath::root(),
            Self::NoPlace(path) | Self::Occupied(path) | Self::Duplicate(path) => path.clone(),
        }
    }
}

impl NodeParameters {
    /// Put `data` and `sources` together. The order of the sources carries no
    /// meaning; they are kept sorted by place.
    ///
    /// # Errors
    ///
    /// A [`ParametersError`] when a source has no place of its own in `data`,
    /// or its place is not `null`.
    pub fn new(
        data: Map<String, Value>,
        mut sources: Vec<ValueSource>,
    ) -> Result<Self, ParametersError> {
        sources.sort_by(|left, right| left.path().as_str().cmp(right.path().as_str()));
        if let Some(pair) = sources
            .windows(2)
            .find(|pair| pair[0].path() == pair[1].path())
        {
            return Err(ParametersError::Duplicate(pair[0].path().clone()));
        }
        for path in sources.iter().map(ValueSource::path) {
            let Some(key) = path.segments().next() else {
                return Err(ParametersError::Root);
            };
            let place = path
                .strip_prefix(&ValuePath::single(&key))
                .and_then(|rest| data.get(key.as_ref())?.pointer(rest.as_str()));
            match place {
                None => return Err(ParametersError::NoPlace(path.clone())),
                Some(Value::Null) => {},
                Some(_) => return Err(ParametersError::Occupied(path.clone())),
            }
        }
        Ok(Self { data, sources })
    }

    /// The data, with `null` at the place of every source.
    #[must_use]
    pub const fn data(&self) -> &Map<String, Value> {
        &self.data
    }

    /// The sources, sorted by place.
    #[must_use]
    pub fn sources(&self) -> &[ValueSource] {
        &self.sources
    }

    /// Take the record apart, to change it and put it together with
    /// [`new`](Self::new) again.
    #[must_use]
    pub fn into_parts(self) -> (Map<String, Value>, Vec<ValueSource>) {
        (self.data, self.sources)
    }

    /// One tree in which each source stands at its place, so that it goes where
    /// the values around it go.
    ///
    /// # Errors
    ///
    /// A [`ValidationError`] when the data is over the limits of a value.
    pub(crate) fn into_tree(self) -> Result<SourcedTree, ValidationError> {
        let mut tree = SourcedTree::from_data(Value::Object(self.data))?;
        for source in self.sources {
            if let Some(place) = tree.get_path_mut(source.path()) {
                *place = match source {
                    ValueSource::Use { id, of, .. } => ValueTree::Use(ComponentRef::new(id, of)),
                    source => ValueTree::Expression(source),
                };
            }
        }
        Ok(tree)
    }

    /// The reverse of [`into_tree`](Self::into_tree). Every source gets the path
    /// of the place where it now stands.
    pub(crate) fn from_tree(tree: SourcedTree) -> Self {
        let mut sources = Vec::new();
        let data = match split(tree, ValuePath::root(), &mut sources) {
            Value::Object(data) => data,
            _ => Map::new(),
        };
        sources.sort_by(|left, right| left.path().as_str().cmp(right.path().as_str()));
        Self { data, sources }
    }

    /// Whether the node has no parameters. Its input is then what the previous
    /// node sent.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// The source of the value at `path`, if it has one.
    #[must_use]
    pub fn source(&self, path: &ValuePath) -> Option<&ValueSource> {
        self.sources
            .binary_search_by(|source| source.path().as_str().cmp(path.as_str()))
            .ok()
            .map(|at| &self.sources[at])
    }

    /// Set the parameter `key` to plain data. What it was before, sources
    /// included, is gone.
    pub fn set_value(&mut self, key: impl Into<String>, value: impl Into<Value>) {
        self.replace(key.into(), value.into());
    }

    /// Compute the parameter `key` with an expression, written without `{{ }}`.
    pub fn set_expression(&mut self, key: impl Into<String>, text: impl Into<String>) {
        let path = self.replace(key.into(), Value::Null);
        self.add(ValueSource::Expression {
            path,
            text: text.into(),
        });
    }

    /// Fill the parameter `key` from a template.
    pub fn set_template(&mut self, key: impl Into<String>, text: impl Into<String>) {
        let path = self.replace(key.into(), Value::Null);
        self.add(ValueSource::Template {
            path,
            text: text.into(),
        });
    }

    /// Take the parameter `key` from the `output` of `node`.
    pub fn set_reference(&mut self, key: impl Into<String>, node: NodeKey, output: ValuePath) {
        let path = self.replace(key.into(), Value::Null);
        self.add(ValueSource::Reference { path, node, output });
    }

    /// Take the saved component `id`, which is of the type `of`, for the parameter
    /// `key`.
    pub fn set_use(
        &mut self,
        key: impl Into<String>,
        id: impl Into<String>,
        of: impl Into<String>,
    ) {
        let path = self.replace(key.into(), Value::Null);
        self.add(ValueSource::Use {
            path,
            id: id.into(),
            of: of.into(),
        });
    }

    /// Take away the value at `path` with the sources in it. A row of a list
    /// becomes `null`, so that the rows after it keep their places.
    ///
    /// Returns whether there was a value.
    pub fn remove(&mut self, path: &ValuePath) -> bool {
        let Some((group, key)) = path.parent().zip(path.last_segment()) else {
            return false;
        };
        let mut data = Value::Object(std::mem::take(&mut self.data));
        let removed = match data.pointer_mut(group.as_str()) {
            Some(Value::Object(fields)) => fields.remove(key.as_ref()).is_some(),
            Some(Value::Array(rows)) => key
                .parse::<usize>()
                .ok()
                .and_then(|row| rows.get_mut(row))
                .is_some_and(|row| !row.take().is_null()),
            _ => false,
        };
        if let Value::Object(data) = data {
            self.data = data;
        }
        if removed {
            self.sources
                .retain(|source| !source.path().starts_with(path));
        }
        removed
    }

    fn replace(&mut self, key: String, value: Value) -> ValuePath {
        let path = ValuePath::single(&key);
        self.sources
            .retain(|source| !source.path().starts_with(&path));
        self.data.insert(key, value);
        path
    }

    fn add(&mut self, source: ValueSource) {
        let at = self
            .sources
            .partition_point(|other| other.path().as_str() < source.path().as_str());
        self.sources.insert(at, source);
    }

    /// The input of the action: the data with its expressions, templates and
    /// chosen components in place, and with what `reference` returns for each
    /// reference. It is given the place, the node and the place in that node's
    /// output.
    ///
    /// # Errors
    ///
    /// What `reference` returns, or a [`ValidationError`] when the data is over
    /// the limits of a value.
    pub fn authored<E: From<ValidationError>>(
        &self,
        mut reference: impl FnMut(&ValuePath, &NodeKey, &ValuePath) -> Result<Value, E>,
    ) -> Result<AuthoredValue, E> {
        let mut data = Value::Object(self.data.clone());
        for source in &self.sources {
            if let ValueSource::Reference { path, node, output } = source
                && let Some(place) = data.pointer_mut(path.as_str())
            {
                *place = reference(path, node, output)?;
            }
        }
        let mut values = AuthoredValue::from_data(data)?;
        for source in &self.sources {
            if let Some(value) = source.authored()
                && let Some(place) = values.get_path_mut(source.path())
            {
                *place = value;
            }
        }
        Ok(values)
    }
}

/// Take the sources out of a tree and leave `null` in their places.
fn split(tree: SourcedTree, here: ValuePath, sources: &mut Vec<ValueSource>) -> Value {
    match tree {
        ValueTree::Literal(value) => value.into_json(),
        ValueTree::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| {
                    let value = split(value, here.push(&key), sources);
                    (key, value)
                })
                .collect(),
        ),
        ValueTree::List(rows) => Value::Array(
            rows.into_iter()
                .enumerate()
                .map(|(row, value)| split(value, here.push(row.to_string()), sources))
                .collect(),
        ),
        ValueTree::Expression(source) => {
            sources.push(source.at(here));
            Value::Null
        },
        ValueTree::Use(chosen) => {
            sources.push(ValueSource::Use {
                path: here,
                id: chosen.id().to_owned(),
                of: chosen.of().to_owned(),
            });
            Value::Null
        },
        // The data of a node becomes no secret on the way into a tree.
        ValueTree::Secret(_) => Value::Null,
    }
}

#[cfg(test)]
#[path = "parameters_tests.rs"]
mod tests;
