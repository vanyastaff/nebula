//! When a plan compiled on one build may take the place of the plan that was
//! activated on another.

use std::collections::{BTreeMap, BTreeSet};

use nebula_core::{ActionKey, NodeKey};
use nebula_error::ActivationDiagnostic;
use nebula_schema::{Assignability, OutputSchema, Property, RequiredMode};
use semver::Version;

use crate::{
    compiler::JsonPointer,
    plan::{
        ExecutablePlanRevision, RecordedActionV1, RecordedBindingContractV1,
        RecordedBindingSelectorProvenanceV1, RecordedBindingSiteV1, RecordedBindingV1,
        RecordedExecutablePlanRevisionV1, RecordedGraphContentV1, RecordedSchemaV1,
        RecordedSemverV1, RecordedSlotV1,
    },
};

/// The workflow fits this build, but a component of it no longer promises what
/// it promised when the workflow was activated or its execution started.
#[derive(Debug, Clone, thiserror::Error)]
#[error("a component of the workflow is not the same on this build")]
pub struct PlanSuccessionError {
    diagnostics: Box<[ActivationDiagnostic]>,
}

impl PlanSuccessionError {
    /// One entry for every changed component and place in the workflow, sorted.
    #[must_use]
    pub fn diagnostics(&self) -> &[ActivationDiagnostic] {
        &self.diagnostics
    }
}

impl nebula_error::ActivationDiagnostics for PlanSuccessionError {
    fn activation_diagnostics(&self) -> Vec<ActivationDiagnostic> {
        self.diagnostics.to_vec()
    }
}

impl nebula_error::Classify for PlanSuccessionError {
    fn category(&self) -> nebula_error::ErrorCategory {
        nebula_error::ErrorCategory::Validation
    }

    fn code(&self) -> nebula_error::ErrorCode {
        nebula_error::ErrorCode::new("PLUGIN_PLAN_SUCCESSION:COMPONENT_CHANGED")
    }
}

impl ExecutablePlanRevision {
    /// Check that nobody has to look at the workflow before this plan takes
    /// the place of `activated`, the plan of the same workflow version on
    /// another build.
    ///
    /// Compilation has proved that the workflow fits the components of this
    /// build. It cannot see that a component now does something else. A
    /// component says that with a new major version, or before 1.0 with a new
    /// minor one, so every action, resource and credential that the workflow
    /// depends on has to be of the same version line. A credential that only an
    /// optional slot of a resource takes is not compared: the plan lists all of
    /// them and does not know which one the resource uses, if any.
    ///
    /// Some changes count without a new version too, because they alter a run
    /// without a word, and a component may not make them in one version line:
    ///
    /// - other effects of an action;
    /// - an action that is a gate now or is none any more
    ///   ([`ActionMetadata::as_gate`](nebula_action::ActionMetadata::as_gate)):
    ///   it decides which nodes run after a refusal;
    /// - an output that the activated action did not have, whose results no
    ///   connection of the workflow takes;
    /// - a newer action whose result has lost a field, may now lack one or has
    ///   changed its form: compilation does not know which part of a result an
    ///   expression reads;
    /// - a slot of a node or trigger that is gone or takes another resource or
    ///   credential, and one that may now stay empty or now has to be filled,
    ///   if the workflow does not name what fills it;
    /// - another way to authenticate of a credential.
    ///
    /// Everything else is left to the version. An ordinary minor release
    /// changes the input form of an action, and only its author knows whether
    /// that matters.
    ///
    /// A component may well be of an older version than in `activated`: that
    /// is a rollback of the build, and compilation refuses what the older
    /// component does not know.
    ///
    /// # Errors
    ///
    /// Returns [`PlanSuccessionError`] with every component that changed.
    pub fn check_successor_of(&self, activated: &Self) -> Result<(), PlanSuccessionError> {
        let before = &activated.recorded().content;
        let after = &self.recorded().content;
        let mut changes = Vec::new();
        let used = DependedOn::by(before);

        for old in &before.actions {
            let Some(new) = after.actions.iter().find(|new| new.key == old.key) else {
                continue;
            };
            if let Some(change) = action_change(old, new) {
                changes.extend(
                    action_sites(before, old).map(|site| ("ACTION_CHANGED", site, change.clone())),
                );
            }
        }
        for old in before
            .resources
            .iter()
            .filter(|old| used.resources.contains(old.key.as_str()))
        {
            let Some(new) = after.resources.iter().find(|new| new.key == old.key) else {
                continue;
            };
            if let Some(change) = version_change(&old.version, &new.version) {
                changes.push(("RESOURCE_CHANGED", component("resources", &old.key), change));
            }
        }
        for old in before
            .credentials
            .iter()
            .filter(|old| used.credentials.contains(old.key.as_str()))
        {
            let Some(new) = after.credentials.iter().find(|new| new.key == old.key) else {
                continue;
            };
            let change = version_change(&old.version, &new.version).or_else(|| {
                (new.pattern != old.pattern).then(|| {
                    Change::new(
                        "<authentication-of-the-activated-credential>",
                        "<other-authentication>",
                    )
                })
            });
            if let Some(change) = change {
                changes.push((
                    "CREDENTIAL_CHANGED",
                    component("credentials", &old.key),
                    change,
                ));
            }
        }
        changes.extend(
            slot_changes(activated.recorded(), self.recorded())
                .into_iter()
                .map(|(place, change)| ("SLOT_CHANGED", place, change)),
        );

        if changes.is_empty() {
            return Ok(());
        }
        let diagnostics = changes
            .into_iter()
            .filter_map(|(reason, place, change)| change.at(place, reason))
            .collect();
        Err(PlanSuccessionError {
            diagnostics: nebula_error::canonical_diagnostics(diagnostics).into_boxed_slice(),
        })
    }
}

/// How far an execution has come under the plan that it runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecutionProgress {
    begun: BTreeSet<NodeKey>,
    filled: BTreeSet<(NodeKey, String)>,
}

impl ExecutionProgress {
    /// `begun` are the unfinished nodes that have recorded a call or a step.
    /// One that waits for a timer or a signal is not among them: its action has
    /// run, and what is left does not call it again. `filled` are the slots of
    /// unfinished nodes that hold a resource or credential.
    #[must_use]
    pub const fn new(begun: BTreeSet<NodeKey>, filled: BTreeSet<(NodeKey, String)>) -> Self {
        Self { begun, filled }
    }
}

impl ExecutablePlanRevision {
    /// The nodes that under this plan run another version of their action, or
    /// call another version of a resource, than under `current`, the plan of
    /// the same workflow version on another build. The action is as `current`
    /// runs it.
    #[must_use]
    pub fn nodes_changed_since(&self, current: &Self) -> BTreeMap<NodeKey, (ActionKey, Version)> {
        let nodes = current.recorded().content.nodes.iter();
        nodes
            .filter(|old| {
                let changes = version_changes(&old.id, current.recorded(), self.recorded());
                !changes.is_empty()
            })
            .filter_map(|old| {
                let version = Version::try_from(&old.action_version).ok()?;
                Some((
                    old.id.parse().ok()?,
                    (old.action_key.parse().ok()?, version),
                ))
            })
            .collect()
    }

    /// Check that an execution can go on under this plan after `current`, the
    /// plan of the same workflow version on another build.
    ///
    /// All that [`check_successor_of`](Self::check_successor_of) asks for is
    /// needed here too. An execution adds what it has already done:
    ///
    /// - a node that has recorded a call or a step goes on in the very same
    ///   version of its action, with the same version of its resources. The
    ///   record is of these versions, and the node could not tell any more what
    ///   it has done;
    /// - a slot that holds something is still there. An older action may not
    ///   know it, and would go on without the credential that the node had.
    ///
    /// # Errors
    ///
    /// Returns [`PlanSuccessionError`] with every place that keeps the
    /// execution from going on.
    pub fn check_continuation_of(
        &self,
        current: &Self,
        progress: &ExecutionProgress,
    ) -> Result<(), PlanSuccessionError> {
        let mut diagnostics = match self.check_successor_of(current) {
            Ok(()) => Vec::new(),
            Err(changed) => changed.diagnostics.into_vec(),
        };
        let before = current.recorded();
        let after = self.recorded();
        let begun = progress.begun.iter().flat_map(|node| {
            version_changes(node.as_str(), before, after)
                .into_iter()
                .filter_map(|(place, change)| {
                    ActivationDiagnostic::new(
                        "PLUGIN_PLAN_SUCCESSION:NODE_IN_PROGRESS",
                        place.into_string(),
                        change.expected,
                        change.actual,
                        "let the build that began the node finish it",
                    )
                })
        });
        let lost = before.bindings.iter().filter_map(|old| {
            let RecordedBindingSiteV1::Node(node) = &old.site else {
                return None;
            };
            let is_filled = progress
                .filled
                .iter()
                .any(|(site, key)| site.as_str() == node && *key == old.slot_key);
            (is_filled && counterpart(old, after).is_none())
                .then(|| Change::new(takes(old), "<no-such-slot>").at(slot(old), "SLOT_CHANGED"))?
        });
        for place in begun.chain(lost) {
            // A new version line or a lost required slot has been named already.
            if diagnostics.iter().all(|known| known.path() != place.path()) {
                diagnostics.push(place);
            }
        }
        if diagnostics.is_empty() {
            return Ok(());
        }
        Err(PlanSuccessionError {
            diagnostics: nebula_error::canonical_diagnostics(diagnostics).into_boxed_slice(),
        })
    }
}

/// What the activated plan had and what this build has instead.
#[derive(Clone)]
struct Change {
    expected: String,
    actual: String,
}

impl Change {
    fn new(expected: impl Into<String>, actual: impl Into<String>) -> Self {
        Self {
            expected: expected.into(),
            actual: actual.into(),
        }
    }

    fn at(self, place: JsonPointer, reason: &str) -> Option<ActivationDiagnostic> {
        let remediation = if reason == "ACTION_CHANGED" {
            "move the node to this version if it is listed as outdated, check it and activate the workflow again"
        } else {
            "check what changed in the component and activate the workflow again"
        };
        ActivationDiagnostic::new(
            format!("PLUGIN_PLAN_SUCCESSION:{reason}"),
            place.into_string(),
            self.expected,
            self.actual,
            remediation,
        )
    }
}

/// Where the calls of a node are to another version: of its action, and of the
/// resources in its slots.
fn version_changes(
    node: &str,
    before: &RecordedExecutablePlanRevisionV1,
    after: &RecordedExecutablePlanRevisionV1,
) -> Vec<(JsonPointer, Change)> {
    let of = |plan: &RecordedExecutablePlanRevisionV1| {
        let mut nodes = plan.content.nodes.iter();
        let node = nodes.find(|it| it.id == node)?;
        Some(node.action_version.clone())
    };
    let action = of(before)
        .zip(of(after))
        .filter(|(old, new)| new != old)
        .map(|(old, new)| {
            let place = JsonPointer::root("nodes").child(node).child("action_key");
            (place, Change::new(version_name(&old), version_name(&new)))
        });
    let resources = before
        .bindings
        .iter()
        .filter(|old| matches!(&old.site, RecordedBindingSiteV1::Node(site) if site == node))
        .filter_map(|old| {
            let new = counterpart(old, after)?;
            let (old_version, new_version) = (resource_version(old)?, resource_version(new)?);
            (new_version != old_version).then(|| {
                let name = |slot, version| format!("{} {}", takes(slot), version_name(version));
                (
                    slot(old),
                    Change::new(name(old, old_version), name(new, new_version)),
                )
            })
        });
    action.into_iter().chain(resources).collect()
}

const fn resource_version(binding: &RecordedBindingV1) -> Option<&RecordedSemverV1> {
    match &binding.contract {
        RecordedBindingContractV1::Resource { version, .. } => Some(version),
        RecordedBindingContractV1::Credential { .. } => None,
    }
}

fn version_change(old: &RecordedSemverV1, new: &RecordedSemverV1) -> Option<Change> {
    (old.line() != new.line()).then(|| Change::new(old.line().to_string(), version_name(new)))
}

fn version_name(version: &RecordedSemverV1) -> String {
    Version::try_from(version).map_or_else(
        |_| "<invalid-version>".to_owned(),
        |version| version.to_string(),
    )
}

fn action_change(old: &RecordedActionV1, new: &RecordedActionV1) -> Option<Change> {
    if let Some(change) = version_change(&old.version, &new.version) {
        return Some(change);
    }
    if new.effect_contract != old.effect_contract {
        return Some(Change::new(
            "<effects-of-the-activated-action>",
            "<other-effects>",
        ));
    }
    if new.gate != old.gate {
        return Some(if old.gate {
            Change::new("<gate>", "<no-gate>")
        } else {
            Change::new("<no-gate>", "<gate>")
        });
    }
    if new.outputs.iter().any(|port| !old.outputs.contains(port)) {
        return Some(Change::new(
            "<outputs-of-the-activated-action>",
            "<another-output>",
        ));
    }
    // An older action may well return less: whoever wrote it could not know
    // what a later version adds.
    if !is_older(&new.version, &old.version)
        && is_result_changed(&old.output_schema, &new.output_schema)
    {
        return Some(Change::new(
            "<result-of-the-activated-action>",
            "<a-changed-result>",
        ));
    }
    None
}

/// Whether `version` comes before `other` in the same version line.
fn is_older(version: &RecordedSemverV1, other: &RecordedSemverV1) -> bool {
    (version.major, version.minor, version.patch) < (other.major, other.minor, other.patch)
}

/// Whether an expression that reads the old result may fail on the new one.
fn is_result_changed(old: &RecordedSchemaV1, new: &RecordedSchemaV1) -> bool {
    matches!(
        OutputSchema::new(new.schema.clone())
            .explain_successor_of(&OutputSchema::new(old.schema.clone())),
        Assignability::No(_)
    ) || may_lack_a_field(old.schema.properties(), new.schema.properties())
}

/// Whether a field is gone, or no longer always there.
///
/// Neither is a conflict for a consumer that a connection hands the whole
/// result: it says itself which fields it needs.
fn may_lack_a_field(old: &[Property], new: &[Property]) -> bool {
    let is_always_there = |field: &Property| matches!(field.required(), RequiredMode::Always);
    old.iter()
        .filter(|field| !matches!(field, Property::Notice(_)))
        .any(|old| {
            new.iter()
                .find(|new| new.key() == old.key())
                .is_none_or(|new| {
                    (is_always_there(old) && !is_always_there(new))
                        || may_lack_an_inner_field(old, new)
                })
        })
}

fn may_lack_an_inner_field(old: &Property, new: &Property) -> bool {
    match (old, new) {
        (Property::Object(old), Property::Object(new)) => {
            may_lack_a_field(&old.fields, &new.fields)
        },
        (Property::List(old), Property::List(new)) => match (&old.item, &new.item) {
            (Some(old), Some(new)) => may_lack_an_inner_field(old, new),
            _ => false,
        },
        (Property::Mode(old), Property::Mode(new)) => old.variants.iter().any(|old| {
            new.variants
                .iter()
                .any(|new| new.key == old.key && may_lack_an_inner_field(&old.field, &new.field))
        }),
        // Now any JSON, which promises no field.
        (Property::Object(old), Property::Json(_) | Property::Dynamic(_)) => {
            may_lack_a_field(&old.fields, &[])
        },
        _ => false,
    }
}

/// The resources and credentials that the workflow depends on.
#[derive(Default)]
struct DependedOn<'a> {
    resources: BTreeSet<&'a str>,
    credentials: BTreeSet<&'a str>,
}

impl<'a> DependedOn<'a> {
    fn by(content: &'a RecordedGraphContentV1) -> Self {
        let mut found = Self::default();
        let mut waiting: Vec<_> = content
            .actions
            .iter()
            .map(|action| (&action.dependencies, true))
            .collect();
        while let Some((dependencies, with_optional)) = waiting.pop() {
            let mut resources: Vec<&str> = Vec::new();
            let counts = |required: bool| required || with_optional;
            for dependency in dependencies
                .resources
                .iter()
                .filter(|it| counts(it.required))
            {
                resources.push(&dependency.key);
            }
            for dependency in dependencies
                .credentials
                .iter()
                .filter(|it| counts(it.required))
            {
                found.credentials.insert(&dependency.key);
            }
            for slot in &dependencies.slots {
                match slot {
                    RecordedSlotV1::Resource {
                        contract_key,
                        required,
                        ..
                    } if counts(*required) => resources.push(contract_key),
                    RecordedSlotV1::Credential {
                        contract_key,
                        required,
                        ..
                    } if counts(*required) => {
                        found.credentials.insert(contract_key);
                    },
                    _ => {},
                }
            }
            for key in resources {
                if found.resources.insert(key)
                    && let Some(resource) = content.resources.iter().find(|it| it.key == key)
                {
                    waiting.push((&resource.dependencies, false));
                }
            }
        }
        found
    }
}

fn slot_changes(
    before: &RecordedExecutablePlanRevisionV1,
    after: &RecordedExecutablePlanRevisionV1,
) -> Vec<(JsonPointer, Change)> {
    let gone_or_other = before.bindings.iter().filter_map(|old| {
        let change = match counterpart(old, after) {
            Some(new) => slot_change(old, new),
            // An older action does not know the optional slots of a later one,
            // and the workflow does not name them, or it would not have
            // compiled.
            None if !old.required
                && is_action_older(&old.site, &before.content, &after.content) =>
            {
                None
            },
            None => Some(Change::new(takes(old), "<no-such-slot>")),
        };
        change.map(|change| (slot(old), change))
    });
    let new_need = after
        .bindings
        .iter()
        .filter(|new| new.required && counterpart(new, before).is_none())
        .map(|new| {
            let change = Change::new("<no-such-slot>", "<required-slot>");
            (slot(new), change)
        });
    gone_or_other.chain(new_need).collect()
}

/// The same slot of the same node or trigger in another plan.
fn counterpart<'a>(
    binding: &RecordedBindingV1,
    plan: &'a RecordedExecutablePlanRevisionV1,
) -> Option<&'a RecordedBindingV1> {
    plan.bindings
        .iter()
        .find(|it| it.site == binding.site && it.slot_key == binding.slot_key)
}

/// What a slot takes, for a person.
fn takes(binding: &RecordedBindingV1) -> String {
    match &binding.contract {
        RecordedBindingContractV1::Resource { key, .. } => format!("resource {key}"),
        RecordedBindingContractV1::Credential { key, .. } => format!("credential {key}"),
    }
}

fn slot_change(old: &RecordedBindingV1, new: &RecordedBindingV1) -> Option<Change> {
    let (expected, actual) = (takes(old), takes(new));
    if actual != expected {
        return Some(Change::new(expected, actual));
    }
    // A slot that the workflow fills by name never stays empty.
    let is_named =
        new.selector_provenance != Some(RecordedBindingSelectorProvenanceV1::DefaultName);
    if is_named || new.required == old.required {
        return None;
    }
    let need = |required| {
        if required {
            "<required-slot>"
        } else {
            "<optional-slot>"
        }
    };
    Some(Change::new(need(old.required), need(new.required)))
}

/// Whether the action of a node or trigger is of an older version than in the
/// activated plan.
fn is_action_older(
    site: &RecordedBindingSiteV1,
    before: &RecordedGraphContentV1,
    after: &RecordedGraphContentV1,
) -> bool {
    let version = |content: &RecordedGraphContentV1| {
        let key = match site {
            RecordedBindingSiteV1::Node(id) => content
                .nodes
                .iter()
                .find(|node| node.id == *id)
                .map(|node| node.action_key.clone()),
            RecordedBindingSiteV1::Trigger(id) => content
                .triggers
                .iter()
                .find(|trigger| trigger.id == *id)
                .map(|trigger| trigger.action_key.clone()),
        }?;
        content
            .actions
            .iter()
            .find(|action| action.key == key)
            .map(|action| action.version.clone())
    };
    match (version(before), version(after)) {
        (Some(before), Some(after)) => is_older(&after, &before),
        _ => false,
    }
}

/// The nodes and triggers of the workflow that use `action`.
fn action_sites<'a>(
    content: &'a RecordedGraphContentV1,
    action: &'a RecordedActionV1,
) -> impl Iterator<Item = JsonPointer> + 'a {
    let nodes = content
        .nodes
        .iter()
        .filter(|node| node.action_key == action.key)
        .map(|node| JsonPointer::root("nodes").child(&node.id));
    let triggers = content
        .triggers
        .iter()
        .filter(|trigger| trigger.action_key == action.key)
        .map(|trigger| JsonPointer::root("trigger_bindings").child(&trigger.id));
    nodes.chain(triggers).map(|site| site.child("action_key"))
}

/// The address that compilation gives a component of the workflow.
fn component(kind: &str, key: &str) -> JsonPointer {
    JsonPointer::root("components").child(kind).child(key)
}

/// The address that compilation gives a slot of a node or trigger.
fn slot(binding: &RecordedBindingV1) -> JsonPointer {
    match &binding.site {
        RecordedBindingSiteV1::Node(id) => {
            JsonPointer::root("nodes").child(id).child("slot_bindings")
        },
        RecordedBindingSiteV1::Trigger(id) => JsonPointer::root("trigger_bindings")
            .child(id)
            .child("bindings"),
    }
    .child(&binding.slot_key)
}
