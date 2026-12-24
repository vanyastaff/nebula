//! Production resolution of authority-free executable-plan bindings.

use std::{collections::HashMap, fmt, sync::Arc};

use nebula_core::{CredentialId, ResourceId};
use nebula_credential::{Capabilities, CredentialHead, CredentialService, CredentialServiceError};
use nebula_engine::{
    BindingResolutionError, BindingResolutionFuture, ExecutionBindingResolver, SlotFault,
    UnfilledSlot, UnfilledSlots,
};
use nebula_execution::{
    BindingContractVersion, CredentialBindingContractV2, CredentialCapability,
    ExecutionBindingEntryV2, ExecutionBindingManifestV2, ExecutionBindingSiteV2,
    ExecutionBindingTargetV2, ResourceBindingContractV2,
};
use nebula_plugin::{
    FrozenPluginRegistry, PlanBindingContract, PlanBindingRequirement,
    PlanBindingSelectorProvenance, PlanBindingSite,
};
use nebula_storage_port::{Scope, StorageError, dto::ResourceRow, store::ResourceStore};

/// Deployment-owned resolver backed by tenant-scoped management stores.
pub(crate) struct ServerExecutionBindingResolver {
    credentials: Arc<CredentialService>,
    resources: Arc<dyn ResourceStore>,
    registry: Arc<FrozenPluginRegistry>,
}

impl ServerExecutionBindingResolver {
    pub(crate) fn new(
        credentials: Arc<CredentialService>,
        resources: Arc<dyn ResourceStore>,
        registry: Arc<FrozenPluginRegistry>,
    ) -> Self {
        Self {
            credentials,
            resources,
            registry,
        }
    }

    #[tracing::instrument(
        name = "execution_bindings.resolve",
        skip_all,
        fields(
            binding_count = requirements.len(),
            unfilled_count = tracing::field::Empty,
            outcome = tracing::field::Empty,
        )
    )]
    async fn resolve_all(
        &self,
        scope: &Scope,
        requirements: &[PlanBindingRequirement],
    ) -> Result<ExecutionBindingManifestV2, BindingResolutionError> {
        let result = self.fill(scope, requirements).await;
        let span = tracing::Span::current();
        match &result {
            Ok(_) => span.record("outcome", "resolved"),
            Err(BindingResolutionError::Unfilled(slots)) => {
                span.record("unfilled_count", slots.as_slice().len());
                span.record("outcome", "unfilled")
            },
            Err(BindingResolutionError::Unavailable) => span.record("outcome", "unavailable"),
            Err(_) => span.record("outcome", "rejected"),
        };
        result
    }

    async fn fill(
        &self,
        scope: &Scope,
        requirements: &[PlanBindingRequirement],
    ) -> Result<ExecutionBindingManifestV2, BindingResolutionError> {
        let mut shelves = Shelves::default();
        let mut entries = Vec::with_capacity(requirements.len());
        let mut unfilled = Vec::new();
        for requirement in requirements {
            match self.fill_one(&mut shelves, scope, requirement).await? {
                Ok(entry) => entries.push(entry),
                Err(fault) if may_stay_unbound(requirement.required(), fault) => {},
                Err(fault) => unfilled.push(UnfilledSlot::new(requirement.clone(), fault)),
            }
        }
        match UnfilledSlots::new(unfilled) {
            Some(unfilled) => Err(BindingResolutionError::Unfilled(unfilled)),
            None => ExecutionBindingManifestV2::new(entries)
                .map_err(|_| BindingResolutionError::InvalidManifest),
        }
    }

    async fn fill_one(
        &self,
        shelves: &mut Shelves,
        scope: &Scope,
        requirement: &PlanBindingRequirement,
    ) -> Result<Result<ExecutionBindingEntryV2, SlotFault>, BindingResolutionError> {
        let selector = requirement.selector();
        let provenance = requirement.selector_provenance();
        let target = match requirement.contract() {
            PlanBindingContract::Credential {
                key,
                version,
                required_capabilities,
                ..
            } => {
                let found = shelves
                    .credentials
                    .find(
                        key.as_str(),
                        selector,
                        choice(
                            provenance,
                            PlanBindingSelectorProvenance::CredentialIdOverride,
                        )?,
                        self.all_credentials(scope),
                        self.credential(scope, selector),
                    )
                    .await?;
                let id = match found {
                    Ok(id) => id,
                    Err(fault) => return Ok(Err(fault)),
                };
                let fits = self.registry.resolve_credential(key).is_some_and(|it| {
                    it.definition()
                        .is_ok_and(|definition| definition.base().version() == version)
                        && it.capabilities().contains(*required_capabilities)
                });
                if !fits {
                    return Ok(Err(SlotFault::Incompatible));
                }
                ExecutionBindingTargetV2::Credential {
                    credential_id: CredentialId::parse(&id)
                        .map_err(|_| BindingResolutionError::InvalidManifest)?,
                    contract: CredentialBindingContractV2::new(
                        key.clone(),
                        BindingContractVersion::parse(&version.to_string())
                            .map_err(|_| BindingResolutionError::InvalidManifest)?,
                        credential_capabilities(*required_capabilities),
                    ),
                }
            },
            PlanBindingContract::Resource { key, version, .. } => {
                let found = shelves
                    .resources
                    .find(
                        key.as_str(),
                        selector,
                        choice(
                            provenance,
                            PlanBindingSelectorProvenance::ResourceIdOverride,
                        )?,
                        self.all_resources(scope),
                        self.resource(scope, selector),
                    )
                    .await?;
                let id = match found {
                    Ok(id) => id,
                    Err(fault) => return Ok(Err(fault)),
                };
                let fits = self.registry.resolve_resource(key).is_some_and(|it| {
                    it.definition()
                        .is_ok_and(|definition| definition.base().version() == version)
                });
                if !fits {
                    return Ok(Err(SlotFault::Incompatible));
                }
                ExecutionBindingTargetV2::Resource {
                    resource_id: ResourceId::parse(&id)
                        .map_err(|_| BindingResolutionError::InvalidManifest)?,
                    contract: ResourceBindingContractV2::new(
                        key.clone(),
                        BindingContractVersion::parse(&version.to_string())
                            .map_err(|_| BindingResolutionError::InvalidManifest)?,
                    ),
                }
            },
            _ => return Err(BindingResolutionError::InvalidManifest),
        };

        ExecutionBindingEntryV2::new(
            binding_site(requirement.site())?,
            requirement.slot_key(),
            target,
        )
        .map(Ok)
        .map_err(|_| BindingResolutionError::InvalidManifest)
    }

    async fn all_credentials(
        &self,
        scope: &Scope,
    ) -> Result<Vec<Candidate>, BindingResolutionError> {
        let owner = nebula_credential::TenantScope::from_scope(scope);
        match self.credentials.list(&owner).await {
            Ok(heads) => Ok(heads.into_iter().map(Candidate::from).collect()),
            Err(_) => Err(BindingResolutionError::Unavailable),
        }
    }

    async fn credential(
        &self,
        scope: &Scope,
        id: &str,
    ) -> Result<Option<Candidate>, BindingResolutionError> {
        let owner = nebula_credential::TenantScope::from_scope(scope);
        match self.credentials.get(&owner, id).await {
            Ok(head) => Ok(Some(head.into())),
            Err(
                CredentialServiceError::NotFound { .. }
                | CredentialServiceError::ScopeViolation { .. },
            ) => Ok(None),
            Err(_) => Err(BindingResolutionError::Unavailable),
        }
    }

    async fn all_resources(&self, scope: &Scope) -> Result<Vec<Candidate>, BindingResolutionError> {
        match self.resources.list(scope).await {
            Ok(rows) => Ok(rows
                .into_iter()
                .filter(|row| resource_is_visible(row, scope))
                .map(Candidate::from)
                .collect()),
            Err(_) => Err(BindingResolutionError::Unavailable),
        }
    }

    async fn resource(
        &self,
        scope: &Scope,
        id: &str,
    ) -> Result<Option<Candidate>, BindingResolutionError> {
        let Ok(id) = ResourceId::parse(id) else {
            return Ok(None);
        };
        match self.resources.get(scope, &id.to_string()).await {
            Ok(row) => Ok(row
                .filter(|row| resource_is_visible(row, scope))
                .map(Candidate::from)),
            Err(StorageError::NotFound { .. } | StorageError::ScopeViolation { .. }) => Ok(None),
            Err(_) => Err(BindingResolutionError::Unavailable),
        }
    }
}

#[derive(Default)]
struct Shelves {
    credentials: Shelf,
    resources: Shelf,
}

/// The credentials of a workspace, or its resources, as far as one call has read
/// them. The nodes of a workflow often share a connection, and it is read once for
/// all of them.
#[derive(Default)]
struct Shelf {
    all: Option<Vec<Candidate>>,
    by_id: HashMap<String, Option<Candidate>>,
}

/// A credential or a resource that a slot may take.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    id: String,
    kind: String,
    names: Vec<String>,
}

impl Shelf {
    /// The id of what a slot for `kind` holds. `all` and `one` are the reads this
    /// may need: everything there is, and what `selector` identifies.
    async fn find(
        &mut self,
        kind: &str,
        selector: &str,
        choice: Choice,
        all: impl Future<Output = Result<Vec<Candidate>, BindingResolutionError>>,
        one: impl Future<Output = Result<Option<Candidate>, BindingResolutionError>>,
    ) -> Result<Result<String, SlotFault>, BindingResolutionError> {
        match choice {
            Choice::Name => {
                let all = match &mut self.all {
                    Some(all) => all,
                    unread => unread.insert(all.await?),
                };
                Ok(pick_by_name(all, kind, selector))
            },
            Choice::Id => {
                if !self.by_id.contains_key(selector) {
                    self.by_id.insert(selector.to_owned(), one.await?);
                }
                Ok(match self.by_id.get(selector) {
                    Some(Some(it)) if it.kind == kind => Ok(it.id.clone()),
                    Some(Some(_)) => Err(SlotFault::Incompatible),
                    _ => Err(SlotFault::NotFound),
                })
            },
        }
    }
}

/// How a workflow says what a slot holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    /// It says nothing, so the name of the slot counts.
    Name,
    /// It names an id.
    Id,
}

fn choice(
    provenance: PlanBindingSelectorProvenance,
    by_id: PlanBindingSelectorProvenance,
) -> Result<Choice, BindingResolutionError> {
    match provenance {
        PlanBindingSelectorProvenance::DefaultName => Ok(Choice::Name),
        named if named == by_id => Ok(Choice::Id),
        _ => Err(BindingResolutionError::InvalidManifest),
    }
}

/// The one candidate that a slot left alone takes. A name says nothing about the
/// kind, so what has the name and another kind is not meant.
fn pick_by_name(all: &[Candidate], kind: &str, name: &str) -> Result<String, SlotFault> {
    let mut named = all
        .iter()
        .filter(|it| it.kind == kind && it.names.iter().any(|own| own == name));
    match (named.next(), named.next()) {
        (Some(it), None) => Ok(it.id.clone()),
        (None, _) => Err(SlotFault::Empty),
        (Some(_), Some(_)) => Err(SlotFault::Ambiguous),
    }
}

impl From<CredentialHead> for Candidate {
    fn from(head: CredentialHead) -> Self {
        Self {
            id: head.id,
            kind: head.credential_key,
            names: head.display.display_name.into_iter().collect(),
        }
    }
}

impl From<ResourceRow> for Candidate {
    fn from(row: ResourceRow) -> Self {
        Self {
            id: row.id,
            kind: row.kind,
            names: vec![row.display_name, row.slug],
        }
    }
}

impl fmt::Debug for ServerExecutionBindingResolver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ServerExecutionBindingResolver")
    }
}

impl ExecutionBindingResolver for ServerExecutionBindingResolver {
    fn resolve<'a>(
        &'a self,
        scope: &'a Scope,
        requirements: &'a [PlanBindingRequirement],
    ) -> BindingResolutionFuture<'a> {
        Box::pin(self.resolve_all(scope, requirements))
    }
}

fn binding_site(site: &PlanBindingSite) -> Result<ExecutionBindingSiteV2, BindingResolutionError> {
    match site {
        PlanBindingSite::Node(key) => Ok(ExecutionBindingSiteV2::Node(key.clone())),
        PlanBindingSite::Trigger(key) => Ok(ExecutionBindingSiteV2::Trigger(key.clone())),
        _ => Err(BindingResolutionError::InvalidManifest),
    }
}

fn credential_capabilities(
    capabilities: Capabilities,
) -> impl Iterator<Item = CredentialCapability> {
    [
        (Capabilities::INTERACTIVE, CredentialCapability::Interactive),
        (Capabilities::REFRESHABLE, CredentialCapability::Refreshable),
        (Capabilities::REVOCABLE, CredentialCapability::Revocable),
        (Capabilities::TESTABLE, CredentialCapability::Testable),
    ]
    .into_iter()
    .filter_map(move |(flag, capability)| capabilities.contains(flag).then_some(capability))
}

/// Whether a slot that found nothing starts empty.
///
/// Only an optional slot the workflow left alone does. A slot whose node names a
/// credential or a resource was filled by its author: if that one is gone, an
/// empty slot would let the action run unauthenticated.
const fn may_stay_unbound(required: bool, fault: SlotFault) -> bool {
    !required && matches!(fault, SlotFault::Empty)
}

fn resource_is_visible(row: &ResourceRow, scope: &Scope) -> bool {
    row.workspace_id == scope.workspace_id && row.deleted_at.is_none()
}

#[cfg(test)]
#[path = "execution_binding_resolver_tests.rs"]
mod tests;
