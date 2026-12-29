//! Draft, admitted, and recorded action metadata.

use core::num::NonZeroU32;

use nebula_core::ActionKey;
use nebula_metadata::{
    BaseDefinition, Definition, Metadata, MetadataBuildError, MetadataReadmissionError,
    RecordedBaseDefinition,
};
use nebula_schema::ValidSchema;
use nebula_workflow::ParameterUpgrade;
use serde::{Deserialize, Serialize};

use crate::{
    effect::ActionEffectContract,
    port::{self, InputPort, OutputPort},
    upgrade::{ActionUpgrade, admit_upgrades},
    validation::{ActionPackageValidationErrors, validate_action_package},
};

/// How isolated this action's execution should be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum IsolationLevel {
    /// No isolation. The action runs directly in the engine process.
    #[default]
    None,
    /// Capability-gated execution in the engine process.
    CapabilityGated,
}

/// The structural execution shape of an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ActionKind {
    /// One-shot execution.
    Stateless,
    /// Iterative execution with runtime-owned state.
    Stateful,
    /// Execution producing a stream of chunks.
    Stream,
    /// Autonomous turn-based execution.
    Agent,
    /// Execution paused for external input.
    Interactive,
    /// Workflow control and routing.
    Control,
    /// External event source.
    Trigger,
    /// Scoped resource provider.
    Resource,
}

/// Historical wire tags retained for exact evidence round-trips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RecordedCheckpointPolicy {
    Inherit,
    OnePass,
    Stepwise,
    ForcedHandoff,
}

/// Compatibility failure between two admitted action definitions.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ActionCompatibilityError {
    /// A shared metadata compatibility rule failed.
    #[error(transparent)]
    Base(#[from] nebula_metadata::BaseCompatError<ActionKey>),
    /// Ports changed without a major version bump.
    #[error("action ports changed without a major version bump")]
    PortsChangeWithoutMajorBump,
    /// Effect authority changed without a major version bump.
    #[error("action effect contract changed without a major version bump")]
    EffectContractChangeWithoutMajorBump,
    /// Output compatibility narrowed without a major version bump.
    #[error("action output schema narrowed without a major version bump")]
    OutputSchemaNarrowedWithoutMajorBump,
}

/// Failure while admitting an authored action definition.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum ActionAdmissionError {
    /// An associated Rust type could not produce a valid schema.
    #[error(transparent)]
    Schema(#[from] MetadataBuildError),
    /// Action-specific metadata declarations are structurally invalid.
    #[error(transparent)]
    Package(#[from] ActionPackageValidationErrors),
    /// Metadata declared a remote effect contract.
    ///
    /// A remote contract is the action type's own
    /// [`RemoteEffectAction::descriptor`](crate::RemoteEffectAction::descriptor),
    /// stamped by [`RemoteEffectInstanceFactory`](crate::RemoteEffectInstanceFactory);
    /// metadata never carries one.
    #[error("a remote effect contract comes from the action's descriptor, not its metadata")]
    RemoteEffectContractInMetadata,
    /// A remote action's metadata declared a non-remote effect contract.
    #[error("a remote-effect action's metadata must not declare an effect contract")]
    EffectContractOnRemoteAction,
    /// A remote action's descriptor could not be built.
    #[error(transparent)]
    RemoteEffectDeclaration(#[from] crate::effect::RemoteEffectDeclarationError),
}

/// Failure while re-admitting recorded action metadata.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ActionReadmissionError {
    /// Shared metadata evidence differs from the fresh definition.
    #[error(transparent)]
    Base(#[from] MetadataReadmissionError),
    /// Action-specific recorded evidence differs from the fresh definition.
    #[error("recorded action metadata does not match the fresh definition")]
    DefinitionMismatch,
}

/// What an action's author says about it for the catalog, before admission.
///
/// It carries no key: the key is [`Action::KEY`](crate::Action::KEY), declared
/// once on the type, and the factory stamps it at admission. It has no
/// input-schema, output-schema, or action-kind setters either: a factory
/// derives both schemas from [`Action::Input`](crate::Action::Input) and
/// [`Action::Output`](crate::Action::Output), stamps its structural kind, and
/// consumes the metadata through the crate-private admission boundary, which
/// yields an [`ActionDefinition`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "action metadata must be admitted by a factory"]
pub struct ActionMetadata {
    base: Metadata,
    inputs: Vec<InputPort>,
    outputs: Vec<OutputPort>,
    isolation_level: IsolationLevel,
    effect_contract: Option<ActionEffectContract>,
    max_concurrent: Option<NonZeroU32>,
    upgrades: Vec<ActionUpgrade>,
    gate: bool,
}

impl ActionMetadata {
    /// Construct metadata after checking a dynamic display name.
    ///
    /// # Errors
    ///
    /// Returns a metadata error when the display name is invalid.
    pub fn try_new(
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Result<Self, nebula_metadata::MetadataError> {
        Ok(Self::new(
            nebula_metadata::MetadataName::try_from(name.into())?,
            description,
        ))
    }

    /// Construct action metadata with default ports and policies.
    pub fn new(name: nebula_metadata::MetadataName, description: impl Into<String>) -> Self {
        Self {
            base: Metadata::new(name, description),
            inputs: port::default_input_ports(),
            outputs: port::default_output_ports(),
            isolation_level: IsolationLevel::None,
            effect_contract: None,
            max_concurrent: None,
            upgrades: Vec::new(),
            gate: false,
        }
    }

    /// Set the complete interface version.
    pub fn with_version(mut self, version: nebula_metadata::MetadataVersion) -> Self {
        self.base = self.base.with_version(version);
        self
    }

    /// Retain a macro-checked full SemVer literal for fallible factory admission.
    ///
    /// Macro expansion validates this literal before emitting it. Admission
    /// still checks it, so generated library code needs no panic or fallback.
    #[doc(hidden)]
    pub fn with_version_literal(mut self, version: &'static str) -> Self {
        self.base = self.base.with_version_literal(version);
        self
    }

    /// Set a catalog icon.
    pub fn with_icon(mut self, icon: nebula_metadata::Icon) -> Self {
        self.base = self.base.with_icon(icon);
        self
    }

    /// Set an inline icon identifier.
    pub fn with_inline_icon(mut self, name: impl Into<String>) -> Self {
        self.base = self.base.with_inline_icon(name);
        self
    }

    /// Set a URL-backed icon.
    pub fn with_url_icon(mut self, url: impl Into<String>) -> Self {
        self.base = self.base.with_url_icon(url);
        self
    }

    /// Replace the description; its byte budget is checked at admission.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.base = self.base.with_description(description);
        self
    }

    /// Set the documentation URL.
    pub fn with_documentation_url(mut self, url: impl Into<String>) -> Self {
        self.base = self.base.with_documentation_url(url);
        self
    }

    /// Replace the catalog categories.
    pub fn with_categories(
        mut self,
        categories: impl IntoIterator<Item = nebula_metadata::CatalogCategoryKey>,
    ) -> Self {
        self.base = self.base.with_categories(categories);
        self
    }

    /// Replace all typed catalog links.
    pub fn with_links(
        mut self,
        links: impl IntoIterator<Item = nebula_metadata::CatalogLink>,
    ) -> Self {
        self.base = self.base.with_links(links);
        self
    }

    /// Append a typed catalog link.
    pub fn add_link(mut self, link: nebula_metadata::CatalogLink) -> Self {
        self.base = self.base.add_link(link);
        self
    }

    /// Replace the catalog tags.
    pub fn with_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.base = self.base.with_tags(tags);
        self
    }

    /// Append one catalog tag.
    pub fn add_tag(mut self, tag: impl Into<String>) -> Self {
        self.base = self.base.add_tag(tag);
        self
    }

    /// Mark the definition experimental.
    pub fn mark_experimental(mut self) -> Self {
        self.base = self.base.mark_experimental();
        self
    }

    /// Mark the definition beta.
    pub fn mark_beta(mut self) -> Self {
        self.base = self.base.mark_beta();
        self
    }

    /// Mark the definition stable.
    pub fn mark_stable(mut self) -> Self {
        self.base = self.base.mark_stable();
        self
    }

    /// Attach a deprecation notice.
    pub fn with_deprecation(mut self, notice: nebula_metadata::DeprecationNotice) -> Self {
        self.base = self.base.with_deprecation(notice);
        self
    }

    /// Replace the input-port declaration.
    pub fn with_inputs(mut self, inputs: Vec<InputPort>) -> Self {
        self.inputs = inputs;
        self
    }

    /// Append one input port.
    pub fn add_input(mut self, input: InputPort) -> Self {
        self.inputs.push(input);
        self
    }

    /// Replace the output-port declaration.
    pub fn with_outputs(mut self, outputs: Vec<OutputPort>) -> Self {
        self.outputs = outputs;
        self
    }

    /// Append one output port.
    pub fn add_output(mut self, output: OutputPort) -> Self {
        self.outputs.push(output);
        self
    }

    /// Select the in-process isolation policy.
    pub fn with_isolation_level(mut self, isolation_level: IsolationLevel) -> Self {
        self.isolation_level = isolation_level;
        self
    }

    /// Declare external-effect authority.
    ///
    /// Undeclared, an action is [`ActionEffectContract::Journaled`]. Only
    /// [`Journaled`](ActionEffectContract::Journaled) and
    /// [`ReadOnly`](ActionEffectContract::ReadOnly) are declared here: a remote
    /// contract is the type's
    /// [`RemoteEffectAction::descriptor`](crate::RemoteEffectAction::descriptor),
    /// and admission refuses one declared in metadata.
    pub fn with_effect_contract(mut self, effect_contract: ActionEffectContract) -> Self {
        self.effect_contract = Some(effect_contract);
        self
    }

    /// Set the per-action concurrency hint.
    pub fn with_max_concurrent(mut self, max_concurrent: NonZeroU32) -> Self {
        self.max_concurrent = Some(max_concurrent);
        self
    }

    /// Say how the parameters of an older version of the action become those of
    /// this one. Each older version line has an upgrade of its own, which leads
    /// straight to this version.
    pub fn with_upgrade(mut self, upgrade: ActionUpgrade) -> Self {
        self.upgrades.push(upgrade);
        self
    }

    /// Add several upgrades, as [`with_upgrade`](Self::with_upgrade) does.
    pub fn with_upgrades(mut self, upgrades: impl IntoIterator<Item = ActionUpgrade>) -> Self {
        self.upgrades.extend(upgrades);
        self
    }

    /// Make this action a gate: a node behind it runs only if the port that the
    /// action takes leads there, whatever else the node is connected to.
    ///
    /// Meant for a question to a person. Without it a payment that reads its
    /// data from a node before the question would be made although the person
    /// declined it. Activation also refuses to give two ports of the gate the
    /// same name.
    ///
    /// Whether an action is a gate belongs to its version line. An action that
    /// becomes one or stops being one needs a new major version, or before 1.0 a
    /// new minor one. Otherwise its workflows have to be activated again, and
    /// their running executions stay with the build that they were started on.
    pub fn as_gate(mut self) -> Self {
        self.gate = true;
        self
    }

    /// Stamp [`A::KEY`](crate::Action::KEY), derive both schemas, stamp the
    /// factory's kind, and validate the package.
    ///
    /// This is the sole transition from authored intent to executable metadata.
    /// Factory and adapter constructors call it exactly once and retain the
    /// returned immutable value.
    ///
    /// # Errors
    ///
    /// Returns a typed schema-construction or package-validation failure.
    #[tracing::instrument(name = "action.metadata.admit", skip_all, fields(?kind), err)]
    pub(crate) fn admit_for<A: crate::Action>(
        mut self,
        kind: ActionKind,
    ) -> Result<ActionDefinition, ActionAdmissionError> {
        let effect_contract = match self.effect_contract.take() {
            Some(ActionEffectContract::Remote(_)) => {
                return Err(ActionAdmissionError::RemoteEffectContractInMetadata);
            },
            declared => declared.unwrap_or_default(),
        };
        self.admit_with::<A>(kind, effect_contract)
    }

    /// Admit a remote-effect action: stamp the stateless kind and its
    /// [`descriptor`](crate::RemoteEffectAction::descriptor) as the effect
    /// contract.
    pub(crate) fn admit_remote_for<A: crate::Action>(
        self,
        descriptor: crate::RemoteEffectDescriptor,
    ) -> Result<ActionDefinition, ActionAdmissionError> {
        match self.effect_contract {
            Some(ActionEffectContract::Remote(_)) => {
                return Err(ActionAdmissionError::RemoteEffectContractInMetadata);
            },
            Some(_) => return Err(ActionAdmissionError::EffectContractOnRemoteAction),
            None => {},
        }
        self.admit_with::<A>(
            ActionKind::Stateless,
            ActionEffectContract::Remote(Box::new(descriptor)),
        )
    }

    fn admit_with<A: crate::Action>(
        self,
        kind: ActionKind,
        effect_contract: ActionEffectContract,
    ) -> Result<ActionDefinition, ActionAdmissionError> {
        let key = crate::key_of::<A>();
        let input_schema =
            nebula_schema::schema_of::<A::Input>().map_err(MetadataBuildError::from)?;
        input_schema
            .check_loaders(&nebula_schema::loaders_of::<A::Input>())
            .map_err(MetadataBuildError::from)?;
        input_schema
            .check_source_credentials(
                A::dependencies()
                    .credential_slots()
                    .map(|(_, credential)| credential.as_str()),
            )
            .map_err(MetadataBuildError::from)?;
        let output_schema =
            nebula_schema::schema_of::<A::Output>().map_err(MetadataBuildError::from)?;
        output_schema
            .ensure_current_semantics()
            .map_err(MetadataBuildError::from)?;
        let base = self.base.bind(key, input_schema)?;
        let upgrades = admit_upgrades(self.upgrades, base.version(), kind, base.schema())?;
        let metadata = ActionDefinition {
            base,
            inputs: self.inputs.into_boxed_slice(),
            outputs: self.outputs.into_boxed_slice(),
            isolation_level: self.isolation_level,
            kind,
            checkpoint_policy: RecordedCheckpointPolicy::Inherit,
            effect_contract,
            max_concurrent: self.max_concurrent,
            upgrades,
            gate: self.gate,
            output_schema,
        };
        nebula_metadata::check_json_record(&metadata).map_err(MetadataBuildError::from)?;
        validate_action_package(&metadata)?;
        Ok(metadata)
    }
}

/// Immutable action metadata admitted against concrete Rust input/output types.
///
/// ```compile_fail
/// fn requires_deserialize<T: serde::de::DeserializeOwned>() {}
/// requires_deserialize::<nebula_action::ActionDefinition>();
/// ```
///
/// Per-action checkpoint cadence is not an executable metadata capability.
///
/// ```compile_fail
/// fn inspect(metadata: &nebula_action::ActionDefinition) {
///     let _ = metadata.checkpoint_policy();
/// }
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActionDefinition {
    base: BaseDefinition<ActionKey>,
    inputs: Box<[InputPort]>,
    outputs: Box<[OutputPort]>,
    isolation_level: IsolationLevel,
    kind: ActionKind,
    checkpoint_policy: RecordedCheckpointPolicy,
    effect_contract: ActionEffectContract,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_concurrent: Option<NonZeroU32>,
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    upgrades: Box<[ParameterUpgrade]>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    gate: bool,
    output_schema: ValidSchema,
}

impl Definition for ActionDefinition {
    type Key = ActionKey;

    fn base(&self) -> &BaseDefinition<ActionKey> {
        &self.base
    }
}

impl ActionDefinition {
    /// Shared admitted metadata and canonical input schema.
    #[must_use]
    pub fn base(&self) -> &BaseDefinition<ActionKey> {
        &self.base
    }

    /// Declared input ports.
    #[must_use]
    pub fn inputs(&self) -> &[InputPort] {
        &self.inputs
    }

    /// Declared output ports.
    #[must_use]
    pub fn outputs(&self) -> &[OutputPort] {
        &self.outputs
    }

    /// In-process isolation policy.
    #[must_use]
    pub const fn isolation_level(&self) -> IsolationLevel {
        self.isolation_level
    }

    /// Factory-stamped structural kind.
    #[must_use]
    pub const fn kind(&self) -> ActionKind {
        self.kind
    }

    /// Declared external-effect authority.
    #[must_use]
    pub const fn effect_contract(&self) -> &ActionEffectContract {
        &self.effect_contract
    }

    /// Per-action concurrency hint.
    #[must_use]
    pub const fn max_concurrent(&self) -> Option<NonZeroU32> {
        self.max_concurrent
    }

    /// How the parameters of older versions become those of this one.
    #[must_use]
    pub fn upgrades(&self) -> &[ParameterUpgrade] {
        &self.upgrades
    }

    /// Whether the ports of this action are conditions on the nodes behind them,
    /// see [`ActionMetadata::as_gate`].
    #[must_use]
    pub const fn is_gate(&self) -> bool {
        self.gate
    }

    /// Canonical output schema derived from the Rust output type.
    #[must_use]
    pub const fn output_schema(&self) -> &ValidSchema {
        &self.output_schema
    }

    /// Output schema with producer polarity.
    #[must_use]
    pub fn typed_output_schema(&self) -> nebula_schema::OutputSchema {
        nebula_schema::OutputSchema::new(self.output_schema.clone())
    }

    /// Validate revision compatibility with an earlier admitted definition.
    pub fn validate_compatibility(&self, previous: &Self) -> Result<(), ActionCompatibilityError> {
        nebula_metadata::validate_base_compat(&self.base, &previous.base)?;
        let same_major = self.base.version().major == previous.base.version().major;

        if same_major && self.effect_contract != previous.effect_contract {
            return Err(ActionCompatibilityError::EffectContractChangeWithoutMajorBump);
        }
        if same_major
            && (self.inputs != previous.inputs
                || self.outputs != previous.outputs
                || self.gate != previous.gate)
        {
            return Err(ActionCompatibilityError::PortsChangeWithoutMajorBump);
        }
        if same_major
            && matches!(
                self.typed_output_schema()
                    .explain_successor_of(&previous.typed_output_schema()),
                nebula_schema::Assignability::No(_)
            )
        {
            return Err(ActionCompatibilityError::OutputSchemaNarrowedWithoutMajorBump);
        }
        Ok(())
    }
}

/// Deserialized action metadata evidence awaiting explicit re-admission.
///
/// Direct serde decoding checks structure but cannot bound parser allocation.
/// Raw byte and reader callers must use the bounded constructors or an
/// externally bounded transport.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecordedActionDefinition {
    base: RecordedBaseDefinition<ActionKey>,
    inputs: Box<[InputPort]>,
    outputs: Box<[OutputPort]>,
    isolation_level: IsolationLevel,
    kind: ActionKind,
    checkpoint_policy: RecordedCheckpointPolicy,
    effect_contract: ActionEffectContract,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_concurrent: Option<NonZeroU32>,
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    upgrades: Box<[ParameterUpgrade]>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    gate: bool,
    output_schema: ValidSchema,
}

impl<'de> Deserialize<'de> for RecordedActionDefinition {
    #[tracing::instrument(name = "action.metadata.decode_recorded", skip_all)]
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            base: RecordedBaseDefinition<ActionKey>,
            inputs: Box<[InputPort]>,
            outputs: Box<[OutputPort]>,
            isolation_level: IsolationLevel,
            kind: ActionKind,
            checkpoint_policy: RecordedCheckpointPolicy,
            effect_contract: ActionEffectContract,
            #[serde(default)]
            max_concurrent: Option<NonZeroU32>,
            #[serde(default)]
            upgrades: Box<[ParameterUpgrade]>,
            #[serde(default)]
            gate: bool,
            output_schema: ValidSchema,
        }

        let fields: Fields = nebula_metadata::deserialize_metadata_object(deserializer)
            .map_err(|_| serde::de::Error::custom("invalid recorded action metadata"))?;
        let recorded = Self {
            base: fields.base,
            inputs: fields.inputs,
            outputs: fields.outputs,
            isolation_level: fields.isolation_level,
            kind: fields.kind,
            checkpoint_policy: fields.checkpoint_policy,
            effect_contract: fields.effect_contract,
            max_concurrent: fields.max_concurrent,
            upgrades: fields.upgrades,
            gate: fields.gate,
            output_schema: fields.output_schema,
        };
        nebula_metadata::check_json_record(&recorded)
            .map_err(<D::Error as serde::de::Error>::custom)?;
        Ok(recorded)
    }
}

impl RecordedActionDefinition {
    /// Decode recorded evidence within the selected whole-envelope byte limit.
    ///
    /// # Errors
    /// Returns a payload-free error for oversized input or invalid wire records.
    pub fn from_slice(
        bytes: &[u8],
        limits: nebula_metadata::MetadataDecodeLimits,
    ) -> Result<Self, nebula_metadata::MetadataDecodeError> {
        nebula_metadata::decode_json_slice(bytes, limits)
    }

    /// Read recorded evidence with bounded buffering before JSON parsing.
    ///
    /// The caller owns the reader's framing and I/O deadline.
    ///
    /// # Errors
    /// Returns a payload-free read, size, or record error.
    pub fn from_reader(
        reader: impl std::io::Read,
        limits: nebula_metadata::MetadataDecodeLimits,
    ) -> Result<Self, nebula_metadata::MetadataDecodeError> {
        nebula_metadata::decode_json_reader(reader, limits)
    }

    /// Re-admit recorded evidence only when it exactly matches a fresh definition.
    ///
    /// The returned value is cloned exclusively from `fresh_definition`; no
    /// deserialized field becomes executable metadata.
    ///
    /// # Errors
    ///
    /// Returns a typed mismatch when shared or action-specific evidence differs.
    #[tracing::instrument(name = "action.metadata.readmit_recorded", skip_all, err)]
    pub fn readmit_against(
        &self,
        fresh_definition: &ActionDefinition,
    ) -> Result<ActionDefinition, ActionReadmissionError> {
        self.base.readmit_against(&fresh_definition.base)?;
        if self.inputs.as_ref() == fresh_definition.inputs()
            && self.outputs.as_ref() == fresh_definition.outputs()
            && self.isolation_level == fresh_definition.isolation_level
            && self.kind == fresh_definition.kind
            && self.checkpoint_policy == fresh_definition.checkpoint_policy
            && self.effect_contract == fresh_definition.effect_contract
            && self.max_concurrent == fresh_definition.max_concurrent
            && self.upgrades == fresh_definition.upgrades
            && self.gate == fresh_definition.gate
            && self.output_schema == fresh_definition.output_schema
        {
            Ok(fresh_definition.clone())
        } else {
            tracing::warn!(
                error_code = "ACTION:RECORDED_METADATA_MISMATCH",
                "recorded action metadata rejected"
            );
            Err(ActionReadmissionError::DefinitionMismatch)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use nebula_core::Dependencies;
    use nebula_schema::{HasSchema, PropertyCollector, Schema, field_key};

    use super::*;
    use crate::Action;

    #[derive(Debug, serde::Deserialize)]
    struct ExampleInput {
        value: String,
    }

    impl HasSchema for ExampleInput {
        fn schema() -> Result<ValidSchema, nebula_schema::ValidationReport> {
            Schema::builder()
                .string(field_key!("value"), nebula_schema::StringBuilder::required)
                .build()
        }
    }

    #[derive(Debug, serde::Serialize)]
    struct ExampleOutput {
        result: String,
    }

    impl HasSchema for ExampleOutput {
        fn schema() -> Result<ValidSchema, nebula_schema::ValidationReport> {
            Schema::builder()
                .string(field_key!("result"), nebula_schema::StringBuilder::required)
                .build()
        }
    }

    struct ExampleAction;

    impl Action for ExampleAction {
        const KEY: &'static str = "test.example";
        type Input = ExampleInput;
        type Output = ExampleOutput;

        fn metadata() -> ActionMetadata {
            ActionMetadata::new(crate::metadata_name!("Example"), "Example action")
        }

        fn dependencies() -> &'static Dependencies {
            static DEPENDENCIES: OnceLock<Dependencies> = OnceLock::new();
            DEPENDENCIES.get_or_init(Dependencies::new)
        }
    }

    fn admitted() -> ActionDefinition {
        ExampleAction::metadata()
            .admit_for::<ExampleAction>(ActionKind::Control)
            .expect("valid definition")
    }

    #[test]
    fn admission_derives_both_schemas_and_stamps_kind() {
        let input = ExampleInput {
            value: "input".to_owned(),
        };
        assert_eq!(input.value, "input");
        let metadata = admitted();
        assert_eq!(metadata.kind(), ActionKind::Control);
        assert!(
            metadata
                .base()
                .schema()
                .properties()
                .iter()
                .any(|field| field.key().as_str() == "value")
        );
        assert!(
            metadata
                .output_schema()
                .properties()
                .iter()
                .any(|field| field.key().as_str() == "result")
        );
    }

    #[test]
    fn recorded_metadata_requires_exact_fresh_definition() {
        let fresh = admitted();
        let encoded = serde_json::to_vec(&fresh).expect("serialize admitted metadata");
        let recorded: RecordedActionDefinition =
            serde_json::from_slice(&encoded).expect("decode recorded evidence");
        assert_eq!(recorded.readmit_against(&fresh).unwrap(), fresh);

        let different =
            ActionMetadata::new(crate::metadata_name!("Example"), "Changed description")
                .admit_for::<ExampleAction>(ActionKind::Control)
                .expect("valid changed definition");
        assert!(recorded.readmit_against(&different).is_err());
    }

    #[test]
    fn admitted_wire_nests_shared_metadata_with_required_wire_version() {
        let encoded = serde_json::to_value(admitted()).expect("serialize admitted metadata");
        assert!(encoded.get("key").is_none());
        assert_eq!(encoded["base"]["metadata_wire_version"], 2);
        assert_eq!(
            encoded["base"]
                .get("key")
                .and_then(serde_json::Value::as_str),
            Some("test.example")
        );
        assert!(encoded["base"].get("schema").is_some());
        assert!(encoded.get("output_schema").is_some());
    }

    #[test]
    fn action_readmission_requires_input_and_output_policy_equality() {
        let current = admitted();
        for pointer in ["/base/schema", "/output_schema"] {
            let mut wire = serde_json::to_value(&current).unwrap();
            wire.pointer_mut(pointer)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("policy_version");
            let recorded: RecordedActionDefinition = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(&recorded).unwrap(), wire);
            assert!(recorded.readmit_against(&current).is_err());
        }
    }
}
