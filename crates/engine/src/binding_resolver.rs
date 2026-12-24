//! Authenticated resolution of authority-free executable-plan bindings.

use std::{fmt, future::Future, pin::Pin};

use nebula_error::{ActivationDiagnostic, ActivationDiagnostics};
use nebula_execution::{
    BindingContractVersion, CredentialBindingContractV2, CredentialCapability,
    ExecutionBindingEntryV2, ExecutionBindingManifestV2, ExecutionBindingSiteV2,
    ExecutionBindingTargetV2, ResourceBindingContractV2,
};
use nebula_plugin::{PlanBindingContract, PlanBindingRequirement, PlanBindingSite};
use nebula_storage_port::Scope;

/// Boxed future returned by [`ExecutionBindingResolver`].
pub type BindingResolutionFuture<'a> = Pin<
    Box<
        dyn Future<Output = Result<ExecutionBindingManifestV2, BindingResolutionError>> + Send + 'a,
    >,
>;

/// Deployment-owned resolver for authority-free plan binding selectors.
///
/// Implementations must resolve names and typed overrides under `scope`, validate
/// the selected object's exact contract, and return one manifest entry for every
/// required plan slot. The engine independently compares that manifest with the
/// immutable plan before persisting or consuming it.
///
/// A start resolves the slots of its plan, and so do an activation and a check of
/// a workflow, which keep nothing of the answer but what is wrong with it.
pub trait ExecutionBindingResolver: Send + Sync {
    /// Resolve every plan requirement under the authenticated tenant scope.
    ///
    /// Look at all of them before failing: whoever has to repair the workflow
    /// wants to see every slot at once.
    fn resolve<'a>(
        &'a self,
        scope: &'a Scope,
        requirements: &'a [PlanBindingRequirement],
    ) -> BindingResolutionFuture<'a>;
}

impl fmt::Debug for dyn ExecutionBindingResolver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ExecutionBindingResolver(..)")
    }
}

/// Why a slot of a workflow holds nothing it can run with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SlotFault {
    /// The workflow chooses nothing for the slot, and nothing of the kind has
    /// the name of the slot.
    Empty,
    /// What the workflow chooses does not exist in the workspace, or no longer.
    NotFound,
    /// The workflow chooses nothing for the slot, and several objects of the
    /// kind have its name.
    Ambiguous,
    /// What the workflow chooses does not satisfy the contract of the slot.
    Incompatible,
}

impl SlotFault {
    /// Stable code, the machine-readable rule, and what somebody can do.
    const fn describe(self) -> (&'static str, &'static str, &'static str, &'static str) {
        match self {
            Self::Empty => (
                "WORKFLOW_SLOT:EMPTY",
                "required",
                "<missing>",
                "choose one in the slot, or give one the name of the slot",
            ),
            Self::NotFound => (
                "WORKFLOW_SLOT:NOT_FOUND",
                "not_found",
                "<missing>",
                "choose one that exists in the workspace",
            ),
            Self::Ambiguous => (
                "WORKFLOW_SLOT:AMBIGUOUS",
                "ambiguous",
                "<several>",
                "choose one in the slot",
            ),
            Self::Incompatible => (
                "WORKFLOW_SLOT:INCOMPATIBLE",
                "incompatible",
                "<incompatible>",
                "choose one of the type that the slot takes",
            ),
        }
    }

    /// The fault for a person who sees the slot. `object` is a resource or a
    /// credential.
    fn message(self, object: &str) -> String {
        match self {
            Self::Empty => format!("no {object} is chosen"),
            Self::NotFound => format!("the chosen {object} does not exist"),
            Self::Ambiguous => format!("several {object}s have the name of the slot"),
            Self::Incompatible => format!("the chosen {object} does not fit the slot"),
        }
    }
}

/// A slot of a workflow that holds nothing it can run with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnfilledSlot {
    requirement: PlanBindingRequirement,
    fault: SlotFault,
}

impl UnfilledSlot {
    /// The slot that `requirement` describes, and what is wrong with it.
    #[must_use]
    pub const fn new(requirement: PlanBindingRequirement, fault: SlotFault) -> Self {
        Self { requirement, fault }
    }

    /// What the slot needs.
    #[must_use]
    pub const fn requirement(&self) -> &PlanBindingRequirement {
        &self.requirement
    }

    /// What is wrong with it.
    #[must_use]
    pub const fn fault(&self) -> SlotFault {
        self.fault
    }

    /// The slot as an activation reports it: its place in the workflow, the type
    /// it takes and what to do. What the workflow chooses is left out.
    fn diagnostic(&self) -> Option<ActivationDiagnostic> {
        let (object, wanted) = match self.requirement.contract() {
            PlanBindingContract::Resource { key, .. } => ("resource", key.to_string()),
            PlanBindingContract::Credential { key, .. } => ("credential", key.to_string()),
            _ => ("object", "<unsupported-variant>".to_owned()),
        };
        let (code, rule, found, remediation) = self.fault.describe();
        let place = self.requirement.pointer();
        ActivationDiagnostic::new(code, place, wanted, found, remediation)
            .map(|diagnostic| diagnostic.with_rule(rule, self.fault.message(object)))
    }
}

/// Every slot of a workflow that holds nothing it can run with: one at least.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnfilledSlots(Vec<UnfilledSlot>);

impl UnfilledSlots {
    /// `None` when every slot is filled.
    #[must_use]
    pub fn new(slots: Vec<UnfilledSlot>) -> Option<Self> {
        (!slots.is_empty()).then_some(Self(slots))
    }

    /// The slots, in the order in which they were looked at.
    #[must_use]
    pub fn as_slice(&self) -> &[UnfilledSlot] {
        &self.0
    }
}

impl ActivationDiagnostics for UnfilledSlots {
    fn activation_diagnostics(&self) -> Vec<ActivationDiagnostic> {
        nebula_error::canonical_diagnostics(
            self.0.iter().filter_map(UnfilledSlot::diagnostic).collect(),
        )
    }
}

/// Secret-free failures from authenticated binding selection.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BindingResolutionError {
    /// Slots of the workflow hold nothing they can run with. All of them.
    #[error("slots of the workflow hold nothing they can run with")]
    Unfilled(UnfilledSlots),
    /// The binding backend could not complete the lookup.
    #[error("workflow binding resolution is unavailable")]
    Unavailable,
    /// The resolver returned a malformed or incomplete manifest.
    #[error("workflow binding resolution returned an invalid manifest")]
    InvalidManifest,
}

/// Fill the slots of a workflow, and make sure that the answer fits them.
pub(crate) async fn fill_slots(
    resolver: &dyn ExecutionBindingResolver,
    scope: &Scope,
    requirements: &[PlanBindingRequirement],
) -> Result<ExecutionBindingManifestV2, BindingResolutionError> {
    let manifest = resolver.resolve(scope, requirements).await?;
    validate_manifest(requirements, &manifest)?;
    Ok(manifest)
}

pub(crate) fn validate_manifest(
    requirements: &[PlanBindingRequirement],
    manifest: &ExecutionBindingManifestV2,
) -> Result<(), BindingResolutionError> {
    if manifest.entries().iter().any(|entry| {
        !requirements
            .iter()
            .any(|requirement| entry_matches(entry, requirement))
    }) || requirements.iter().any(|requirement| {
        requirement.required()
            && !manifest
                .entries()
                .iter()
                .any(|entry| entry_matches(entry, requirement))
    }) {
        return Err(BindingResolutionError::InvalidManifest);
    }
    Ok(())
}

/// What an execution has bound, under a plan of another build: the same objects
/// in the same slots, with the contracts that `requirements` ask for.
///
/// Nothing is chosen here. A slot that the plan does not have is left out, and
/// one that is new in it stays empty; [`validate_manifest`] and
/// `ExecutablePlanRevision::check_continuation_of` say whether that is allowed.
pub(crate) fn carry_manifest(
    requirements: &[PlanBindingRequirement],
    manifest: Option<&ExecutionBindingManifestV2>,
) -> Result<ExecutionBindingManifestV2, BindingResolutionError> {
    let invalid = |_| BindingResolutionError::InvalidManifest;
    let mut entries = Vec::new();
    for entry in manifest
        .into_iter()
        .flat_map(ExecutionBindingManifestV2::entries)
    {
        let Some(requirement) = requirements.iter().find(|requirement| {
            requirement.slot_key() == entry.slot_key()
                && site_matches(entry.site(), requirement.site())
        }) else {
            continue;
        };
        let version = |version: &semver::Version| {
            BindingContractVersion::parse(&version.to_string()).map_err(invalid)
        };
        let target = match (entry.target(), requirement.contract()) {
            (
                ExecutionBindingTargetV2::Credential { credential_id, .. },
                PlanBindingContract::Credential {
                    key,
                    version: now,
                    required_capabilities,
                    ..
                },
            ) => ExecutionBindingTargetV2::Credential {
                credential_id: *credential_id,
                contract: CredentialBindingContractV2::new(
                    key.clone(),
                    version(now)?,
                    credential_capabilities(*required_capabilities),
                ),
            },
            (
                ExecutionBindingTargetV2::Resource { resource_id, .. },
                PlanBindingContract::Resource {
                    key, version: now, ..
                },
            ) => ExecutionBindingTargetV2::Resource {
                resource_id: *resource_id,
                contract: ResourceBindingContractV2::new(key.clone(), version(now)?),
            },
            _ => return Err(BindingResolutionError::InvalidManifest),
        };
        entries.push(
            ExecutionBindingEntryV2::new(entry.site().clone(), entry.slot_key(), target)
                .map_err(invalid)?,
        );
    }
    ExecutionBindingManifestV2::new(entries).map_err(invalid)
}

fn entry_matches(entry: &ExecutionBindingEntryV2, requirement: &PlanBindingRequirement) -> bool {
    if entry.slot_key() != requirement.slot_key() || !site_matches(entry.site(), requirement.site())
    {
        return false;
    }
    match (entry.target(), requirement.contract()) {
        (
            ExecutionBindingTargetV2::Credential { contract, .. },
            PlanBindingContract::Credential {
                key,
                version,
                required_capabilities,
                ..
            },
        ) => {
            contract.key() == key
                && contract.version().as_str() == version.to_string()
                && contract
                    .required_capabilities()
                    .iter()
                    .copied()
                    .eq(credential_capabilities(*required_capabilities))
        },
        (
            ExecutionBindingTargetV2::Resource { contract, .. },
            PlanBindingContract::Resource { key, version, .. },
        ) => contract.key() == key && contract.version().as_str() == version.to_string(),
        _ => false,
    }
}

fn site_matches(left: &ExecutionBindingSiteV2, right: &PlanBindingSite) -> bool {
    matches!(
        (left, right),
        (ExecutionBindingSiteV2::Node(left), PlanBindingSite::Node(right))
            | (ExecutionBindingSiteV2::Trigger(left), PlanBindingSite::Trigger(right))
            if left == right
    )
}

fn credential_capabilities(
    capabilities: nebula_credential::Capabilities,
) -> impl Iterator<Item = CredentialCapability> {
    [
        (
            nebula_credential::Capabilities::INTERACTIVE,
            CredentialCapability::Interactive,
        ),
        (
            nebula_credential::Capabilities::REFRESHABLE,
            CredentialCapability::Refreshable,
        ),
        (
            nebula_credential::Capabilities::REVOCABLE,
            CredentialCapability::Revocable,
        ),
        (
            nebula_credential::Capabilities::TESTABLE,
            CredentialCapability::Testable,
        ),
    ]
    .into_iter()
    .filter_map(move |(flag, capability)| capabilities.contains(flag).then_some(capability))
}
