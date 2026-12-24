//! Authority-free immutable executable-plan contracts.

use core::fmt;
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap, HashSet},
};

use indexmap::IndexMap;
use nebula_core::{
    ActionKey, CredentialKey, ExecutablePlanRevisionId, NodeKey, PluginKey, PluginSetId, PortKey,
    ResourceKey, WorkerFlavorRevisionId, WorkflowId, WorkflowVersionId,
};
use nebula_credential::Capabilities;
use nebula_error::ActivationDiagnostic;
use nebula_schema::{
    Assignability, AuthoredValue, Declaration, DeferredReason, FieldKey, InputSchema, OutputSchema,
    PathWalk, PendingValidation, ProgramSyntax, Property, RequiredMode, ResolvedValue, RootShape,
    Schema, SchemaKind, ValidSchema, ValidationError, ValidationReport, ValuePath,
    canonical_json_v1, explain_assignable, explain_field_assignable, explain_root_field_assignable,
};
use nebula_workflow::{NodeParameters, ValueSource, VersionLine};
use semver::{BuildMetadata, Prerelease, Version};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::compiler::JsonPointer;

pub(crate) const RECORD_VERSION_V1: u16 = 1;
pub(crate) const COMPILER_VERSION_GRAPH_V1: u16 = 1;
pub(crate) const COMPILER_VERSION_GRAPH_V3: u16 = 3;
pub(crate) const COMPILER_VERSION_GRAPH_V4: u16 = 4;
pub(crate) const COMPILER_VERSION_GRAPH_V5: u16 = 5;
/// The first epoch whose action effect records may carry `Journaled`.
pub(crate) const COMPILER_VERSION_GRAPH_V6: u16 = 6;
/// The first epoch whose action kind records may carry `Agent`.
pub(crate) const COMPILER_VERSION_GRAPH_V7: u16 = 7;
/// The first epoch whose node parameters are data and sources.
pub(crate) const COMPILER_VERSION_GRAPH_V8: u16 = 8;
pub(crate) const CANONICAL_HASH_VERSION_V1: u16 = 1;
pub(crate) const CANONICAL_HASH_VERSION_V2: u16 = 2;
pub(crate) const CANONICAL_HASH_VERSION_V3: u16 = 3;
pub(crate) const INTRINSIC_ERROR_PORT: &str = "error";
/// The port of a dynamic output that fires when no item of its list applies.
const FALLBACK_OUTPUT_PORT: &str = "default";
const EXECUTABLE_PLAN_GRAPH_V1_DOMAIN: &[u8] = b"nebula.executable-plan.graph.v1";
const EXECUTABLE_PLAN_GRAPH_V2_DOMAIN: &[u8] = b"nebula.executable-plan.graph.v2";
const EXECUTABLE_PLAN_GRAPH_V3_DOMAIN: &[u8] = b"nebula.executable-plan.graph.v3";
pub(crate) const SCHEMA_WIRE_VERSION_GRAPH_V1: u16 = 1;
pub(crate) const SCHEMA_WIRE_VERSION_SCALAR_V2: u16 = 2;
pub(crate) const SCHEMA_WIRE_VERSION_PROPERTY_V3: u16 = 3;
const PROPERTY_POLICY_VERSION_V2: u16 = 2;
// Graph-v4's scalar envelope admits descriptor v1, not a future writer's grammar.
const _: () = assert!(nebula_schema::ScalarSchema::WIRE_VERSION == 1);
// A new schema writer requires an explicit plan-epoch decision.
// Writers v3 (the `json` field kind and a select's value type) and v4 (the `use`
// field kind) stay in the current epoch: a reader that predates them refuses such
// a record, because an unknown field kind and a member it cannot write back are
// both non-canonical.
const _: () = assert!(nebula_schema::SCHEMA_WIRE_VERSION == 4);
/// The workflow format of the epochs before graph-v8.
const TAGGED_PARAMETERS_WORKFLOW_VERSION: u32 = 2;
// A plan keeps the parameters as the workflow format writes them, so the next
// format requires an explicit plan-epoch decision too.
const _: () = assert!(nebula_workflow::CURRENT_SCHEMA_VERSION == 3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanEpoch {
    GraphV1,
    GraphV3,
    GraphV4Legacy,
    GraphV4,
    GraphV5,
    /// Graph-v5 semantics whose effect grammar adds `Journaled`.
    GraphV6,
    /// Graph-v6 semantics whose action kind grammar adds `Agent`.
    GraphV7,
    /// Graph-v7 semantics whose node parameters are data and sources.
    GraphV8,
}

impl PlanEpoch {
    pub(crate) const CURRENT: Self = Self::GraphV8;

    pub(crate) const fn from_record(
        compiler_version: u16,
        canonical_hash_version: u16,
    ) -> Option<Self> {
        match (compiler_version, canonical_hash_version) {
            (COMPILER_VERSION_GRAPH_V1, CANONICAL_HASH_VERSION_V1) => Some(Self::GraphV1),
            (COMPILER_VERSION_GRAPH_V3, CANONICAL_HASH_VERSION_V2) => Some(Self::GraphV3),
            (COMPILER_VERSION_GRAPH_V4, CANONICAL_HASH_VERSION_V2) => Some(Self::GraphV4Legacy),
            (COMPILER_VERSION_GRAPH_V4, CANONICAL_HASH_VERSION_V3) => Some(Self::GraphV4),
            (COMPILER_VERSION_GRAPH_V5, CANONICAL_HASH_VERSION_V3) => Some(Self::GraphV5),
            (COMPILER_VERSION_GRAPH_V6, CANONICAL_HASH_VERSION_V3) => Some(Self::GraphV6),
            (COMPILER_VERSION_GRAPH_V7, CANONICAL_HASH_VERSION_V3) => Some(Self::GraphV7),
            (COMPILER_VERSION_GRAPH_V8, CANONICAL_HASH_VERSION_V3) => Some(Self::GraphV8),
            _ => None,
        }
    }

    pub(crate) const fn compiler_version(self) -> u16 {
        match self {
            Self::GraphV1 => COMPILER_VERSION_GRAPH_V1,
            Self::GraphV3 => COMPILER_VERSION_GRAPH_V3,
            Self::GraphV4Legacy | Self::GraphV4 => COMPILER_VERSION_GRAPH_V4,
            Self::GraphV5 => COMPILER_VERSION_GRAPH_V5,
            Self::GraphV6 => COMPILER_VERSION_GRAPH_V6,
            Self::GraphV7 => COMPILER_VERSION_GRAPH_V7,
            Self::GraphV8 => COMPILER_VERSION_GRAPH_V8,
        }
    }

    pub(crate) const fn canonical_hash_version(self) -> u16 {
        match self {
            Self::GraphV1 => CANONICAL_HASH_VERSION_V1,
            Self::GraphV3 => CANONICAL_HASH_VERSION_V2,
            Self::GraphV4Legacy => CANONICAL_HASH_VERSION_V2,
            Self::GraphV4 | Self::GraphV5 | Self::GraphV6 | Self::GraphV7 | Self::GraphV8 => {
                CANONICAL_HASH_VERSION_V3
            },
        }
    }

    pub(crate) const fn records_effect_contract(self) -> bool {
        matches!(
            self,
            Self::GraphV3
                | Self::GraphV4Legacy
                | Self::GraphV4
                | Self::GraphV5
                | Self::GraphV6
                | Self::GraphV7
                | Self::GraphV8
        )
    }

    /// Whether this epoch's effect grammar includes `Journaled`. Earlier
    /// epochs froze a closed grammar without it, so a `Journaled` record
    /// labelled with one of them is non-canonical, never reinterpreted.
    pub(crate) const fn records_journaled_effects(self) -> bool {
        matches!(self, Self::GraphV6 | Self::GraphV7 | Self::GraphV8)
    }

    /// Whether this epoch's action kind grammar includes `Agent`. Earlier
    /// epochs froze a closed grammar without it, so an `Agent` record
    /// labelled with one of them is non-canonical, never reinterpreted.
    pub(crate) const fn records_agent_kind(self) -> bool {
        matches!(self, Self::GraphV7 | Self::GraphV8)
    }

    /// Whether this epoch records node parameters as data and sources. Earlier
    /// epochs recorded one tagged value per parameter.
    pub(crate) const fn records_value_sources(self) -> bool {
        matches!(self, Self::GraphV8)
    }

    const fn workflow_definition_schema_version(self) -> u32 {
        if self.records_value_sources() {
            nebula_workflow::CURRENT_SCHEMA_VERSION
        } else {
            TAGGED_PARAMETERS_WORKFLOW_VERSION
        }
    }

    const fn supports_intrinsic_error_port(self) -> bool {
        matches!(
            self,
            Self::GraphV3
                | Self::GraphV4Legacy
                | Self::GraphV4
                | Self::GraphV5
                | Self::GraphV6
                | Self::GraphV7
                | Self::GraphV8
        )
    }

    const fn records_binding_selector_provenance(self) -> bool {
        matches!(
            self,
            Self::GraphV4 | Self::GraphV5 | Self::GraphV6 | Self::GraphV7 | Self::GraphV8
        )
    }

    const fn supports_scalar_schema(self) -> bool {
        matches!(
            self,
            Self::GraphV4Legacy
                | Self::GraphV4
                | Self::GraphV5
                | Self::GraphV6
                | Self::GraphV7
                | Self::GraphV8
        )
    }

    const fn supports_static_root_rules(self) -> bool {
        matches!(
            self,
            Self::GraphV4Legacy
                | Self::GraphV4
                | Self::GraphV5
                | Self::GraphV6
                | Self::GraphV7
                | Self::GraphV8
        )
    }

    const fn supports_property_policy(self) -> bool {
        matches!(
            self,
            Self::GraphV5 | Self::GraphV6 | Self::GraphV7 | Self::GraphV8
        )
    }
}

/// A non-empty, canonically ordered set of plan-activation diagnostics.
#[derive(thiserror::Error)]
#[error("workflow plan compilation failed")]
pub struct PlanCompilationError {
    diagnostics: Box<[ActivationDiagnostic]>,
    bindings: Box<[PlanBindingRequirement]>,
    #[source]
    metadata_source: Option<nebula_metadata::MetadataBuildError>,
}

impl PlanCompilationError {
    pub(crate) fn new(diagnostics: Vec<ActivationDiagnostic>) -> Option<Self> {
        let diagnostics = nebula_error::canonical_diagnostics(diagnostics);
        (!diagnostics.is_empty()).then(|| Self {
            diagnostics: diagnostics.into_boxed_slice(),
            bindings: Box::default(),
            metadata_source: None,
        })
    }

    pub(crate) fn with_bindings(mut self, bindings: &[RecordedBindingV1]) -> Self {
        self.bindings = bindings
            .iter()
            .filter_map(|binding| binding.try_into().ok())
            .collect();
        self
    }

    pub(crate) fn invalid_compiled_record() -> Self {
        let diagnostic = ActivationDiagnostic::new(
            "PLUGIN_PLAN_GRAPH_V1:INVALID_COMPILED_RECORD",
            "/workflow",
            "<canonical-graph-v1-plan>",
            "<unsupported-variant>",
            "repair the reported workflow or component contract",
        )
        .expect("the compiled-record diagnostic has five non-empty constant fields");
        Self {
            diagnostics: vec![diagnostic].into_boxed_slice(),
            bindings: Box::default(),
            metadata_source: None,
        }
    }

    pub(crate) fn metadata(error: nebula_metadata::MetadataBuildError) -> Self {
        let mut failure = Self::invalid_compiled_record();
        failure.metadata_source = Some(error);
        failure
    }

    /// Canonically sorted, duplicate-free activation diagnostics.
    #[must_use]
    pub fn diagnostics(&self) -> &[ActivationDiagnostic] {
        &self.diagnostics
    }

    /// The slots that the compiler could read in the refused workflow.
    ///
    /// Whether they are filled is a question of its own, so somebody who repairs
    /// the workflow can be told about both at once. A slot that the diagnostics
    /// name is not among them.
    #[must_use]
    pub fn bindings(&self) -> &[PlanBindingRequirement] {
        &self.bindings
    }
}

impl fmt::Debug for PlanCompilationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PlanCompilationError")
            .field("diagnostic_count", &self.diagnostics.len())
            .finish()
    }
}

impl nebula_error::Classify for PlanCompilationError {
    fn category(&self) -> nebula_error::ErrorCategory {
        nebula_error::ErrorCategory::Validation
    }

    fn code(&self) -> nebula_error::ErrorCode {
        nebula_error::ErrorCode::new("PLUGIN_PLAN_COMPILE:INVALID_WORKFLOW")
    }
}

/// The workflow site that requires an abstract resource or credential binding.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlanBindingSite {
    /// An executable graph node.
    Node(NodeKey),
    /// A workflow trigger binding.
    Trigger(NodeKey),
}

/// The exact component contract required at an abstract binding site.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlanBindingContract {
    /// A resource contract.
    #[non_exhaustive]
    Resource {
        /// Exact resource contract key.
        key: ResourceKey,
        /// Exact resource contract version.
        version: Version,
    },
    /// A credential contract.
    #[non_exhaustive]
    Credential {
        /// Exact credential contract key.
        key: CredentialKey,
        /// Exact credential contract version.
        version: Version,
        /// Capabilities the selected credential must provide.
        required_capabilities: Capabilities,
    },
}

/// How an authority-free binding selector entered the compiled plan.
///
/// This is syntax provenance, not tenant authority. Activation must resolve defaults as
/// owner-local names and parse overrides as typed identifiers without guessing from prefixes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlanBindingSelectorProvenance {
    /// A legacy recorded plan did not preserve selector provenance.
    Legacy,
    /// The slot used its owner-local slot-key name.
    DefaultName,
    /// A workflow node explicitly selected a credential identifier.
    CredentialIdOverride,
    /// A workflow node explicitly selected a resource identifier.
    ResourceIdOverride,
}

/// One authority-free binding requirement compiled from workflow intent.
///
/// The selector remains an untrusted abstract author selector. It is not a
/// tenant-scoped resource or credential identifier and carries no authority.
#[derive(Clone, PartialEq, Eq)]
pub struct PlanBindingRequirement {
    site: PlanBindingSite,
    slot_key: String,
    selector: String,
    selector_provenance: PlanBindingSelectorProvenance,
    contract: PlanBindingContract,
    required: bool,
    lazy: bool,
}

impl PlanBindingRequirement {
    /// Node or trigger site that declares this slot.
    #[must_use]
    pub const fn site(&self) -> &PlanBindingSite {
        &self.site
    }

    /// Stable dependency slot key.
    #[must_use]
    pub fn slot_key(&self) -> &str {
        &self.slot_key
    }

    /// RFC 6901 address of the slot in the workflow, the same one that the
    /// diagnostics of a compilation use.
    #[must_use]
    pub fn pointer(&self) -> String {
        match &self.site {
            PlanBindingSite::Node(node) => JsonPointer::root("nodes")
                .child(node.as_str())
                .child("slot_bindings"),
            PlanBindingSite::Trigger(trigger) => JsonPointer::root("trigger_bindings")
                .child(trigger.as_str())
                .child("bindings"),
        }
        .child(&self.slot_key)
        .into_string()
    }

    /// Abstract author selector to resolve under authenticated scope.
    #[must_use]
    pub fn selector(&self) -> &str {
        &self.selector
    }

    /// Returns the selector's authoring provenance without interpreting its text.
    #[must_use]
    pub const fn selector_provenance(&self) -> PlanBindingSelectorProvenance {
        self.selector_provenance
    }

    /// Exact resource or credential contract required by the slot.
    #[must_use]
    pub const fn contract(&self) -> &PlanBindingContract {
        &self.contract
    }

    /// Whether activation requires a matching binding.
    #[must_use]
    pub const fn required(&self) -> bool {
        self.required
    }

    /// Whether the runtime may resolve the binding lazily.
    #[must_use]
    pub const fn lazy(&self) -> bool {
        self.lazy
    }
}

impl fmt::Debug for PlanBindingRequirement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PlanBindingRequirement")
            .field("site", &self.site)
            .field("slot_key", &self.slot_key)
            .field("selector_provenance", &self.selector_provenance)
            .field("contract", &self.contract)
            .field("required", &self.required)
            .field("lazy", &self.lazy)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RecordedPlanProfileV1 {
    #[serde(rename = "graph-v1")]
    GraphV1,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_field_names,
    reason = "workflow-qualified names are the stable Graph-v1 record contract"
)]
pub(crate) struct RecordedPlanManifestV1 {
    pub(crate) workflow_definition_schema_version: u32,
    pub(crate) workflow_id: WorkflowId,
    pub(crate) workflow_semantic_version: RecordedWorkflowVersionV1,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedWorkflowVersionV1 {
    pub(crate) major: u32,
    pub(crate) minor: u32,
    pub(crate) patch: u32,
    pub(crate) pre: Option<String>,
    pub(crate) build: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedSemverV1 {
    pub(crate) major: u64,
    pub(crate) minor: u64,
    pub(crate) patch: u64,
    pub(crate) pre: String,
    pub(crate) build: String,
}

impl RecordedSemverV1 {
    /// The versions that keep the promises of this one.
    pub(crate) const fn line(&self) -> VersionLine {
        VersionLine::new(self.major, self.minor)
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedPluginV1 {
    pub(crate) key: String,
    pub(crate) version: RecordedSemverV1,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordedActionKindV1 {
    Stateless,
    Stateful,
    Control,
    Trigger,
    /// An agent's turn loop (experimental: journaled turns). Only epoch 7
    /// records it; a build from before 0.32.0 refuses epoch 7 by its header.
    Agent,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordedIsolationV1 {
    None,
    CapabilityGated,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordedCheckpointPolicyV1 {
    Inherit,
    OnePass,
    Stepwise,
    ForcedHandoff,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum RecordedInputPortV1 {
    Flow {
        key: String,
    },
    Support {
        key: String,
        required: bool,
        multi: bool,
        allowed_node_types: Option<Box<[String]>>,
        allowed_tags: Option<Box<[String]>>,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordedFlowKindV1 {
    Main,
    Error,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum RecordedOutputPortV1 {
    Flow {
        key: String,
        flow_kind: RecordedFlowKindV1,
    },
    Dynamic {
        key: String,
        source_field: String,
        label_field: Option<String>,
        include_fallback: bool,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedDependencyV1 {
    pub(crate) key: String,
    pub(crate) required: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum RecordedSlotV1 {
    Resource {
        slot_key: String,
        default_selector: String,
        contract_key: String,
        required: bool,
        lazy: bool,
    },
    Credential {
        slot_key: String,
        default_selector: String,
        contract_key: String,
        required: bool,
        lazy: bool,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedDependenciesV1 {
    pub(crate) credentials: Box<[RecordedDependencyV1]>,
    pub(crate) resources: Box<[RecordedDependencyV1]>,
    pub(crate) slots: Box<[RecordedSlotV1]>,
}

#[derive(Clone, PartialEq)]
pub(crate) struct RecordedSchemaV1 {
    pub(crate) schema_wire_version: u16,
    pub(crate) schema: ValidSchema,
}

impl RecordedSchemaV1 {
    pub(crate) fn new(schema: ValidSchema) -> Self {
        Self {
            schema_wire_version: Self::version_for(&schema),
            schema,
        }
    }

    fn version_for(schema: &ValidSchema) -> u16 {
        // Plan envelope versions are pinned protocols, not the schema crate's
        // latest writer version. Legacy definitions keep their original bytes.
        if schema.policy_version() == PROPERTY_POLICY_VERSION_V2 {
            return SCHEMA_WIRE_VERSION_PROPERTY_V3;
        }
        match schema.root_shape() {
            RootShape::Any | RootShape::Record(_) | RootShape::Union(_) => {
                SCHEMA_WIRE_VERSION_GRAPH_V1
            },
            RootShape::Scalar(_) => SCHEMA_WIRE_VERSION_SCALAR_V2,
        }
    }
}

#[derive(Serialize)]
#[serde(deny_unknown_fields)]
struct RecordedSchemaSerializeV1<'a> {
    schema_wire_version: u16,
    schema: &'a ValidSchema,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordedSchemaDeserializeV1 {
    schema_wire_version: u16,
    #[serde(deserialize_with = "deserialize_schema_definition")]
    schema: Value,
}

#[tracing::instrument(level = "debug", skip_all)]
fn deserialize_schema_definition<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Value, D::Error> {
    struct DefinitionVisitor;

    impl<'de> serde::de::Visitor<'de> for DefinitionVisitor {
        type Value = Value;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a schema definition with unique members")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut fields: A) -> Result<Value, A::Error> {
            let mut definition = serde_json::Map::new();
            while let Some(key) = fields.next_key::<String>()? {
                if definition.contains_key(&key) {
                    return Err(serde::de::Error::custom(
                        "duplicate schema definition member",
                    ));
                }
                definition.insert(key, fields.next_value()?);
            }
            Ok(Value::Object(definition))
        }
    }

    // Check the semantic marker before Value can erase duplicate members.
    deserializer
        .deserialize_map(DefinitionVisitor)
        .map_err(|_| serde::de::Error::custom("invalid recorded schema definition"))
}

impl Serialize for RecordedSchemaV1 {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        RecordedSchemaSerializeV1 {
            schema_wire_version: self.schema_wire_version,
            schema: &self.schema,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RecordedSchemaV1 {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let recorded = RecordedSchemaDeserializeV1::deserialize(deserializer)?;
        let policy = recorded.schema.get("policy_version");
        let supported_envelope = match recorded.schema_wire_version {
            SCHEMA_WIRE_VERSION_GRAPH_V1 | SCHEMA_WIRE_VERSION_SCALAR_V2 => policy.is_none(),
            SCHEMA_WIRE_VERSION_PROPERTY_V3 => {
                policy.and_then(Value::as_u64) == Some(u64::from(PROPERTY_POLICY_VERSION_V2))
            },
            _ => false,
        };
        if !supported_envelope {
            return Err(serde::de::Error::custom(
                "unsupported recorded schema envelope or policy",
            ));
        }
        let schema_wire = serde_json::to_string(&recorded.schema)
            .map_err(|_| serde::de::Error::custom("invalid Graph-v1 schema wire"))?;
        let schema = serde_json::from_str::<ValidSchema>(&schema_wire)
            .map_err(|_| serde::de::Error::custom("invalid Graph-v1 schema wire"))?;
        if recorded.schema_wire_version != Self::version_for(&schema) {
            return Err(serde::de::Error::custom(
                "recorded schema envelope does not match its definition",
            ));
        }
        let normalized = serde_json::to_value(&schema)
            .map_err(|_| serde::de::Error::custom("invalid Graph-v1 schema wire"))?;
        let recorded_bytes = canonical_json_v1(&recorded.schema)
            .map_err(|_| serde::de::Error::custom("invalid Graph-v1 schema wire"))?;
        let normalized_bytes = canonical_json_v1(&normalized)
            .map_err(|_| serde::de::Error::custom("invalid Graph-v1 schema wire"))?;
        if recorded_bytes != normalized_bytes {
            return Err(serde::de::Error::custom("invalid Graph-v1 schema wire"));
        }
        Ok(Self {
            schema_wire_version: recorded.schema_wire_version,
            schema,
        })
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedActionV1 {
    pub(crate) key: String,
    pub(crate) plugin_key: String,
    pub(crate) version: RecordedSemverV1,
    pub(crate) kind: RecordedActionKindV1,
    pub(crate) isolation: RecordedIsolationV1,
    pub(crate) checkpoint_policy: RecordedCheckpointPolicyV1,
    pub(crate) max_concurrent: Option<u32>,
    pub(crate) inputs: Box<[RecordedInputPortV1]>,
    pub(crate) outputs: Box<[RecordedOutputPortV1]>,
    pub(crate) input_schema: RecordedSchemaV1,
    pub(crate) output_schema: RecordedSchemaV1,
    pub(crate) dependencies: RecordedDependenciesV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) effect_contract: Option<crate::plan_effect::RecordedActionEffectV1>,
    /// Whether the ports are conditions on the nodes behind them. Left out if
    /// not, so that the plans of before this field keep their identity.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) gate: bool,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedResourceV1 {
    pub(crate) key: String,
    pub(crate) plugin_key: String,
    pub(crate) version: RecordedSemverV1,
    pub(crate) configuration_schema: RecordedSchemaV1,
    pub(crate) dependencies: RecordedDependenciesV1,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordedAuthPatternV1 {
    NoAuth,
    SecretToken,
    IdentityPassword,
    OAuth2,
    KeyPair,
    Certificate,
    RequestSigning,
    ConnectionUri,
    InstanceIdentity,
    SharedSecret,
    Custom,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedCredentialV1 {
    pub(crate) key: String,
    pub(crate) plugin_key: String,
    pub(crate) version: RecordedSemverV1,
    pub(crate) pattern: RecordedAuthPatternV1,
    pub(crate) properties_schema: RecordedSchemaV1,
    pub(crate) capability_bits: u8,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedDurationV1 {
    pub(crate) seconds: u64,
    pub(crate) nanoseconds: u32,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedRetryV1 {
    pub(crate) max_attempts: u32,
    pub(crate) initial_delay_ms: u64,
    pub(crate) max_delay_ms: u64,
    pub(crate) backoff_multiplier_bits: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedRateLimitV1 {
    pub(crate) max_requests: u32,
    pub(crate) window_seconds: u64,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedNodeV1 {
    pub(crate) id: String,
    pub(crate) plugin_key: String,
    pub(crate) action_key: String,
    pub(crate) action_version: RecordedSemverV1,
    pub(crate) parameters: RecordedParametersV1,
    pub(crate) retry_policy: Option<RecordedRetryV1>,
    pub(crate) timeout: Option<RecordedDurationV1>,
    pub(crate) rate_limit: Option<RecordedRateLimitV1>,
    pub(crate) enabled: bool,
}

/// The parameters of a node, in the grammar of the record's epoch.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum RecordedParametersV1 {
    /// Up to graph-v7: one tagged value per parameter, sorted by key.
    Tagged(Box<[RecordedParameterV1]>),
    /// From graph-v8 on: the parameters as the workflow has them.
    Sourced(NodeParameters),
}

impl RecordedParametersV1 {
    fn is_empty(&self) -> bool {
        match self {
            Self::Tagged(recorded) => recorded.is_empty(),
            Self::Sourced(parameters) => parameters.is_empty(),
        }
    }

    /// The parameters as the engine works with them. A recorded expression that
    /// left it to its text whether it was a template is settled here.
    pub(crate) fn node_parameters(
        &self,
    ) -> Result<Cow<'_, NodeParameters>, ExecutablePlanIntegrityError> {
        let recorded = match self {
            Self::Sourced(parameters) => return Ok(Cow::Borrowed(parameters)),
            Self::Tagged(recorded) => recorded,
        };
        let mut parameters = NodeParameters::default();
        for parameter in recorded {
            let key = parameter.key.as_str();
            match &parameter.value {
                RecordedParameterValueV1::Literal { value } => {
                    parameters.set_value(key, value.clone());
                },
                RecordedParameterValueV1::Expression { expression } => {
                    match nebula_workflow::settle(expression) {
                        (ProgramSyntax::Template, text) => parameters.set_template(key, text),
                        (_, text) => parameters.set_expression(key, text),
                    }
                },
                RecordedParameterValueV1::Template { template } => {
                    parameters.set_template(key, template.as_str());
                },
                RecordedParameterValueV1::Reference {
                    node_key,
                    output_path,
                } => {
                    let node = node_key
                        .parse()
                        .map_err(|_| noncanonical("nodes.parameters"))?;
                    parameters.set_reference(key, node, output_path.clone());
                },
            }
        }
        Ok(Cow::Owned(parameters))
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedParameterV1 {
    pub(crate) key: String,
    pub(crate) value: RecordedParameterValueV1,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum RecordedParameterValueV1 {
    Literal {
        value: Value,
    },
    Expression {
        expression: String,
    },
    Template {
        template: String,
    },
    Reference {
        node_key: String,
        output_path: ValuePath,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedConnectionV1 {
    pub(crate) from_node: String,
    pub(crate) from_port: String,
    pub(crate) to_node: String,
    pub(crate) to_port: Option<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedVariableV1 {
    pub(crate) name: String,
    pub(crate) value: Value,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordedErrorStrategyV1 {
    FailFast,
    ContinueOnError,
    IgnoreErrors,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedCheckpointingV1 {
    pub(crate) enabled: bool,
    pub(crate) interval: Option<RecordedDurationV1>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedWorkflowConfigV1 {
    pub(crate) timeout: Option<RecordedDurationV1>,
    pub(crate) max_parallel_nodes: u64,
    pub(crate) checkpointing: RecordedCheckpointingV1,
    pub(crate) retry_policy: Option<RecordedRetryV1>,
    pub(crate) error_strategy: RecordedErrorStrategyV1,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedTriggerV1 {
    pub(crate) id: String,
    pub(crate) plugin_key: String,
    pub(crate) action_key: String,
    pub(crate) action_version: RecordedSemverV1,
    pub(crate) configuration: Value,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedConverterV1 {
    pub(crate) key: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedGraphContentV1 {
    pub(crate) plugins: Box<[RecordedPluginV1]>,
    pub(crate) nodes: Box<[RecordedNodeV1]>,
    pub(crate) connections: Box<[RecordedConnectionV1]>,
    pub(crate) actions: Box<[RecordedActionV1]>,
    pub(crate) resources: Box<[RecordedResourceV1]>,
    pub(crate) credentials: Box<[RecordedCredentialV1]>,
    pub(crate) triggers: Box<[RecordedTriggerV1]>,
    pub(crate) variables: Box<[RecordedVariableV1]>,
    pub(crate) workflow_config: RecordedWorkflowConfigV1,
    pub(crate) converters: Box<[RecordedConverterV1]>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "id",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum RecordedBindingSiteV1 {
    Node(String),
    Trigger(String),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum RecordedBindingContractV1 {
    Resource {
        key: String,
        version: RecordedSemverV1,
    },
    Credential {
        key: String,
        version: RecordedSemverV1,
        required_capability_bits: u8,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordedBindingSelectorProvenanceV1 {
    DefaultName,
    CredentialIdOverride,
    ResourceIdOverride,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedBindingV1 {
    pub(crate) site: RecordedBindingSiteV1,
    pub(crate) slot_key: String,
    pub(crate) selector: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) selector_provenance: Option<RecordedBindingSelectorProvenanceV1>,
    pub(crate) contract: RecordedBindingContractV1,
    pub(crate) required: bool,
    pub(crate) lazy: bool,
}

/// The version header of a persisted executable plan, decoded ahead of its
/// body.
///
/// Each compiler epoch freezes its own closed record grammar: a later epoch
/// may add variants an earlier reader cannot decode. Decode this header from
/// the stored bytes and [`check`](Self::check) it before decoding a
/// [`RecordedExecutablePlanRevisionV1`], so a record from an epoch this
/// reader does not know is refused as
/// [`UnsupportedFormat`](ExecutablePlanIntegrityError::UnsupportedFormat)
/// instead of failing partway through its body. Every other field is
/// skipped unread.
#[derive(Debug, Clone, Copy, Deserialize)]
#[expect(
    clippy::struct_field_names,
    reason = "field names are the persisted record's wire keys"
)]
pub struct RecordedPlanEpochV1 {
    record_version: u16,
    compiler_version: u16,
    canonical_hash_version: u16,
}

impl RecordedPlanEpochV1 {
    /// Refuses a record this reader cannot decode as a current plan.
    ///
    /// # Errors
    ///
    /// [`UnsupportedFormat`](ExecutablePlanIntegrityError::UnsupportedFormat)
    /// for an unknown record version or compiler epoch, and
    /// [`UnsupportedSchemaPolicy`](ExecutablePlanIntegrityError::UnsupportedSchemaPolicy)
    /// for a known epoch older than the property schema policy.
    pub fn check(&self) -> Result<(), ExecutablePlanIntegrityError> {
        checked_epoch(
            self.record_version,
            self.compiler_version,
            self.canonical_hash_version,
        )
        .map(|_| ())
    }
}

/// The epoch of a record whose body this reader decodes as a current plan.
fn checked_epoch(
    record_version: u16,
    compiler_version: u16,
    canonical_hash_version: u16,
) -> Result<PlanEpoch, ExecutablePlanIntegrityError> {
    if record_version != RECORD_VERSION_V1 {
        return Err(ExecutablePlanIntegrityError::UnsupportedFormat);
    }
    let Some(epoch) = PlanEpoch::from_record(compiler_version, canonical_hash_version) else {
        return Err(ExecutablePlanIntegrityError::UnsupportedFormat);
    };
    if !epoch.supports_property_policy() {
        return Err(ExecutablePlanIntegrityError::UnsupportedSchemaPolicy);
    }
    Ok(epoch)
}

/// Version-one persisted projection of an immutable executable plan.
///
/// Fields are private so deserialization never creates an integrity-checked plan. Use
/// [`ExecutablePlanRevision::try_from_recorded_v1`] to validate structure and
/// the claimed content identity.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedExecutablePlanRevisionV1 {
    pub(crate) record_version: u16,
    pub(crate) compiler_version: u16,
    pub(crate) canonical_hash_version: u16,
    pub(crate) profile: RecordedPlanProfileV1,
    pub(crate) claimed_id: ExecutablePlanRevisionId,
    pub(crate) workflow_version_id: WorkflowVersionId,
    pub(crate) plugin_set_id: PluginSetId,
    pub(crate) worker_flavor_revision_id: WorkerFlavorRevisionId,
    pub(crate) manifest: RecordedPlanManifestV1,
    pub(crate) content: RecordedGraphContentV1,
    pub(crate) bindings: Box<[RecordedBindingV1]>,
}

impl fmt::Debug for RecordedExecutablePlanRevisionV1 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RecordedExecutablePlanRevisionV1")
            .field("claimed_id", &self.claimed_id)
            .field("workflow_version_id", &self.workflow_version_id)
            .field("plugin_set_id", &self.plugin_set_id)
            .field("worker_flavor_revision_id", &self.worker_flavor_revision_id)
            .field("binding_count", &self.bindings.len())
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
struct CanonicalExecutablePlanV1<'a> {
    record_version: u16,
    compiler_version: u16,
    canonical_hash_version: u16,
    profile: RecordedPlanProfileV1,
    workflow_version_id: WorkflowVersionId,
    plugin_set_id: PluginSetId,
    worker_flavor_revision_id: WorkerFlavorRevisionId,
    manifest: &'a RecordedPlanManifestV1,
    content: &'a RecordedGraphContentV1,
    bindings: &'a [RecordedBindingV1],
}

impl RecordedExecutablePlanRevisionV1 {
    pub(crate) fn recomputed_id(
        &self,
    ) -> Result<ExecutablePlanRevisionId, ExecutablePlanIntegrityError> {
        let canonical_input = CanonicalExecutablePlanV1 {
            record_version: self.record_version,
            compiler_version: self.compiler_version,
            canonical_hash_version: self.canonical_hash_version,
            profile: self.profile,
            workflow_version_id: self.workflow_version_id,
            plugin_set_id: self.plugin_set_id,
            worker_flavor_revision_id: self.worker_flavor_revision_id,
            manifest: &self.manifest,
            content: &self.content,
            bindings: &self.bindings,
        };
        let value = serde_json::to_value(canonical_input)
            .map_err(|_| ExecutablePlanIntegrityError::CanonicalEncoding)?;
        // Persisted plan domains use JSON-v1 bytes, never the authored-tree codec.
        let canonical = canonical_json_v1(&value)
            .map_err(|_| ExecutablePlanIntegrityError::CanonicalEncoding)?;

        let mut hasher = Sha256::new();
        let domain = match self.canonical_hash_version {
            CANONICAL_HASH_VERSION_V1 => EXECUTABLE_PLAN_GRAPH_V1_DOMAIN,
            CANONICAL_HASH_VERSION_V2 => EXECUTABLE_PLAN_GRAPH_V2_DOMAIN,
            CANONICAL_HASH_VERSION_V3 => EXECUTABLE_PLAN_GRAPH_V3_DOMAIN,
            _ => return Err(ExecutablePlanIntegrityError::UnsupportedFormat),
        };
        hash_field(&mut hasher, 1, domain);
        hash_field(&mut hasher, 2, &canonical);
        let digest: [u8; 32] = hasher.finalize().into();
        Ok(ExecutablePlanRevisionId::from_bytes(digest))
    }
}

fn hash_field(hasher: &mut Sha256, tag: u8, value: &[u8]) {
    hasher.update([tag]);
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value);
}

/// Integrity failures while loading a recorded executable plan.
#[derive(Debug, thiserror::Error, nebula_error::Classify)]
#[non_exhaustive]
pub enum ExecutablePlanIntegrityError {
    /// An intrinsic runtime schema cannot be built for integrity checking.
    #[classify(
        category = "validation",
        code = "PLUGIN_PLAN_INTEGRITY:INVALID_METADATA"
    )]
    #[error("executable-plan metadata schema is invalid")]
    Metadata(#[from] nebula_metadata::MetadataBuildError),
    /// The record or compiler format is not supported by Graph-v1.
    #[classify(
        category = "validation",
        code = "PLUGIN_PLAN_INTEGRITY:UNSUPPORTED_FORMAT"
    )]
    #[error("unsupported executable-plan record format")]
    UnsupportedFormat,

    /// Historical schema semantics cannot grant current plan authority.
    #[classify(
        category = "validation",
        code = "PLUGIN_PLAN_INTEGRITY:UNSUPPORTED_SCHEMA_POLICY"
    )]
    #[error("executable plan carries an unsupported schema policy")]
    UnsupportedSchemaPolicy,

    /// A canonical section is empty, unsorted, duplicated, or otherwise malformed.
    #[classify(category = "validation", code = "PLUGIN_PLAN_INTEGRITY:NON_CANONICAL")]
    #[error("executable-plan record is not canonical in section '{section}'")]
    NonCanonical {
        /// Stable section path, never a payload value.
        section: &'static str,
    },

    /// Graph-v1 records cannot contain converters.
    #[classify(
        category = "validation",
        code = "PLUGIN_PLAN_INTEGRITY:CONVERTERS_UNSUPPORTED"
    )]
    #[error("Graph-v1 executable plans require an empty converter set")]
    ConvertersUnsupported,

    /// A recorded credential capability bit is not known to this format.
    #[classify(
        category = "validation",
        code = "PLUGIN_PLAN_INTEGRITY:UNKNOWN_CAPABILITY"
    )]
    #[error("executable-plan record contains unknown credential capability bits")]
    UnknownCredentialCapability,

    /// Canonical JSON encoding failed.
    #[classify(
        category = "validation",
        code = "PLUGIN_PLAN_INTEGRITY:CANONICAL_ENCODING"
    )]
    #[error("executable-plan record contains a value that cannot be canonically encoded")]
    CanonicalEncoding,

    /// The claimed revision identity differs from canonical record content.
    #[classify(
        category = "validation",
        code = "PLUGIN_PLAN_INTEGRITY:REVISION_ID_MISMATCH"
    )]
    #[error("executable-plan revision identity does not match its canonical content")]
    RevisionIdMismatch {
        /// Identity claimed by the record.
        claimed: ExecutablePlanRevisionId,
        /// Identity recomputed from canonical content.
        computed: ExecutablePlanRevisionId,
    },
}

impl nebula_error::ActivationDiagnostics for ExecutablePlanIntegrityError {
    fn activation_diagnostics(&self) -> Vec<ActivationDiagnostic> {
        let (code, path, expected, actual, remediation) = match self {
            Self::Metadata(_) => (
                "PLUGIN_PLAN_INTEGRITY:INVALID_METADATA",
                "/plan/schema".to_owned(),
                "a valid intrinsic runtime schema".to_owned(),
                "<invalid-schema>".to_owned(),
                "repair the intrinsic runtime schema before loading the plan",
            ),
            Self::UnsupportedFormat => (
                "PLUGIN_PLAN_INTEGRITY:UNSUPPORTED_FORMAT",
                "/plan/record_format".to_owned(),
                "graph_v1_json".to_owned(),
                "<unsupported-format>".to_owned(),
                "recompile the workflow with a runtime that writes Graph-v1 plans",
            ),
            Self::UnsupportedSchemaPolicy => (
                "PLUGIN_PLAN_INTEGRITY:UNSUPPORTED_SCHEMA_POLICY",
                "/plan/schema_policy".to_owned(),
                "current property validation semantics".to_owned(),
                "<historical-policy>".to_owned(),
                "recompile and admit the workflow against current component definitions",
            ),
            // The section is a stable path, never a payload value: a
            // non-canonical section can hold parameter defaults.
            Self::NonCanonical { section } => (
                "PLUGIN_PLAN_INTEGRITY:NON_CANONICAL",
                format!("/plan/{section}"),
                "a canonically ordered, duplicate-free section".to_owned(),
                "a section that is empty, unsorted, or duplicated".to_owned(),
                "recompile the workflow: the record was not produced by a canonical compiler",
            ),
            Self::ConvertersUnsupported => (
                "PLUGIN_PLAN_INTEGRITY:CONVERTERS_UNSUPPORTED",
                "/plan/converters".to_owned(),
                "an empty converter set".to_owned(),
                "a non-empty converter set".to_owned(),
                "recompile the workflow: Graph-v1 plans cannot carry converters",
            ),
            Self::UnknownCredentialCapability => (
                "PLUGIN_PLAN_INTEGRITY:UNKNOWN_CAPABILITY",
                "/plan/bindings/required_capability_bits".to_owned(),
                "capability bits this runtime defines".to_owned(),
                "<unknown-capability-bits>".to_owned(),
                "run a worker whose credential contract defines every recorded capability",
            ),
            Self::CanonicalEncoding => (
                "PLUGIN_PLAN_INTEGRITY:CANONICAL_ENCODING",
                "/plan".to_owned(),
                "a canonically encodable record".to_owned(),
                "<uncanonicalizable-value>".to_owned(),
                "recompile the workflow: a recorded value cannot be canonically encoded",
            ),
            // Both identities are content digests, so reporting them leaks
            // nothing about the plan they address.
            Self::RevisionIdMismatch { claimed, computed } => (
                "PLUGIN_PLAN_INTEGRITY:REVISION_ID_MISMATCH",
                "/plan/id".to_owned(),
                computed.to_string(),
                claimed.to_string(),
                "discard the record: its claimed identity does not match its own content",
            ),
        };

        vec![
            ActivationDiagnostic::new(code, &path, expected, actual, remediation).unwrap_or_else(
                || {
                    ActivationDiagnostic::new(
                        code,
                        "/plan",
                        "<contract>",
                        "<unavailable>",
                        "recompile the workflow against a canonical compiler",
                    )
                    .unwrap_or_else(|| {
                        unreachable!("the fallback diagnostic uses non-empty constants")
                    })
                },
            ),
        ]
    }
}

impl nebula_error::ActivationDiagnostics for PlanCompilationError {
    fn activation_diagnostics(&self) -> Vec<ActivationDiagnostic> {
        // Already canonical: `new` sorts and dedups on construction.
        self.diagnostics.to_vec()
    }
}

/// Integrity-checked, immutable, authority-free executable plan revision.
#[derive(Clone)]
pub struct ExecutablePlanRevision {
    record: RecordedExecutablePlanRevisionV1,
    bindings: Box<[PlanBindingRequirement]>,
}

/// Effect declaration lookup in an exact plan without conflating old data and bad keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanActionEffectContract {
    /// The plan records the complete checked declaration.
    Declared(nebula_action::effect::ActionEffectContract),
    /// The action exists in a readable legacy plan without an effect declaration.
    LegacyUndeclared,
    /// The requested action key is absent from the exact plan.
    UnknownAction,
}

impl ExecutablePlanRevision {
    /// Project recorded node execution semantics without a registry or compiler lookup.
    ///
    /// # Errors
    ///
    /// Returns [`crate::ExecutionGraphProjectionError`] if a recorded value cannot
    /// be represented on this runtime platform or an action or trigger requests an
    /// unsupported checkpoint policy. This grants no tenant authority.
    #[tracing::instrument(skip_all, fields(plan_revision_id = %self.id()), err)]
    pub fn execution_graph(
        &self,
    ) -> Result<crate::ExecutableGraph, crate::ExecutionGraphProjectionError> {
        crate::ExecutableGraph::project(self)
    }

    /// Validate a recorded Graph-v1 plan and create an immutable structural view.
    ///
    /// This check proves record canonicality and content identity only. It does
    /// not authenticate artifacts, authorize a tenant, retain the revision, or
    /// admit an execution.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutablePlanIntegrityError`] when format versions,
    /// collection canonicality, binding structure, canonical values, or the
    /// claimed revision identity are invalid.
    #[tracing::instrument(skip_all, fields(compiler_version = record.compiler_version, canonical_hash_version = record.canonical_hash_version), err)]
    pub fn try_from_recorded_v1(
        record: RecordedExecutablePlanRevisionV1,
    ) -> Result<Self, ExecutablePlanIntegrityError> {
        validate_record(&record)?;
        let computed = record.recomputed_id()?;
        if record.claimed_id != computed {
            return Err(ExecutablePlanIntegrityError::RevisionIdMismatch {
                claimed: record.claimed_id,
                computed,
            });
        }

        let bindings = record
            .bindings
            .iter()
            .map(PlanBindingRequirement::try_from)
            .collect::<Result<Vec<_>, _>>()?
            .into_boxed_slice();
        Ok(Self { record, bindings })
    }

    /// Canonical content identity of this plan revision.
    #[must_use]
    pub const fn id(&self) -> ExecutablePlanRevisionId {
        self.record.claimed_id
    }

    /// Workflow identity recorded by compilation into this exact plan.
    #[must_use]
    pub const fn workflow_id(&self) -> WorkflowId {
        self.record.manifest.workflow_id
    }

    /// Exact workflow revision compiled into this plan.
    #[must_use]
    pub const fn workflow_version_id(&self) -> WorkflowVersionId {
        self.record.workflow_version_id
    }

    /// Exact logical plugin set used by compilation.
    #[must_use]
    pub const fn plugin_set_id(&self) -> PluginSetId {
        self.record.plugin_set_id
    }

    /// Exact frozen worker flavor required to execute this plan.
    #[must_use]
    pub const fn worker_flavor_revision_id(&self) -> WorkerFlavorRevisionId {
        self.record.worker_flavor_revision_id
    }

    /// Canonically ordered abstract binding requirements.
    #[must_use]
    pub fn bindings(&self) -> &[PlanBindingRequirement] {
        &self.bindings
    }

    /// Read the checked static effect declaration for an exact action key.
    ///
    /// # Errors
    /// Returns a bounded integrity error if a recorded declaration is unsupported.
    pub fn action_effect_contract(
        &self,
        action_key: &ActionKey,
    ) -> Result<PlanActionEffectContract, ExecutablePlanIntegrityError> {
        let Some(action) = self
            .record
            .content
            .actions
            .iter()
            .find(|action| action.key == action_key.as_str())
        else {
            return Ok(PlanActionEffectContract::UnknownAction);
        };
        let Some(effect) = action.effect_contract.as_ref() else {
            return Ok(PlanActionEffectContract::LegacyUndeclared);
        };
        effect
            .checked_contract()
            .map(PlanActionEffectContract::Declared)
            .map_err(|_| noncanonical("actions.effects"))
    }

    pub(crate) const fn recorded(&self) -> &RecordedExecutablePlanRevisionV1 {
        &self.record
    }
}

impl fmt::Debug for ExecutablePlanRevision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExecutablePlanRevision")
            .field("id", &self.id())
            .field("workflow_version_id", &self.workflow_version_id())
            .field("plugin_set_id", &self.plugin_set_id())
            .field(
                "worker_flavor_revision_id",
                &self.worker_flavor_revision_id(),
            )
            .field("binding_count", &self.bindings.len())
            .finish_non_exhaustive()
    }
}

impl TryFrom<RecordedExecutablePlanRevisionV1> for ExecutablePlanRevision {
    type Error = ExecutablePlanIntegrityError;

    fn try_from(record: RecordedExecutablePlanRevisionV1) -> Result<Self, Self::Error> {
        Self::try_from_recorded_v1(record)
    }
}

impl From<&ExecutablePlanRevision> for RecordedExecutablePlanRevisionV1 {
    fn from(plan: &ExecutablePlanRevision) -> Self {
        plan.record.clone()
    }
}

impl TryFrom<&RecordedBindingV1> for PlanBindingRequirement {
    type Error = ExecutablePlanIntegrityError;

    fn try_from(binding: &RecordedBindingV1) -> Result<Self, Self::Error> {
        let site = match &binding.site {
            RecordedBindingSiteV1::Node(node) => {
                PlanBindingSite::Node(node.parse().map_err(|_| {
                    ExecutablePlanIntegrityError::NonCanonical {
                        section: "bindings",
                    }
                })?)
            },
            RecordedBindingSiteV1::Trigger(trigger) => {
                PlanBindingSite::Trigger(trigger.parse().map_err(|_| {
                    ExecutablePlanIntegrityError::NonCanonical {
                        section: "bindings",
                    }
                })?)
            },
        };
        let contract = match &binding.contract {
            RecordedBindingContractV1::Resource { key, version } => PlanBindingContract::Resource {
                key: key
                    .parse()
                    .map_err(|_| ExecutablePlanIntegrityError::NonCanonical {
                        section: "bindings",
                    })?,
                version: version.try_into()?,
            },
            RecordedBindingContractV1::Credential {
                key,
                version,
                required_capability_bits,
            } => PlanBindingContract::Credential {
                key: key
                    .parse()
                    .map_err(|_| ExecutablePlanIntegrityError::NonCanonical {
                        section: "bindings",
                    })?,
                version: version.try_into()?,
                required_capabilities: Capabilities::from_bits(*required_capability_bits)
                    .ok_or(ExecutablePlanIntegrityError::UnknownCredentialCapability)?,
            },
        };
        Ok(Self {
            site,
            slot_key: binding.slot_key.clone(),
            selector: binding.selector.clone(),
            selector_provenance: match binding.selector_provenance {
                None => PlanBindingSelectorProvenance::Legacy,
                Some(RecordedBindingSelectorProvenanceV1::DefaultName) => {
                    PlanBindingSelectorProvenance::DefaultName
                },
                Some(RecordedBindingSelectorProvenanceV1::CredentialIdOverride) => {
                    PlanBindingSelectorProvenance::CredentialIdOverride
                },
                Some(RecordedBindingSelectorProvenanceV1::ResourceIdOverride) => {
                    PlanBindingSelectorProvenance::ResourceIdOverride
                },
            },
            contract,
            required: binding.required,
            lazy: binding.lazy,
        })
    }
}

impl TryFrom<&RecordedSemverV1> for Version {
    type Error = ExecutablePlanIntegrityError;

    fn try_from(version: &RecordedSemverV1) -> Result<Self, Self::Error> {
        let pre = Prerelease::new(&version.pre).map_err(|_| {
            ExecutablePlanIntegrityError::NonCanonical {
                section: "bindings",
            }
        })?;
        let build = BuildMetadata::new(&version.build).map_err(|_| {
            ExecutablePlanIntegrityError::NonCanonical {
                section: "bindings",
            }
        })?;
        Ok(Self {
            major: version.major,
            minor: version.minor,
            patch: version.patch,
            pre,
            build,
        })
    }
}

fn validate_record(
    record: &RecordedExecutablePlanRevisionV1,
) -> Result<(), ExecutablePlanIntegrityError> {
    if record.profile != RecordedPlanProfileV1::GraphV1 {
        return Err(ExecutablePlanIntegrityError::UnsupportedFormat);
    }
    let epoch = checked_epoch(
        record.record_version,
        record.compiler_version,
        record.canonical_hash_version,
    )?;
    for action in &record.content.actions {
        if action.kind == RecordedActionKindV1::Agent {
            if !epoch.records_agent_kind() {
                return Err(noncanonical("actions.kind"));
            }
            // The runtime refuses a capability-gated agent, so no compiler
            // records one.
            if action.isolation != RecordedIsolationV1::None {
                return Err(noncanonical("actions.isolation"));
            }
        }
        match (&action.effect_contract, epoch.records_effect_contract()) {
            (None, false) => {},
            (Some(contract), true) => {
                let declared = contract
                    .checked_contract()
                    .map_err(|_| noncanonical("actions.effects"))?;
                match declared {
                    nebula_action::effect::ActionEffectContract::Remote(_)
                        if action.kind != RecordedActionKindV1::Stateless =>
                    {
                        return Err(noncanonical("actions.effects"));
                    },
                    nebula_action::effect::ActionEffectContract::Journaled(_)
                        if !epoch.records_journaled_effects() =>
                    {
                        return Err(noncanonical("actions.effects"));
                    },
                    _ => {},
                }
            },
            _ => return Err(noncanonical("actions.effects")),
        }
    }

    validate_manifest(&record.manifest, epoch)?;
    if !record.content.converters.is_empty() {
        return Err(ExecutablePlanIntegrityError::ConvertersUnsupported);
    }
    validate_workflow_config(&record.content.workflow_config)?;

    let plugins = validate_plugins(&record.content.plugins)?;
    let actions = validate_actions(&record.content.actions, &plugins, epoch)?;
    let resources = validate_resources(&record.content.resources, &plugins, epoch)?;
    let credentials = validate_credentials(&record.content.credentials, &plugins, epoch)?;
    let nodes = validate_nodes(&record.content.nodes, &actions, epoch)?;
    let triggers = validate_triggers(&record.content.triggers, &actions, epoch)?;
    validate_variables(&record.content.variables)?;
    validate_connections(&record.content.connections, &nodes, &actions, epoch)?;
    validate_component_closure(
        &plugins,
        &actions,
        &resources,
        &credentials,
        &nodes,
        &triggers,
    )?;
    validate_bindings(
        &record.bindings,
        &nodes,
        &triggers,
        &actions,
        &resources,
        &credentials,
        epoch,
    )?;
    Ok(())
}

fn noncanonical(section: &'static str) -> ExecutablePlanIntegrityError {
    ExecutablePlanIntegrityError::NonCanonical { section }
}

fn validate_manifest(
    manifest: &RecordedPlanManifestV1,
    epoch: PlanEpoch,
) -> Result<(), ExecutablePlanIntegrityError> {
    if manifest.workflow_definition_schema_version != epoch.workflow_definition_schema_version() {
        return Err(noncanonical("manifest.workflow_definition_schema_version"));
    }
    if let Some(pre) = manifest.workflow_semantic_version.pre.as_deref()
        && (pre.is_empty() || Prerelease::new(pre).is_err())
    {
        return Err(noncanonical("manifest.workflow_semantic_version"));
    }
    if let Some(build) = manifest.workflow_semantic_version.build.as_deref()
        && (build.is_empty() || BuildMetadata::new(build).is_err())
    {
        return Err(noncanonical("manifest.workflow_semantic_version"));
    }
    Ok(())
}

fn validate_semver(
    version: &RecordedSemverV1,
    section: &'static str,
) -> Result<(), ExecutablePlanIntegrityError> {
    if Prerelease::new(&version.pre).is_err() || BuildMetadata::new(&version.build).is_err() {
        return Err(noncanonical(section));
    }
    Ok(())
}

fn validate_plugin_semver(
    version: &RecordedSemverV1,
    section: &'static str,
) -> Result<(), ExecutablePlanIntegrityError> {
    validate_semver(version, section)?;
    if !version.build.is_empty() {
        return Err(noncanonical(section));
    }
    Ok(())
}

fn validate_duration(
    duration: &RecordedDurationV1,
    section: &'static str,
) -> Result<(), ExecutablePlanIntegrityError> {
    if duration.nanoseconds >= 1_000_000_000 {
        return Err(noncanonical(section));
    }
    Ok(())
}

fn validate_retry(
    retry: &RecordedRetryV1,
    section: &'static str,
) -> Result<(), ExecutablePlanIntegrityError> {
    let multiplier = f64::from_bits(retry.backoff_multiplier_bits);
    if retry.max_attempts == 0
        || retry.max_delay_ms < retry.initial_delay_ms
        || !multiplier.is_finite()
        || multiplier <= 0.0
        || (retry.initial_delay_ms == 0 && retry.max_attempts > 1)
    {
        return Err(noncanonical(section));
    }
    Ok(())
}

fn validate_workflow_config(
    config: &RecordedWorkflowConfigV1,
) -> Result<(), ExecutablePlanIntegrityError> {
    if config.max_parallel_nodes == 0 {
        return Err(noncanonical("workflow_config.max_parallel_nodes"));
    }
    if let Some(timeout) = &config.timeout {
        validate_duration(timeout, "workflow_config.timeout")?;
    }
    if let Some(interval) = &config.checkpointing.interval {
        validate_duration(interval, "workflow_config.checkpointing.interval")?;
    }
    if let Some(retry) = &config.retry_policy {
        validate_retry(retry, "workflow_config.retry_policy")?;
    }
    Ok(())
}

fn validate_plugins(
    plugins: &[RecordedPluginV1],
) -> Result<HashMap<&str, &RecordedPluginV1>, ExecutablePlanIntegrityError> {
    if plugins.is_empty() || plugins.windows(2).any(|pair| pair[0].key >= pair[1].key) {
        return Err(noncanonical("plugins"));
    }
    let mut by_key = HashMap::with_capacity(plugins.len());
    for plugin in plugins {
        if plugin.key.parse::<PluginKey>().is_err() {
            return Err(noncanonical("plugins.key"));
        }
        validate_plugin_semver(&plugin.version, "plugins.version")?;
        by_key.insert(plugin.key.as_str(), plugin);
    }
    Ok(by_key)
}

fn validate_schema(
    schema: &RecordedSchemaV1,
    section: &'static str,
    epoch: PlanEpoch,
) -> Result<(), ExecutablePlanIntegrityError> {
    if schema.schema.policy_version() != PROPERTY_POLICY_VERSION_V2 {
        return Err(ExecutablePlanIntegrityError::UnsupportedSchemaPolicy);
    }
    schema
        .schema
        .ensure_current_semantics()
        .map_err(|_| noncanonical(section))?;
    if schema.schema_wire_version != RecordedSchemaV1::version_for(&schema.schema)
        || !epoch.supports_property_policy()
        || (schema.schema.scalar_schema().is_some() && !epoch.supports_scalar_schema())
    {
        return Err(noncanonical(section));
    }
    for field in schema.schema.properties() {
        validate_schema_field(field, section)?;
    }
    Ok(())
}

fn validate_schema_field(
    field: &Property,
    section: &'static str,
) -> Result<(), ExecutablePlanIntegrityError> {
    if matches!(field, Property::Unknown(_)) {
        return Err(noncanonical(section));
    }
    if field_contains_secret(field) && field.default().is_some() {
        return Err(noncanonical(section));
    }
    match field {
        Property::Object(object) => {
            for child in &object.fields {
                validate_schema_field(child, section)?;
            }
        },
        Property::List(list) => {
            if let Some(item) = list.item.as_deref() {
                validate_schema_field(item, section)?;
            }
        },
        Property::Mode(mode) => {
            for variant in &mode.variants {
                validate_schema_field(&variant.field, section)?;
            }
        },
        _ => {},
    }
    Ok(())
}

fn field_contains_secret(field: &Property) -> bool {
    match field {
        Property::Secret(_) => true,
        Property::Object(object) => object.fields.iter().any(field_contains_secret),
        Property::List(list) => list.item.as_deref().is_some_and(field_contains_secret),
        Property::Mode(mode) => mode
            .variants
            .iter()
            .any(|variant| field_contains_secret(&variant.field)),
        _ => false,
    }
}

fn validate_dependencies(
    dependencies: &RecordedDependenciesV1,
    section: &'static str,
) -> Result<(), ExecutablePlanIntegrityError> {
    if dependencies
        .credentials
        .windows(2)
        .any(|pair| pair[0].key >= pair[1].key)
        || dependencies
            .credentials
            .iter()
            .any(|dependency| dependency.key.parse::<CredentialKey>().is_err())
        || dependencies
            .resources
            .windows(2)
            .any(|pair| pair[0].key >= pair[1].key)
        || dependencies
            .resources
            .iter()
            .any(|dependency| dependency.key.parse::<ResourceKey>().is_err())
    {
        return Err(noncanonical(section));
    }
    if dependencies.slots.windows(2).any(|pair| {
        slot_sort_key(&pair[0]) >= slot_sort_key(&pair[1])
            || slot_name(&pair[0]) == slot_name(&pair[1])
    }) {
        return Err(noncanonical(section));
    }
    for slot in &dependencies.slots {
        let (slot_key, default_selector, contract_key) = match slot {
            RecordedSlotV1::Resource {
                slot_key,
                default_selector,
                contract_key,
                ..
            } => {
                if contract_key.parse::<ResourceKey>().is_err() {
                    return Err(noncanonical(section));
                }
                (slot_key, default_selector, contract_key)
            },
            RecordedSlotV1::Credential {
                slot_key,
                default_selector,
                contract_key,
                ..
            } => {
                if contract_key.parse::<CredentialKey>().is_err() {
                    return Err(noncanonical(section));
                }
                (slot_key, default_selector, contract_key)
            },
        };
        if FieldKey::new(slot_key).is_err()
            || default_selector.trim().is_empty()
            || default_selector.trim() != default_selector
            || contract_key.trim().is_empty()
        {
            return Err(noncanonical(section));
        }
    }
    Ok(())
}

fn slot_sort_key(slot: &RecordedSlotV1) -> (&str, u8) {
    match slot {
        RecordedSlotV1::Resource { slot_key, .. } => (slot_key, 0),
        RecordedSlotV1::Credential { slot_key, .. } => (slot_key, 1),
    }
}

fn slot_name(slot: &RecordedSlotV1) -> &str {
    match slot {
        RecordedSlotV1::Resource { slot_key, .. } | RecordedSlotV1::Credential { slot_key, .. } => {
            slot_key
        },
    }
}

fn validate_ports(action: &RecordedActionV1) -> Result<(), ExecutablePlanIntegrityError> {
    if action.inputs.is_empty()
        || action.outputs.is_empty()
        || action
            .inputs
            .windows(2)
            .any(|pair| input_port_key(&pair[0]) >= input_port_key(&pair[1]))
        || action
            .outputs
            .windows(2)
            .any(|pair| output_port_key(&pair[0]) >= output_port_key(&pair[1]))
    {
        return Err(noncanonical("actions.ports"));
    }
    for input in &action.inputs {
        let key = input_port_key(input);
        if PortKey::try_from(key).is_err() {
            return Err(noncanonical("actions.inputs"));
        }
        if let RecordedInputPortV1::Support {
            allowed_node_types,
            allowed_tags,
            ..
        } = input
        {
            if let Some(values) = allowed_node_types.as_deref()
                && (values.is_empty()
                    || values.windows(2).any(|pair| pair[0] >= pair[1])
                    || values
                        .iter()
                        .any(|value| value.parse::<ActionKey>().is_err()))
            {
                return Err(noncanonical("actions.inputs"));
            }
            if let Some(values) = allowed_tags.as_deref()
                && (values.is_empty()
                    || values.windows(2).any(|pair| pair[0] >= pair[1])
                    || values
                        .iter()
                        .any(|value| value.is_empty() || value.trim() != value))
            {
                return Err(noncanonical("actions.inputs.allowed_tags"));
            }
        }
    }
    for output in &action.outputs {
        if PortKey::try_from(output_port_key(output)).is_err() {
            return Err(noncanonical("actions.outputs"));
        }
        if let RecordedOutputPortV1::Dynamic {
            source_field,
            label_field,
            ..
        } = output
            && (source_field.is_empty()
                || !is_canonical_reference_path(source_field)
                || label_field
                    .as_deref()
                    .is_some_and(|field| FieldKey::new(field).is_err()))
        {
            return Err(noncanonical("actions.outputs.dynamic"));
        }
    }
    Ok(())
}

fn input_port_key(port: &RecordedInputPortV1) -> &str {
    match port {
        RecordedInputPortV1::Flow { key } | RecordedInputPortV1::Support { key, .. } => key,
    }
}

fn output_port_key(port: &RecordedOutputPortV1) -> &str {
    match port {
        RecordedOutputPortV1::Flow { key, .. } | RecordedOutputPortV1::Dynamic { key, .. } => key,
    }
}

fn validate_actions<'a>(
    actions: &'a [RecordedActionV1],
    plugins: &HashMap<&str, &RecordedPluginV1>,
    epoch: PlanEpoch,
) -> Result<HashMap<&'a str, &'a RecordedActionV1>, ExecutablePlanIntegrityError> {
    if actions.is_empty() || actions.windows(2).any(|pair| pair[0].key >= pair[1].key) {
        return Err(noncanonical("actions"));
    }
    let mut by_key = HashMap::with_capacity(actions.len());
    for action in actions {
        if action.key.parse::<ActionKey>().is_err()
            || action.plugin_key.parse::<PluginKey>().is_err()
            || !action.key.starts_with(&format!("{}.", action.plugin_key))
            || !plugins.contains_key(action.plugin_key.as_str())
            || action.max_concurrent == Some(0)
        {
            return Err(noncanonical("actions.identity"));
        }
        validate_semver(&action.version, "actions.version")?;
        validate_schema(&action.input_schema, "actions.input_schema", epoch)?;
        validate_schema(&action.output_schema, "actions.output_schema", epoch)?;
        validate_dependencies(&action.dependencies, "actions.dependencies")?;
        validate_ports(action)?;
        by_key.insert(action.key.as_str(), action);
    }
    Ok(by_key)
}

fn validate_resources<'a>(
    resources: &'a [RecordedResourceV1],
    plugins: &HashMap<&str, &RecordedPluginV1>,
    epoch: PlanEpoch,
) -> Result<HashMap<&'a str, &'a RecordedResourceV1>, ExecutablePlanIntegrityError> {
    if resources.windows(2).any(|pair| pair[0].key >= pair[1].key) {
        return Err(noncanonical("resources"));
    }
    let mut by_key = HashMap::with_capacity(resources.len());
    for resource in resources {
        if resource.key.parse::<ResourceKey>().is_err()
            || resource.plugin_key.parse::<PluginKey>().is_err()
            || !resource
                .key
                .starts_with(&format!("{}.", resource.plugin_key))
            || !plugins.contains_key(resource.plugin_key.as_str())
        {
            return Err(noncanonical("resources.identity"));
        }
        validate_semver(&resource.version, "resources.version")?;
        validate_schema(
            &resource.configuration_schema,
            "resources.configuration_schema",
            epoch,
        )?;
        validate_dependencies(&resource.dependencies, "resources.dependencies")?;
        by_key.insert(resource.key.as_str(), resource);
    }
    Ok(by_key)
}

fn validate_credentials<'a>(
    credentials: &'a [RecordedCredentialV1],
    plugins: &HashMap<&str, &RecordedPluginV1>,
    epoch: PlanEpoch,
) -> Result<HashMap<&'a str, &'a RecordedCredentialV1>, ExecutablePlanIntegrityError> {
    if credentials
        .windows(2)
        .any(|pair| pair[0].key >= pair[1].key)
    {
        return Err(noncanonical("credentials"));
    }
    let mut by_key = HashMap::with_capacity(credentials.len());
    for credential in credentials {
        if credential.key.parse::<CredentialKey>().is_err()
            || credential.plugin_key.parse::<PluginKey>().is_err()
            // A built-in credential type belongs to no plugin's namespace.
            || !(credential
                .key
                .starts_with(&format!("{}.", credential.plugin_key))
                || nebula_credential::credentials::is_builtin_key(&credential.key))
            || !plugins.contains_key(credential.plugin_key.as_str())
        {
            return Err(noncanonical("credentials.identity"));
        }
        validate_semver(&credential.version, "credentials.version")?;
        validate_schema(
            &credential.properties_schema,
            "credentials.properties_schema",
            epoch,
        )?;
        if Capabilities::from_bits(credential.capability_bits).is_none() {
            return Err(ExecutablePlanIntegrityError::UnknownCredentialCapability);
        }
        by_key.insert(credential.key.as_str(), credential);
    }
    Ok(by_key)
}

fn is_canonical_reference_path(path: &str) -> bool {
    if path.is_empty() {
        return true;
    }
    if path.starts_with('$') {
        return false;
    }
    path.split('.').all(|segment| {
        !segment.is_empty()
            && (!segment.bytes().all(|byte| byte.is_ascii_digit())
                || segment == "0"
                || !segment.starts_with('0'))
    })
}

/// What is wrong with the parameters of a node or the settings of a trigger.
#[derive(Debug, Clone)]
pub(crate) struct ParameterFault {
    /// The part of a recorded plan that the fault makes invalid.
    pub(crate) section: &'static str,
    /// The place, the broken rule and a text for the author of the workflow.
    pub(crate) error: ValidationError,
}

impl ParameterFault {
    fn new(
        section: &'static str,
        place: ValuePath,
        code: &'static str,
        message: &'static str,
    ) -> Self {
        let error = ValidationError::builder(code)
            .at(place)
            .message(message)
            .build();
        Self { section, error }
    }

    fn undeclared(section: &'static str, place: ValuePath) -> Self {
        Self::new(
            section,
            place,
            "field.not_found",
            "the action has no such field",
        )
    }

    fn plain_secret(section: &'static str, place: ValuePath) -> Self {
        Self::new(
            section,
            place,
            "secret.plain_text",
            "a workflow does not store a secret; take it from a credential",
        )
    }

    pub(crate) fn repeated_answer(place: ValuePath) -> Self {
        Self::new(
            "nodes.parameters",
            place,
            "unique_by",
            "another item of the list has this name already",
        )
    }

    fn open_rules(section: &'static str) -> Self {
        Self::new(
            section,
            ValuePath::root(),
            "validation.incomplete",
            "a rule of the whole form cannot be checked before the workflow runs",
        )
    }

    /// Everything a schema refused.
    fn refused(section: &'static str, report: &ValidationReport) -> Vec<Self> {
        report
            .errors()
            .map(|error| Self {
                section,
                error: error.clone(),
            })
            .collect()
    }
}

/// The part of a recorded plan that the first fault makes invalid.
fn invalid_section(whole: &'static str, faults: &[ParameterFault]) -> ExecutablePlanIntegrityError {
    noncanonical(faults.first().map_or(whole, |fault| fault.section))
}

/// Prove the parameters of a node against the input of its action.
///
/// Expressions, templates and references stand for values that are not there
/// yet. Everything else is checked in full, and nothing is refused only because
/// of what will come.
#[tracing::instrument(level = "debug", skip_all, fields(compiler_version = epoch.compiler_version(), parameter_count = parameters.data().len(), source_count = parameters.sources().len(), root_rule_count = action.input_schema.schema.root_rules().len()))]
pub(crate) fn validate_node_parameters(
    parameters: &NodeParameters,
    action: &RecordedActionV1,
    epoch: PlanEpoch,
) -> Result<(), Vec<ParameterFault>> {
    const SECTION: &str = "nodes.parameters";
    let mut faults = Vec::new();
    for (key, value) in parameters.data() {
        let place = ValuePath::single(key);
        if FieldKey::new(key).is_err() {
            faults.push(ParameterFault::new(
                SECTION,
                place,
                "invalid_key",
                "a field cannot have this name",
            ));
        } else if let Err(error) = canonical_json_v1(value) {
            faults.push(ParameterFault {
                section: SECTION,
                error: error.at(place),
            });
        }
    }
    let mut later = Vec::new();
    for source in parameters.sources() {
        match source {
            ValueSource::Expression { path, text } if text.trim().is_empty() => {
                faults.push(ParameterFault::new(
                    SECTION,
                    path.clone(),
                    "expression.parse",
                    "the expression is empty",
                ));
            },
            ValueSource::Reference { path, .. } => later.push(path.clone()),
            // Nothing opens the component for the action, so the node would get
            // no more than its id.
            ValueSource::Use { path, .. } => faults.push(ParameterFault::new(
                SECTION,
                path.clone(),
                "use.unsupported",
                "a component cannot be chosen in the parameters; bind it to a slot of the node",
            )),
            _ => {},
        }
    }
    let values = parameters
        .authored(|_, _, _| Ok::<_, ValidationError>(Value::Null))
        .map_err(|error| {
            faults.push(ParameterFault {
                section: "nodes.parameters.schema",
                error,
            });
        })
        .ok()
        .filter(|_| faults.is_empty());
    let Some(values) = values else {
        return Err(faults);
    };

    let schema = &action.input_schema.schema;
    let has_root_rules = !schema.root_rules().is_empty();
    if schema.kind() == SchemaKind::Any {
        if !epoch.records_value_sources() {
            // These epochs left a program that does not compile to the run.
            return Ok(());
        }
    } else {
        check_declared_parameters(parameters, &values, &later, action, epoch)?;
    }
    if schema.scalar_schema().is_some() {
        return Ok(());
    }
    let pending = schema
        .validate_partial(values, &later)
        .map_err(|report| ParameterFault::refused("nodes.parameters.schema", &report))?;
    // Without parameters the input is a payload this check has never seen, so an
    // empty object proves nothing about it. The engine finishes a rule that reads a
    // supplied field, as it does the pending checks of the properties: it validates
    // the complete input and refuses it when a check stays open. A rule over the
    // whole object, such as `unique_by`, would fail there whatever the field holds.
    if has_root_rules
        && (parameters.is_empty()
            || pending
                .iter()
                .any(|check| check.path().is_root() && !waits_for_field(check)))
    {
        return Err(vec![ParameterFault::open_rules(
            "nodes.parameters.root_rules",
        )]);
    }
    Ok(())
}

/// What a recorded plan asks of typed parameters beyond a valid value.
fn check_declared_parameters(
    parameters: &NodeParameters,
    values: &AuthoredValue,
    later: &[ValuePath],
    action: &RecordedActionV1,
    epoch: PlanEpoch,
) -> Result<(), Vec<ParameterFault>> {
    let schema = &action.input_schema.schema;
    if !schema.root_rules().is_empty()
        && (!epoch.supports_static_root_rules() || schema.scalar_schema().is_some())
    {
        // A scalar passthrough has no concrete payload to prove at compilation.
        return Err(vec![ParameterFault::open_rules(
            "nodes.parameters.root_rules",
        )]);
    }
    if schema.scalar_schema().is_some() {
        // No parameters pass the predecessor/root payload through. Parameters
        // always produce an object and cannot author a scalar.
        return if parameters.is_empty() {
            Ok(())
        } else {
            Err(vec![ParameterFault::new(
                "nodes.parameters.schema",
                ValuePath::root(),
                "type_mismatch",
                "the action takes one value, not a set of fields",
            )])
        };
    }

    let mut faults = Vec::new();
    for (key, value) in parameters.data() {
        let place = ValuePath::single(key);
        match FieldKey::new(key)
            .ok()
            .and_then(|key| schema.find_property(&key))
        {
            None => faults.push(ParameterFault::undeclared("nodes.parameters.schema", place)),
            Some(field) => {
                let mut secrets = Vec::new();
                secret_literals(field, value, place, parameters, &mut secrets);
                faults.extend(
                    secrets.into_iter().map(|place| {
                        ParameterFault::plain_secret("nodes.parameters.secret", place)
                    }),
                );
            },
        }
    }
    for field in schema.properties() {
        let key = field.key().as_str();
        if matches!(field.required(), RequiredMode::Always) && !parameters.data().contains_key(key)
        {
            faults.push(ParameterFault::new(
                "nodes.parameters.required",
                ValuePath::single(key),
                "required",
                "field is required",
            ));
        }
        if field_context_depends_on_reference(field, later) {
            faults.push(ParameterFault::new(
                "nodes.parameters.conditional_reference",
                ValuePath::single(key),
                "rule.reads_reference",
                "another node's output decides whether the field is required, and it is not known before the workflow runs",
            ));
        }
    }
    if let Some(place) = schema.first_undeclared_path_outside_open_objects(values) {
        faults.push(ParameterFault::undeclared("nodes.parameters.schema", place));
    }
    if faults.is_empty() {
        Ok(())
    } else {
        Err(faults)
    }
}

fn field_context_depends_on_reference(field: &Property, referenced: &[ValuePath]) -> bool {
    let contextual_rules = match field.required() {
        RequiredMode::When(required) => Some(required),
        _ => None,
    };
    if contextual_rules
        .into_iter()
        .any(|rule| rule_depends_on_reference(rule, referenced))
    {
        return true;
    }

    match field {
        Property::Object(object) => object
            .fields
            .iter()
            .any(|child| field_context_depends_on_reference(child, referenced)),
        Property::List(list) => list
            .item
            .as_deref()
            .is_some_and(|item| field_context_depends_on_reference(item, referenced)),
        Property::Mode(mode) => mode
            .variants
            .iter()
            .any(|variant| field_context_depends_on_reference(variant.field.as_ref(), referenced)),
        Property::Unknown(_) => !referenced.is_empty(),
        _ => false,
    }
}

/// Whether a check waits for the value of a field that a rule reads.
fn waits_for_field(check: &PendingValidation) -> bool {
    matches!(
        check,
        PendingValidation::Rule {
            reason: DeferredReason::PredicateContext,
            ..
        }
    )
}

/// Whether a rule reads a referenced value, something in it, or a value around
/// it. A rule of a list row is read in every row.
fn rule_depends_on_reference(rule: &nebula_schema::Rule, referenced: &[ValuePath]) -> bool {
    !referenced.is_empty()
        && rule_paths(rule).iter().any(|read| {
            referenced.iter().any(|place| {
                read.segments()
                    .zip(place.segments())
                    .all(|(read, place)| read == place || read == ValuePath::SAME_ROW)
            })
        })
}

/// The place of each field a rule reads. The root may be any field.
fn rule_paths(rule: &nebula_schema::Rule) -> Vec<ValuePath> {
    let mut references = Vec::new();
    rule.field_references(&mut references);
    references
        .into_iter()
        .map(|reference| {
            let reference = reference.trim_prefix('#');
            match reference.strip_prefix("$root.") {
                Some(path) => ValuePath::from_segments(path.split('.')),
                None => ValuePath::from_pointer(reference).unwrap_or_else(|_| ValuePath::root()),
            }
        })
        .collect()
}

/// The secrets that the settings of an action write down.
///
/// Unlike a plan, a draft may still wait for its values, so an empty text and a
/// `null` are none.
pub(crate) fn draft_secrets(schema: &ValidSchema, settings: &Value) -> Vec<ParameterFault> {
    plain_secrets(schema, settings)
        .into_iter()
        .filter(|place| match settings.pointer(place.as_str()) {
            Some(Value::String(text)) => !text.is_empty(),
            value => !matches!(value, None | Some(Value::Null)),
        })
        .map(|place| ParameterFault::plain_secret("draft.secret", place))
        .collect()
}

/// The places in settings without sources where a secret stands as plain text.
fn plain_secrets(schema: &ValidSchema, settings: &Value) -> Vec<ValuePath> {
    let no_sources = NodeParameters::default();
    let mut found = Vec::new();
    for field in schema.properties() {
        for key in std::iter::once(field.key()).chain(field.read_aliases()) {
            if let Some(value) = settings.get(key.as_str()) {
                let place = ValuePath::single(key.as_str());
                secret_literals(field, value, place, &no_sources, &mut found);
            }
        }
    }
    found
}

/// The places in `value` where a secret stands as plain text. The place of a
/// source holds none.
fn secret_literals(
    field: &Property,
    value: &Value,
    place: ValuePath,
    parameters: &NodeParameters,
    found: &mut Vec<ValuePath>,
) {
    match (field, value) {
        (Property::Secret(_), _) => {
            if parameters.source(&place).is_none() {
                found.push(place);
            }
        },
        (Property::Object(object), Value::Object(values)) => {
            for child in &object.fields {
                // Raw records retain shadowed aliases, so every spelling must be checked.
                for key in std::iter::once(child.key()).chain(child.read_aliases()) {
                    if let Some(value) = values.get(key.as_str()) {
                        secret_literals(child, value, place.push(key.as_str()), parameters, found);
                    }
                }
            }
        },
        (Property::List(list), Value::Array(values)) => {
            if let Some(item) = list.item.as_deref() {
                for (index, value) in values.iter().enumerate() {
                    secret_literals(
                        item,
                        value,
                        place.push(index.to_string()),
                        parameters,
                        found,
                    );
                }
            }
        },
        (Property::Mode(mode), Value::Object(envelope)) => {
            let selected = match envelope.get("mode") {
                Some(selected) => selected.as_str(),
                None => mode.default_variant.as_deref(),
            };
            let variant = mode
                .variants
                .iter()
                .find(|variant| selected == Some(variant.key.as_str()));
            if let (Some(variant), Some(value)) = (variant, envelope.get("value")) {
                secret_literals(
                    &variant.field,
                    value,
                    place.push("value"),
                    parameters,
                    found,
                );
            }
        },
        _ => {},
    }
}

fn validate_nodes<'a>(
    nodes: &'a [RecordedNodeV1],
    actions: &HashMap<&str, &RecordedActionV1>,
    epoch: PlanEpoch,
) -> Result<HashMap<&'a str, &'a RecordedNodeV1>, ExecutablePlanIntegrityError> {
    if nodes.is_empty() || nodes.windows(2).any(|pair| pair[0].id >= pair[1].id) {
        return Err(noncanonical("nodes"));
    }
    let mut by_id = HashMap::with_capacity(nodes.len());
    for node in nodes {
        if node.id.parse::<NodeKey>().is_err()
            || node.plugin_key.parse::<PluginKey>().is_err()
            || node.action_key.parse::<ActionKey>().is_err()
            || !node.enabled
        {
            return Err(noncanonical("nodes.identity"));
        }
        validate_semver(&node.action_version, "nodes.action_version")?;
        let Some(action) = actions.get(node.action_key.as_str()) else {
            return Err(noncanonical("nodes.action"));
        };
        let plugin_matches = action.plugin_key == node.plugin_key;
        let version_matches = action.version == node.action_version;
        let contract_mismatch = !plugin_matches || !version_matches;
        if contract_mismatch || matches!(action.kind, RecordedActionKindV1::Trigger) {
            return Err(noncanonical("nodes.action"));
        }
        let grammar_matches = match &node.parameters {
            RecordedParametersV1::Tagged(recorded) => {
                !epoch.records_value_sources()
                    && recorded.windows(2).all(|pair| pair[0].key < pair[1].key)
            },
            RecordedParametersV1::Sourced(_) => epoch.records_value_sources(),
        };
        if !grammar_matches {
            return Err(noncanonical("nodes.parameters"));
        }
        validate_node_parameters(&*node.parameters.node_parameters()?, action, epoch)
            .map_err(|faults| invalid_section("nodes.parameters", &faults))?;
        if let Some(retry) = &node.retry_policy {
            validate_retry(retry, "nodes.retry_policy")?;
        }
        if let Some(timeout) = &node.timeout {
            validate_duration(timeout, "nodes.timeout")?;
        }
        if node
            .rate_limit
            .as_ref()
            .is_some_and(|limit| limit.max_requests == 0 || limit.window_seconds == 0)
        {
            return Err(noncanonical("nodes.rate_limit"));
        }
        by_id.insert(node.id.as_str(), node);
    }
    Ok(by_id)
}

fn validate_triggers<'a>(
    triggers: &'a [RecordedTriggerV1],
    actions: &HashMap<&str, &RecordedActionV1>,
    epoch: PlanEpoch,
) -> Result<HashMap<&'a str, &'a RecordedTriggerV1>, ExecutablePlanIntegrityError> {
    if triggers.windows(2).any(|pair| pair[0].id >= pair[1].id) {
        return Err(noncanonical("triggers"));
    }
    let mut by_id = HashMap::with_capacity(triggers.len());
    for trigger in triggers {
        if trigger.id.parse::<NodeKey>().is_err()
            || trigger.plugin_key.parse::<PluginKey>().is_err()
            || trigger.action_key.parse::<ActionKey>().is_err()
        {
            return Err(noncanonical("triggers.identity"));
        }
        validate_semver(&trigger.action_version, "triggers.action_version")?;
        canonical_json_v1(&trigger.configuration)
            .map_err(|_| noncanonical("triggers.configuration"))?;
        let Some(action) = actions.get(trigger.action_key.as_str()) else {
            return Err(noncanonical("triggers.action"));
        };
        let plugin_matches = action.plugin_key == trigger.plugin_key;
        let version_matches = action.version == trigger.action_version;
        let contract_mismatch = !plugin_matches || !version_matches;
        if contract_mismatch || !matches!(action.kind, RecordedActionKindV1::Trigger) {
            return Err(noncanonical("triggers.action"));
        }
        validate_trigger_configuration(&trigger.configuration, action, epoch)
            .map_err(|faults| invalid_section("triggers.configuration", &faults))?;
        by_id.insert(trigger.id.as_str(), trigger);
    }
    Ok(by_id)
}

pub(crate) fn validate_trigger_configuration(
    configuration: &Value,
    action: &RecordedActionV1,
    epoch: PlanEpoch,
) -> Result<(), Vec<ParameterFault>> {
    const SECTION: &str = "triggers.configuration.schema";
    let normalized = if !epoch.supports_scalar_schema() && configuration.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        configuration.clone()
    };
    let schema = &action.input_schema.schema;
    let values = if epoch.supports_scalar_schema() {
        schema.values_from_wire(normalized)
    } else {
        AuthoredValue::from_data(normalized)
    }
    .map_err(|error| {
        vec![ParameterFault {
            section: SECTION,
            error,
        }]
    })?;
    if !epoch.supports_scalar_schema() && schema.kind() != SchemaKind::Record {
        if values.as_object().is_some_and(IndexMap::is_empty) {
            return Ok(());
        }
        return Err(vec![ParameterFault::new(
            SECTION,
            ValuePath::root(),
            "type_mismatch",
            "the trigger takes no settings",
        )]);
    }
    let mut faults = Vec::new();
    if schema.kind() != SchemaKind::Any
        && let Some(place) = schema.first_undeclared_path_outside_open_objects(&values)
    {
        faults.push(ParameterFault::undeclared(SECTION, place));
    }
    faults.extend(
        plain_secrets(schema, &values.to_json())
            .into_iter()
            .map(|place| ParameterFault::plain_secret("triggers.configuration.secret", place)),
    );
    if !faults.is_empty() {
        return Err(faults);
    }
    schema
        .validate(values)
        .map(drop)
        .map_err(|report| ParameterFault::refused(SECTION, &report))
}

fn validate_variables(
    variables: &[RecordedVariableV1],
) -> Result<(), ExecutablePlanIntegrityError> {
    if variables
        .windows(2)
        .any(|pair| pair[0].name >= pair[1].name)
        || variables
            .iter()
            .any(|variable| variable.name.trim().is_empty())
    {
        return Err(noncanonical("variables"));
    }
    for variable in variables {
        canonical_json_v1(&variable.value).map_err(|_| noncanonical("variables"))?;
    }
    Ok(())
}

fn validate_connections(
    connections: &[RecordedConnectionV1],
    nodes: &HashMap<&str, &RecordedNodeV1>,
    actions: &HashMap<&str, &RecordedActionV1>,
    epoch: PlanEpoch,
) -> Result<(), ExecutablePlanIntegrityError> {
    if connections
        .windows(2)
        .any(|pair| connection_sort_key(&pair[0]) >= connection_sort_key(&pair[1]))
    {
        return Err(noncanonical("connections"));
    }
    let mut adjacency: HashMap<&str, Vec<&str>> = HashMap::new();
    for connection in connections {
        let resolved = ResolvedConnection::resolve(connection, nodes, actions, epoch)?;
        resolved.validate_from_port()?;
        resolved.validate_to_port()?;
        adjacency
            .entry(connection.from_node.as_str())
            .or_default()
            .push(connection.to_node.as_str());
    }
    validate_support_port_cardinality(connections, nodes, actions)?;
    if graph_has_cycle(nodes.keys().copied(), &adjacency) {
        return Err(noncanonical("connections.cycle"));
    }
    validate_parameter_references(nodes, actions, connections, epoch)
}

/// A recorded connection resolved against the graph it belongs to: both
/// endpoints are declared nodes carrying a declared action, and the edge is not
/// a self-loop. Its two port rules are the whole contract of an edge.
struct ResolvedConnection<'a> {
    connection: &'a RecordedConnectionV1,
    source: &'a RecordedNodeV1,
    source_action: &'a RecordedActionV1,
    target: &'a RecordedNodeV1,
    target_action: &'a RecordedActionV1,
    /// The edge leaves the epoch's intrinsic error port instead of a declared
    /// output, and so carries the runtime error payload rather than the source's.
    intrinsic_error: bool,
}

impl<'a> ResolvedConnection<'a> {
    fn resolve(
        connection: &'a RecordedConnectionV1,
        nodes: &HashMap<&str, &'a RecordedNodeV1>,
        actions: &HashMap<&str, &'a RecordedActionV1>,
        epoch: PlanEpoch,
    ) -> Result<Self, ExecutablePlanIntegrityError> {
        if connection.from_node.parse::<NodeKey>().is_err()
            || connection.to_node.parse::<NodeKey>().is_err()
            || PortKey::try_from(connection.from_port.as_str()).is_err()
            || connection
                .to_port
                .as_deref()
                .is_some_and(|port| PortKey::try_from(port).is_err())
            || connection.from_node == connection.to_node
        {
            return Err(noncanonical("connections.identity"));
        }
        let Some(source) = nodes.get(connection.from_node.as_str()) else {
            return Err(noncanonical("connections.from_node"));
        };
        let Some(target) = nodes.get(connection.to_node.as_str()) else {
            return Err(noncanonical("connections.to_node"));
        };
        let source_action = actions
            .get(source.action_key.as_str())
            .ok_or_else(|| noncanonical("connections.from_action"))?;
        let target_action = actions
            .get(target.action_key.as_str())
            .ok_or_else(|| noncanonical("connections.to_action"))?;
        Ok(Self {
            connection,
            source,
            source_action,
            target,
            target_action,
            intrinsic_error: epoch.supports_intrinsic_error_port()
                && connection.from_port == INTRINSIC_ERROR_PORT,
        })
    }

    /// The edge must leave a port the source node has. The intrinsic error port
    /// is supplied by the epoch rather than declared by an action, so it is exempt.
    fn validate_from_port(&self) -> Result<(), ExecutablePlanIntegrityError> {
        if self.intrinsic_error
            || has_main_port(self.source, self.source_action, &self.connection.from_port)
        {
            return Ok(());
        }
        Err(noncanonical("connections.from_port"))
    }

    /// A named target port must be a `support` input that admits the source
    /// action; an unnamed one is the target action's implicit flow input.
    fn validate_to_port(&self) -> Result<(), ExecutablePlanIntegrityError> {
        // The error port is a flow port: it feeds the implicit flow input and
        // can never name a support port.
        if self.intrinsic_error && self.connection.to_port.is_some() {
            return Err(noncanonical("connections.to_port"));
        }
        match self.connection.to_port.as_deref() {
            Some(port) => self.validate_support_port(port),
            None => self.validate_flow_input(),
        }
    }

    fn validate_support_port(&self, port: &str) -> Result<(), ExecutablePlanIntegrityError> {
        let declared = self
            .target_action
            .inputs
            .iter()
            .find(|input| input_port_key(input) == port)
            .ok_or_else(|| noncanonical("connections.to_port"))?;
        let RecordedInputPortV1::Support {
            allowed_node_types,
            allowed_tags,
            ..
        } = declared
        else {
            return Err(noncanonical("connections.to_port"));
        };
        // A tag filter selects at runtime by tags the plan does not record, so
        // the edge could not be certified against it.
        if allowed_tags.is_some() {
            return Err(noncanonical("connections.to_port.tag_filter"));
        }
        if allowed_node_types.as_deref().is_some_and(|allowed| {
            !allowed
                .iter()
                .any(|key| key == self.source_action.key.as_str())
        }) {
            return Err(noncanonical("connections.to_port.filter"));
        }
        Ok(())
    }

    /// The implicit flow edge: the target action must take exactly one flow
    /// input, and the target node must be able to take the payload.
    fn validate_flow_input(&self) -> Result<(), ExecutablePlanIntegrityError> {
        let flow_inputs = self
            .target_action
            .inputs
            .iter()
            .filter(|input| matches!(input, RecordedInputPortV1::Flow { .. }))
            .count();
        if flow_inputs != 1 {
            return Err(noncanonical("connections.to_port"));
        }
        if !takes_flow_payload(
            self.source_action,
            self.intrinsic_error,
            self.target,
            self.target_action,
        )? {
            return Err(noncanonical("connections.schema"));
        }
        Ok(())
    }
}

/// Whether `node` has a main output named `port`.
///
/// A dynamic output is a template: it has one port for each item of the list at
/// its `source_field`, and that list is known before a run only when the
/// parameters hold it as plain data. A port nobody can name yet is refused,
/// because an edge from a port that never fires would skip its target without a
/// word.
pub(crate) fn has_main_port(node: &RecordedNodeV1, action: &RecordedActionV1, port: &str) -> bool {
    action.outputs.iter().any(|output| match output {
        RecordedOutputPortV1::Flow { key, flow_kind } => {
            key == port && *flow_kind == RecordedFlowKindV1::Main
        },
        RecordedOutputPortV1::Dynamic {
            key,
            source_field,
            label_field,
            include_fallback,
        } => {
            (*include_fallback && port == FALLBACK_OUTPUT_PORT)
                || known_items(node, action, source_field)
                    .iter()
                    .enumerate()
                    .any(|(index, item)| match label_field {
                        Some(label) => {
                            item.get(label).and_then(ResolvedValue::as_str) == Some(port)
                        },
                        None => port == format!("{key}_{index}"),
                    })
        },
    })
}

/// The place of a second port with the same name in the list of a gate.
///
/// The ports of a gate are answers, and nobody could tell two of one name apart.
/// Only a new plan is asked this: the action refuses the list as well.
pub(crate) fn repeated_answer(
    node: &RecordedNodeV1,
    action: &RecordedActionV1,
) -> Option<ValuePath> {
    if !action.gate {
        return None;
    }
    action.outputs.iter().find_map(|output| {
        let RecordedOutputPortV1::Dynamic {
            source_field,
            label_field: Some(label),
            ..
        } = output
        else {
            return None;
        };
        let mut names = BTreeSet::new();
        known_items(node, action, source_field)
            .iter()
            .enumerate()
            .find(|(_, item)| {
                item.get(label)
                    .and_then(ResolvedValue::as_str)
                    .is_some_and(|name| !names.insert(name.to_owned()))
            })
            .map(|(index, _)| {
                source_field
                    .split('.')
                    .fold(ValuePath::root(), |path, segment| path.push(segment))
                    .push(index.to_string())
                    .push(label.as_str())
            })
    })
}

/// The rows that repeat a name in a list that takes no expression.
///
/// Only a new plan is asked this, as with [`repeated_answer`]: a run refuses the
/// list as well, and a recorded plan stays readable.
pub(crate) fn repeated_rows(
    parameters: &NodeParameters,
    action: &RecordedActionV1,
) -> Vec<ParameterFault> {
    action
        .input_schema
        .schema
        .repeated_rows(parameters.data())
        .into_iter()
        .map(|error| ParameterFault {
            section: "nodes.parameters",
            error,
        })
        .collect()
}

/// The list the parameters hold at `path`, empty when there is none. The items are
/// what the action gets: a transformer of the schema may change a label. The place
/// of a source is empty, so a label that is computed is not among them.
fn known_items(node: &RecordedNodeV1, action: &RecordedActionV1, path: &str) -> Vec<ResolvedValue> {
    let path = ValuePath::from_segments(path.split('.'));
    let list = node.parameters.node_parameters().ok().and_then(|given| {
        let key = path.segments().next()?;
        let value = given.data().get(&*key)?.clone();
        let schema = &action.input_schema.schema;
        let prepared = schema.prepare_data(Value::from_iter([(key, value)])).ok()?;
        prepared.get_path(&path).cloned()
    });
    match list {
        Some(ResolvedValue::List(items)) => items,
        _ => Vec::new(),
    }
}

/// Whether `target` can take the payload of a flow edge from `source_action`.
///
/// The engine hands the payload over as the whole input only to a node without
/// parameters, so only there it must be assignable to the input schema of the
/// action. The parameters of any other node are its input: the payload is
/// `$input` for their expressions, which have no static type.
///
/// This follows what the engine does with a payload, not what a record may
/// contain, so it is the same for every checked epoch.
pub(crate) fn takes_flow_payload(
    source_action: &RecordedActionV1,
    intrinsic_error: bool,
    target: &RecordedNodeV1,
    target_action: &RecordedActionV1,
) -> Result<bool, nebula_metadata::MetadataBuildError> {
    if !target.parameters.is_empty() {
        return Ok(true);
    }
    let producer = OutputSchema::new(if intrinsic_error {
        nebula_schema::schema_of::<nebula_workflow::ErrorPortPayload>()?
    } else {
        source_action.output_schema.schema.clone()
    });
    let consumer = InputSchema::new(target_action.input_schema.schema.clone());
    Ok(matches!(
        explain_assignable(&producer, &consumer),
        Assignability::Yes
    ))
}

/// A parameter that reads another node's output is only meaningful when an edge
/// actually carries that output to the reading node.
fn validate_parameter_references(
    nodes: &HashMap<&str, &RecordedNodeV1>,
    actions: &HashMap<&str, &RecordedActionV1>,
    connections: &[RecordedConnectionV1],
    epoch: PlanEpoch,
) -> Result<(), ExecutablePlanIntegrityError> {
    for node in nodes.values() {
        let parameters = node.parameters.node_parameters()?;
        for reference in references(&parameters) {
            let source = nodes
                .get(reference.node.as_str())
                .ok_or_else(|| noncanonical("nodes.parameters.reference"))?;
            let carried = connections.iter().any(|connection| {
                connection.from_node == reference.node.as_str() && connection.to_node == node.id
            });
            if !carried {
                return Err(noncanonical("nodes.parameters.reference"));
            }
            validate_reference_contract(
                reference,
                &parameters,
                source,
                node,
                actions,
                connections,
                epoch,
            )?;
        }
    }
    Ok(())
}

fn validate_support_port_cardinality(
    connections: &[RecordedConnectionV1],
    nodes: &HashMap<&str, &RecordedNodeV1>,
    actions: &HashMap<&str, &RecordedActionV1>,
) -> Result<(), ExecutablePlanIntegrityError> {
    for node in nodes.values() {
        let action = actions
            .get(node.action_key.as_str())
            .ok_or_else(|| noncanonical("connections.to_action"))?;
        for input in &action.inputs {
            let RecordedInputPortV1::Support {
                key,
                required,
                multi,
                ..
            } = input
            else {
                continue;
            };
            let count = connections
                .iter()
                .filter(|connection| {
                    connection.to_node == node.id
                        && connection.to_port.as_deref() == Some(key.as_str())
                })
                .count();
            if (*required && count == 0) || (!*multi && count > 1) {
                return Err(noncanonical("connections.support_cardinality"));
            }
        }
    }
    Ok(())
}

/// A parameter that is read from the output of another node.
#[derive(Clone, Copy)]
pub(crate) struct ParameterReference<'a> {
    /// Where the value goes in the parameters.
    pub(crate) place: &'a ValuePath,
    pub(crate) node: &'a NodeKey,
    pub(crate) output: &'a ValuePath,
}

pub(crate) fn references(
    parameters: &NodeParameters,
) -> impl Iterator<Item = ParameterReference<'_>> {
    parameters
        .sources()
        .iter()
        .filter_map(|source| match source {
            ValueSource::Reference { path, node, output } => Some(ParameterReference {
                place: path,
                node,
                output,
            }),
            _ => None,
        })
}

pub(crate) fn validate_reference_contract(
    reference: ParameterReference<'_>,
    parameters: &NodeParameters,
    source: &RecordedNodeV1,
    consumer: &RecordedNodeV1,
    actions: &HashMap<&str, &RecordedActionV1>,
    connections: &[RecordedConnectionV1],
    epoch: PlanEpoch,
) -> Result<(), ExecutablePlanIntegrityError> {
    let source_action = actions
        .get(source.action_key.as_str())
        .ok_or_else(|| noncanonical("nodes.parameters.reference"))?;
    let mut found = false;
    for edge in connections
        .iter()
        .filter(|edge| edge.from_node == source.id && edge.to_node == consumer.id)
    {
        found = true;
        let producer_schema =
            if epoch.supports_intrinsic_error_port() && edge.from_port == INTRINSIC_ERROR_PORT {
                nebula_schema::schema_of::<nebula_workflow::ErrorPortPayload>()
                    .map_err(nebula_metadata::MetadataBuildError::from)?
            } else {
                source_action.output_schema.schema.clone()
            };
        validate_reference_schema(reference, parameters, &producer_schema, consumer, actions)?;
    }
    if !found {
        return Err(noncanonical("nodes.parameters.reference"));
    }
    Ok(())
}

fn validate_reference_schema(
    reference: ParameterReference<'_>,
    parameters: &NodeParameters,
    producer_schema: &ValidSchema,
    consumer: &RecordedNodeV1,
    actions: &HashMap<&str, &RecordedActionV1>,
) -> Result<(), ExecutablePlanIntegrityError> {
    let output_path = reference.output;
    let consumer_action = actions
        .get(consumer.action_key.as_str())
        .ok_or_else(|| noncanonical("nodes.parameters.reference"))?;
    let values = AuthoredValue::from_data(Value::Object(parameters.data().clone()))
        .map_err(|_| noncanonical("nodes.parameters.reference"))?;
    let consumer_field = match consumer_action
        .input_schema
        .schema
        .declaration_at(&values, reference.place)
    {
        Some(Declaration::Field(field)) => field,
        Some(Declaration::Open) => {
            if output_path.is_root() {
                return Ok(());
            }
            return match producer_schema.walk_reference_path(output_path) {
                PathWalk::Resolved(_) => Ok(()),
                _ => Err(noncanonical("nodes.parameters.reference.path")),
            };
        },
        None => return Err(noncanonical("nodes.parameters.reference")),
    };
    if output_path.is_root() {
        let producer = OutputSchema::new(producer_schema.clone());
        let Property::Object(object) = consumer_field else {
            return match explain_root_field_assignable(&producer, consumer_field) {
                Assignability::Yes => Ok(()),
                _ => Err(noncanonical("nodes.parameters.reference.root")),
            };
        };
        if object.fields.is_empty() {
            return Err(noncanonical("nodes.parameters.reference.root"));
        }
        let consumer_schema = Schema::builder()
            .properties(object.fields.clone())
            .build()
            .map_err(|_| noncanonical("nodes.parameters.reference.root"))?;
        let consumer = InputSchema::new(consumer_schema);
        if !matches!(explain_assignable(&producer, &consumer), Assignability::Yes) {
            return Err(noncanonical("nodes.parameters.reference.schema"));
        }
        return Ok(());
    }
    let producer_field = match producer_schema.walk_reference_path(output_path) {
        PathWalk::Resolved(field) => field,
        PathWalk::Unresolved(_) | PathWalk::Opaque => {
            return Err(noncanonical("nodes.parameters.reference.path"));
        },
        _ => return Err(noncanonical("nodes.parameters.reference.path")),
    };
    if !matches!(
        explain_field_assignable(producer_field, consumer_field),
        Assignability::Yes
    ) {
        return Err(noncanonical("nodes.parameters.reference.schema"));
    }
    Ok(())
}

fn connection_sort_key(connection: &RecordedConnectionV1) -> (&str, &str, &str, Option<&str>) {
    (
        connection.from_node.as_str(),
        connection.from_port.as_str(),
        connection.to_node.as_str(),
        connection.to_port.as_deref(),
    )
}

fn graph_has_cycle<'a>(
    nodes: impl Iterator<Item = &'a str>,
    adjacency: &HashMap<&'a str, Vec<&'a str>>,
) -> bool {
    let nodes = nodes.collect::<Vec<_>>();
    let node_set = nodes.iter().copied().collect::<HashSet<_>>();
    let mut indegree = nodes
        .iter()
        .copied()
        .map(|node| (node, 0_usize))
        .collect::<HashMap<_, _>>();
    for targets in adjacency.values() {
        for target in targets {
            if node_set.contains(target)
                && let Some(count) = indegree.get_mut(target)
            {
                *count = count.saturating_add(1);
            }
        }
    }

    let mut ready = indegree
        .iter()
        .filter_map(|(node, count)| (*count == 0).then_some(*node))
        .collect::<Vec<_>>();
    let mut visited = 0_usize;
    while let Some(node) = ready.pop() {
        visited = visited.saturating_add(1);
        if let Some(targets) = adjacency.get(node) {
            for target in targets {
                if let Some(count) = indegree.get_mut(target) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        ready.push(target);
                    }
                }
            }
        }
    }
    visited != nodes.len()
}

fn validate_component_closure(
    plugins: &HashMap<&str, &RecordedPluginV1>,
    actions: &HashMap<&str, &RecordedActionV1>,
    resources: &HashMap<&str, &RecordedResourceV1>,
    credentials: &HashMap<&str, &RecordedCredentialV1>,
    nodes: &HashMap<&str, &RecordedNodeV1>,
    triggers: &HashMap<&str, &RecordedTriggerV1>,
) -> Result<(), ExecutablePlanIntegrityError> {
    let used_actions = nodes
        .values()
        .map(|node| node.action_key.as_str())
        .chain(triggers.values().map(|trigger| trigger.action_key.as_str()))
        .collect::<BTreeSet<_>>();
    if used_actions.len() != actions.len() || actions.keys().any(|key| !used_actions.contains(key))
    {
        return Err(noncanonical("actions.unused"));
    }

    let mut used_resources = BTreeSet::new();
    let mut used_credentials = BTreeSet::new();
    let mut resource_stack = Vec::new();
    for action in actions.values() {
        collect_dependencies(
            &action.plugin_key,
            &action.dependencies,
            plugins,
            resources,
            credentials,
            &mut used_resources,
            &mut used_credentials,
            &mut resource_stack,
        )?;
    }
    while let Some(resource_key) = resource_stack.pop() {
        let resource = resources
            .get(resource_key)
            .ok_or_else(|| noncanonical("resources.dependencies"))?;
        collect_dependencies(
            &resource.plugin_key,
            &resource.dependencies,
            plugins,
            resources,
            credentials,
            &mut used_resources,
            &mut used_credentials,
            &mut resource_stack,
        )?;
    }
    if used_resources.len() != resources.len()
        || resources.keys().any(|key| !used_resources.contains(key))
        || used_credentials.len() != credentials.len()
        || credentials
            .keys()
            .any(|key| !used_credentials.contains(key))
    {
        return Err(noncanonical("components.unused"));
    }
    validate_resource_cycles(resources)?;

    let used_plugins = actions
        .values()
        .map(|action| action.plugin_key.as_str())
        .chain(
            resources
                .values()
                .map(|resource| resource.plugin_key.as_str()),
        )
        .chain(
            credentials
                .values()
                .map(|credential| credential.plugin_key.as_str()),
        )
        .collect::<BTreeSet<_>>();
    if used_plugins.len() != plugins.len() || plugins.keys().any(|key| !used_plugins.contains(key))
    {
        return Err(noncanonical("plugins.unused"));
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "closure validation keeps the exact four typed record maps and two accumulated sets explicit"
)]
fn collect_dependencies<'a>(
    owner_plugin: &str,
    dependencies: &'a RecordedDependenciesV1,
    plugins: &HashMap<&str, &RecordedPluginV1>,
    resources: &HashMap<&'a str, &'a RecordedResourceV1>,
    credentials: &HashMap<&'a str, &'a RecordedCredentialV1>,
    used_resources: &mut BTreeSet<&'a str>,
    used_credentials: &mut BTreeSet<&'a str>,
    resource_stack: &mut Vec<&'a str>,
) -> Result<(), ExecutablePlanIntegrityError> {
    for dependency in &dependencies.resources {
        let resource = resources
            .get(dependency.key.as_str())
            .ok_or_else(|| noncanonical("resources.dependencies"))?;
        validate_cross_plugin_dependency(owner_plugin, &resource.plugin_key, plugins)?;
        if used_resources.insert(resource.key.as_str()) {
            resource_stack.push(resource.key.as_str());
        }
    }
    for dependency in &dependencies.credentials {
        let credential = credentials
            .get(dependency.key.as_str())
            .ok_or_else(|| noncanonical("credentials.dependencies"))?;
        validate_cross_plugin_dependency(owner_plugin, &credential.plugin_key, plugins)?;
        used_credentials.insert(credential.key.as_str());
    }
    for slot in &dependencies.slots {
        match slot {
            RecordedSlotV1::Resource { contract_key, .. } => {
                let resource = resources
                    .get(contract_key.as_str())
                    .ok_or_else(|| noncanonical("resources.slots"))?;
                validate_cross_plugin_dependency(owner_plugin, &resource.plugin_key, plugins)?;
                if used_resources.insert(resource.key.as_str()) {
                    resource_stack.push(resource.key.as_str());
                }
            },
            RecordedSlotV1::Credential { contract_key, .. } => {
                let credential = credentials
                    .get(contract_key.as_str())
                    .ok_or_else(|| noncanonical("credentials.slots"))?;
                validate_cross_plugin_dependency(owner_plugin, &credential.plugin_key, plugins)?;
                used_credentials.insert(credential.key.as_str());
            },
        }
    }
    Ok(())
}

fn validate_cross_plugin_dependency(
    owner_plugin: &str,
    provider_plugin: &str,
    plugins: &HashMap<&str, &RecordedPluginV1>,
) -> Result<(), ExecutablePlanIntegrityError> {
    if !plugins.contains_key(owner_plugin) || !plugins.contains_key(provider_plugin) {
        return Err(noncanonical("plugins.cross_dependency"));
    }
    Ok(())
}

fn validate_resource_cycles(
    resources: &HashMap<&str, &RecordedResourceV1>,
) -> Result<(), ExecutablePlanIntegrityError> {
    let adjacency = resources
        .values()
        .map(|resource| {
            (
                resource.key.as_str(),
                resource
                    .dependencies
                    .resources
                    .iter()
                    .map(|dependency| dependency.key.as_str())
                    .chain(resource.dependencies.slots.iter().filter_map(|slot| {
                        if let RecordedSlotV1::Resource { contract_key, .. } = slot {
                            Some(contract_key.as_str())
                        } else {
                            None
                        }
                    }))
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<HashMap<_, _>>();
    if graph_has_cycle(resources.keys().copied(), &adjacency) {
        return Err(noncanonical("resources.cycle"));
    }
    Ok(())
}

fn validate_bindings(
    bindings: &[RecordedBindingV1],
    nodes: &HashMap<&str, &RecordedNodeV1>,
    triggers: &HashMap<&str, &RecordedTriggerV1>,
    actions: &HashMap<&str, &RecordedActionV1>,
    resources: &HashMap<&str, &RecordedResourceV1>,
    credentials: &HashMap<&str, &RecordedCredentialV1>,
    epoch: PlanEpoch,
) -> Result<(), ExecutablePlanIntegrityError> {
    for binding in bindings {
        if binding.slot_key.trim().is_empty()
            || binding.selector.trim().is_empty()
            || binding.selector.trim() != binding.selector
        {
            return Err(noncanonical("bindings"));
        }
        match (
            epoch.records_binding_selector_provenance(),
            binding.selector_provenance,
        ) {
            (false, None) => {},
            (true, Some(RecordedBindingSelectorProvenanceV1::DefaultName))
                if binding.selector == binding.slot_key => {},
            (true, Some(RecordedBindingSelectorProvenanceV1::CredentialIdOverride))
                if matches!(
                    binding.contract,
                    RecordedBindingContractV1::Credential { .. }
                ) => {},
            (true, Some(RecordedBindingSelectorProvenanceV1::ResourceIdOverride))
                if matches!(binding.contract, RecordedBindingContractV1::Resource { .. }) => {},
            _ => return Err(noncanonical("bindings.selector_provenance")),
        }
        let _validated = PlanBindingRequirement::try_from(binding)?;
        let action = match &binding.site {
            RecordedBindingSiteV1::Node(node) => nodes
                .get(node.as_str())
                .and_then(|node| actions.get(node.action_key.as_str())),
            RecordedBindingSiteV1::Trigger(trigger) => triggers
                .get(trigger.as_str())
                .and_then(|trigger| actions.get(trigger.action_key.as_str())),
        }
        .ok_or_else(|| noncanonical("bindings.site"))?;
        let slot = action
            .dependencies
            .slots
            .iter()
            .find(|slot| slot_name(slot) == binding.slot_key)
            .ok_or_else(|| noncanonical("bindings.slot"))?;
        validate_binding_contract(binding, slot, resources, credentials)?;
    }

    if bindings.windows(2).any(|pair| {
        binding_sort_key(&pair[0]) >= binding_sort_key(&pair[1])
            || binding_site_slot_key(&pair[0]) == binding_site_slot_key(&pair[1])
    }) {
        return Err(noncanonical("bindings"));
    }

    let declared_binding_count = nodes
        .values()
        .map(|node| {
            actions
                .get(node.action_key.as_str())
                .map_or(0, |action| action.dependencies.slots.len())
        })
        .chain(triggers.values().map(|trigger| {
            actions
                .get(trigger.action_key.as_str())
                .map_or(0, |action| action.dependencies.slots.len())
        }))
        .sum::<usize>();
    if declared_binding_count != bindings.len() {
        return Err(noncanonical("bindings.missing"));
    }
    Ok(())
}

fn validate_binding_contract(
    binding: &RecordedBindingV1,
    slot: &RecordedSlotV1,
    resources: &HashMap<&str, &RecordedResourceV1>,
    credentials: &HashMap<&str, &RecordedCredentialV1>,
) -> Result<(), ExecutablePlanIntegrityError> {
    match (&binding.contract, slot) {
        (
            RecordedBindingContractV1::Resource { key, version },
            RecordedSlotV1::Resource {
                contract_key,
                required,
                lazy,
                ..
            },
        ) => {
            let resource = resources
                .get(key.as_str())
                .ok_or_else(|| noncanonical("bindings.contract"))?;
            if key != contract_key
                || &resource.version != version
                || binding.required != *required
                || binding.lazy != *lazy
            {
                return Err(noncanonical("bindings.contract"));
            }
        },
        (
            RecordedBindingContractV1::Credential {
                key,
                version,
                required_capability_bits,
            },
            RecordedSlotV1::Credential {
                contract_key,
                required,
                lazy,
                ..
            },
        ) => {
            let credential = credentials
                .get(key.as_str())
                .ok_or_else(|| noncanonical("bindings.contract"))?;
            if key != contract_key
                || &credential.version != version
                || credential.capability_bits != *required_capability_bits
                || binding.required != *required
                || binding.lazy != *lazy
            {
                return Err(noncanonical("bindings.contract"));
            }
        },
        _ => return Err(noncanonical("bindings.kind")),
    }
    Ok(())
}

fn binding_sort_key(binding: &RecordedBindingV1) -> (u8, &str, &str, u8) {
    let (site_tag, site_id) = match &binding.site {
        RecordedBindingSiteV1::Node(node) => (0, node.as_str()),
        RecordedBindingSiteV1::Trigger(trigger) => (1, trigger.as_str()),
    };
    let contract_tag = match binding.contract {
        RecordedBindingContractV1::Resource { .. } => 0,
        RecordedBindingContractV1::Credential { .. } => 1,
    };
    (site_tag, site_id, binding.slot_key.as_str(), contract_tag)
}

fn binding_site_slot_key(binding: &RecordedBindingV1) -> (u8, &str, &str) {
    let (site_tag, site_id) = match &binding.site {
        RecordedBindingSiteV1::Node(node) => (0, node.as_str()),
        RecordedBindingSiteV1::Trigger(trigger) => (1, trigger.as_str()),
    };
    (site_tag, site_id, binding.slot_key.as_str())
}

#[cfg(test)]
#[path = "plan_record_contract_tests.rs"]
mod plan_record_contract_tests;
