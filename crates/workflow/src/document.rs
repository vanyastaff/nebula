//! Workflow definitions as JSON: moving an older document to the current
//! format, and saying which node has a parameter record that cannot be read.

use nebula_core::NodeKey;
use nebula_schema::{CompiledProgram, ProgramSyntax, ValuePath};
use serde::Deserialize;
use serde_json::{Map, Value};
use thiserror::Error;

use crate::{
    CURRENT_SCHEMA_VERSION, NodeParameters, ParametersError, ValueSource, WorkflowDefinition,
};

/// The format whose nodes had one tagged value per parameter.
const TAGGED_PARAMETERS: u64 = 2;

/// Why a workflow document cannot be used. No value of the document is in here,
/// only addresses.
#[derive(Debug, Error, nebula_error::Classify)]
#[non_exhaustive]
pub enum DocumentError {
    /// Something in the parameters of a node is not written the way the format
    /// asks for.
    #[classify(category = "validation", code = "WORKFLOW:PARAMETERS_RECORD")]
    #[error("{address}: {reason}")]
    Record {
        /// JSON pointer, `/nodes/{node}/parameters/...`.
        address: String,
        /// What is expected there.
        reason: &'static str,
    },

    /// The sources of a node do not fit its data.
    #[classify(category = "validation", code = "WORKFLOW:PARAMETERS_SOURCE")]
    #[error("{address}: {source}")]
    Source {
        /// JSON pointer of the value, `/nodes/{node}/parameters/...`.
        address: String,
        /// What is wrong with its source.
        source: ParametersError,
    },

    /// The document is not a workflow definition.
    #[classify(category = "validation", code = "WORKFLOW:INVALID_DOCUMENT")]
    #[error("the document is not a workflow definition")]
    Decode(#[source] serde_json::Error),
}

impl DocumentError {
    /// The place the error is about, `/nodes/{node}/parameters/...`. A document
    /// that is no workflow definition has none.
    #[must_use]
    pub fn address(&self) -> Option<&str> {
        match self {
            Self::Record { address, .. } | Self::Source { address, .. } => Some(address),
            Self::Decode(_) => None,
        }
    }
}

impl WorkflowDefinition {
    /// Read a stored document, also one of the previous format.
    ///
    /// # Errors
    ///
    /// A [`DocumentError`] that names the node when its parameters cannot be
    /// read.
    pub fn from_document(mut document: Value) -> Result<Self, DocumentError> {
        upgrade_document(&mut document)?;
        check_document_parameters(&document)?;
        // Keys are read from text alone, not from a tree in memory.
        serde_json::from_str(&document.to_string()).map_err(DocumentError::Decode)
    }
}

/// Move a document of format 2 to the current one: the parameters of every node
/// become [`NodeParameters`]. A document without a number counts as format 2,
/// because everything that writes format 3 writes its number too. Other
/// documents stay as they are.
///
/// A program keeps its meaning. Format 2 left it to the text of an expression
/// whether it was one or a template; here that is decided once and written down.
///
/// # Errors
///
/// [`DocumentError::Record`] for a parameter that format 2 did not have. The
/// document is then unchanged.
pub fn upgrade_document(document: &mut Value) -> Result<(), DocumentError> {
    let Some(document) = document.as_object_mut() else {
        return Ok(());
    };
    match document.get("schema_version") {
        None => {},
        Some(version) if version.as_u64() == Some(TAGGED_PARAMETERS) => {},
        Some(_) => return Ok(()),
    }
    let mut upgraded = Vec::new();
    for (index, node) in nodes(document).enumerate() {
        let Some(old) = node.get("parameters").and_then(Value::as_object) else {
            continue;
        };
        let mut parameters = NodeParameters::default();
        for (key, parameter) in old {
            upgrade_parameter(&mut parameters, key, parameter).ok_or_else(|| {
                DocumentError::Record {
                    address: address(node, index, &ValuePath::single(key)),
                    reason: "expected a literal, expression, template or reference",
                }
            })?;
        }
        let parameters = serde_json::to_value(parameters).map_err(DocumentError::Decode)?;
        upgraded.push((index, parameters));
    }
    if let Some(nodes) = document.get_mut("nodes").and_then(Value::as_array_mut) {
        for (index, parameters) in upgraded {
            nodes[index]["parameters"] = parameters;
        }
    }
    document.insert("schema_version".to_owned(), CURRENT_SCHEMA_VERSION.into());
    Ok(())
}

fn upgrade_parameter(parameters: &mut NodeParameters, key: &str, old: &Value) -> Option<()> {
    let text = |name: &str| old.get(name)?.as_str();
    match text("type")? {
        "literal" => parameters.set_value(key, old.get("value")?.clone()),
        "expression" => match settle(text("expr")?) {
            (ProgramSyntax::Template, template) => parameters.set_template(key, template),
            (_, expression) => parameters.set_expression(key, expression),
        },
        "template" => parameters.set_template(key, text("template")?),
        "reference" => parameters.set_reference(
            key,
            text("node_key")?.parse::<NodeKey>().ok()?,
            ValuePath::from_pointer(text("output_path")?).ok()?,
        ),
        _ => return None,
    }
    Some(())
}

/// What the text of a format 2 expression was: an expression without its braces,
/// or a template. Text that never compiled stays an expression, for its author
/// to see and repair.
#[must_use]
pub fn settle(expression: &str) -> (ProgramSyntax, String) {
    CompiledProgram::settle_auto(expression)
        .unwrap_or_else(|_| (ProgramSyntax::Expression, expression.to_owned()))
}

/// Check the parameter records of a document that may still be a draft: the
/// rest of it need not be there yet.
///
/// # Errors
///
/// The first record that cannot be read, with its address.
pub fn check_document_parameters(document: &Value) -> Result<(), DocumentError> {
    let Some(document) = document.as_object() else {
        return Ok(());
    };
    for (index, node) in nodes(document).enumerate() {
        if let Some(parameters) = node.get("parameters") {
            check_record(parameters, |place| address(node, index, place))?;
        }
    }
    Ok(())
}

fn check_record(
    record: &Value,
    address: impl Fn(&ValuePath) -> String,
) -> Result<(), DocumentError> {
    let refuse = |place: &ValuePath, reason| DocumentError::Record {
        address: address(place),
        reason,
    };
    let Some(record) = record.as_object() else {
        return Err(refuse(&ValuePath::root(), "expected `data` and `sources`"));
    };
    if let Some(key) = record
        .keys()
        .find(|key| !matches!(key.as_str(), "data" | "sources"))
    {
        return Err(refuse(
            &ValuePath::single(key),
            "unknown field; values stand in `data`",
        ));
    }
    let data = match record.get("data") {
        None => Map::new(),
        Some(Value::Object(data)) => data.clone(),
        Some(_) => {
            return Err(refuse(&ValuePath::single("data"), "expected an object"));
        },
    };
    let list = ValuePath::single("sources");
    let mut sources = Vec::new();
    match record.get("sources") {
        None => {},
        Some(Value::Array(entries)) => {
            for (index, entry) in entries.iter().enumerate() {
                sources.push(ValueSource::deserialize(entry).map_err(|_| {
                    refuse(
                        &list.push(index.to_string()),
                        "expected `kind` expression or template with `path` and `text`, \
                         or reference with `path`, `node` and `output`",
                    )
                })?);
            }
        },
        Some(_) => return Err(refuse(&list, "expected a list")),
    }
    NodeParameters::new(data, sources)
        .map(|_| ())
        .map_err(|source| DocumentError::Source {
            address: address(&source.path()),
            source,
        })
}

fn nodes(document: &Map<String, Value>) -> impl Iterator<Item = &Value> {
    document
        .get("nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The address of a place in the parameters of a node, by its key, or by its
/// position while it has none.
fn address(node: &Value, index: usize, place: &ValuePath) -> String {
    let node = node
        .get("id")
        .and_then(Value::as_str)
        .map_or_else(|| index.to_string(), ToOwned::to_owned);
    format!("/nodes{}/parameters{place}", ValuePath::single(node))
}

#[cfg(test)]
#[path = "document_tests.rs"]
mod tests;
