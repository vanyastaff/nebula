//! Compile, install, and atomically publish an exact workflow activation.

use std::{fmt, sync::Arc};

use nebula_core::{WorkflowId, WorkflowVersionId, accessor::Clock};
use nebula_error::{ActivationDiagnostic, ActivationDiagnostics};
use nebula_plugin::{
    ExecutablePlanRevision, FrozenPluginRegistry, PlanBindingRequirement, PlanCompilationError,
};
use nebula_storage_port::{
    PlanFlavorRevisionIds, Scope, StorageError,
    dto::{WorkflowActivation, WorkflowVersionRecord},
    store::{WorkflowPublicationError, WorkflowStore, WorkflowVersionStore},
};
use nebula_workflow::WorkflowDefinition;

use crate::{
    BindingResolutionError, ExecutionBindingResolver, PlanFlavorRevisionInstaller, UnfilledSlots,
    binding_resolver::fill_slots,
};

/// Immutable receipt of an acknowledged or exactly reconciled publication.
#[derive(Clone)]
pub struct WorkflowActivationReceipt {
    version: WorkflowVersionRecord,
}

impl WorkflowActivationReceipt {
    /// The original persisted version, including its normalized definition timestamp.
    #[must_use]
    pub const fn version(&self) -> &WorkflowVersionRecord {
        &self.version
    }

    /// Consume the receipt and return the original persisted version.
    #[must_use]
    pub fn into_version(self) -> WorkflowVersionRecord {
        self.version
    }
}

impl fmt::Debug for WorkflowActivationReceipt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkflowActivationReceipt")
            .field("number", &self.version.number)
            .field("activation", &self.version.activation)
            .finish_non_exhaustive()
    }
}

/// Identity of a publication whose commit could not be established.
#[derive(Clone)]
pub struct IndeterminateWorkflowPublication {
    scope: Scope,
    workflow_id: WorkflowId,
    number: u32,
    activation: WorkflowActivation,
}

impl IndeterminateWorkflowPublication {
    /// Authenticated host scope used for the original attempt.
    #[must_use]
    pub const fn scope(&self) -> &Scope {
        &self.scope
    }
    /// Workflow targeted by the original attempt.
    #[must_use]
    pub const fn workflow_id(&self) -> WorkflowId {
        self.workflow_id
    }
    /// Exact attempted version number; never a latest-version selector.
    #[must_use]
    pub const fn number(&self) -> u32 {
        self.number
    }
    /// Exact original compiler and catalog identities.
    #[must_use]
    pub const fn activation(&self) -> WorkflowActivation {
        self.activation
    }
}

impl fmt::Debug for IndeterminateWorkflowPublication {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IndeterminateWorkflowPublication")
            .field("workflow_id", &self.workflow_id)
            .field("number", &self.number)
            .field("activation", &self.activation)
            .finish_non_exhaustive()
    }
}

/// Everything that has to be repaired before a definition can run: what the
/// compiler refuses, slots that hold nothing they can run with, or both.
#[derive(Debug, thiserror::Error)]
#[error("workflow definition cannot run")]
pub struct WorkflowFaults {
    #[source]
    compilation: Option<PlanCompilationError>,
    slots: Option<UnfilledSlots>,
}

impl WorkflowFaults {
    /// What the compiler refuses.
    #[must_use]
    pub const fn compilation(&self) -> Option<&PlanCompilationError> {
        self.compilation.as_ref()
    }

    /// The slots that hold nothing they can run with.
    #[must_use]
    pub const fn slots(&self) -> Option<&UnfilledSlots> {
        self.slots.as_ref()
    }
}

impl ActivationDiagnostics for WorkflowFaults {
    fn activation_diagnostics(&self) -> Vec<ActivationDiagnostic> {
        let refused = self
            .compilation
            .iter()
            .flat_map(PlanCompilationError::diagnostics);
        let unfilled = self
            .slots
            .iter()
            .flat_map(ActivationDiagnostics::activation_diagnostics);
        nebula_error::canonical_diagnostics(refused.cloned().chain(unfilled).collect())
    }
}

/// Redacted activation failures; storage driver text is never retained.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WorkflowActivationError {
    /// No active workflow exists in the supplied scope.
    #[error("workflow not found")]
    MissingWorkflow,
    /// The expected aggregate version lost its compare-and-swap race.
    #[error("workflow version conflict")]
    CasConflict,
    /// The definition identity, serialization, or version progression is invalid.
    #[error("invalid workflow definition")]
    InvalidDefinition,
    /// The definition cannot run as it is; the faults name every place to repair.
    #[error("workflow definition cannot run")]
    Refused(#[source] WorkflowFaults),
    /// What the slots of the definition hold could not be found out.
    #[error("workflow slots could not be checked")]
    BindingResolution(#[source] BindingResolutionError),
    /// The compiled graph requests semantics the recorded runtime cannot preserve.
    #[error("workflow contains unsupported recorded runtime semantics")]
    UnsupportedRecordedSemantics,
    /// The exact compiled revisions could not be admitted for publication.
    #[error("workflow revisions are not admitted")]
    RevisionNotAdmitted,
    /// Exact revision installation may have committed, but its acknowledgement was lost.
    #[error("workflow revision installation outcome is indeterminate")]
    RevisionInstallationIndeterminate,
    /// A backend operation failed before publication commit submission.
    #[error("workflow activation backend unavailable")]
    BackendUnavailable,
    /// Commit may have happened; retrying with new identities is unsafe.
    #[error("workflow publication outcome is indeterminate")]
    PublicationIndeterminate(Box<IndeterminateWorkflowPublication>),
}

/// Runtime-owned workflow activation orchestration over scoped persistence ports.
///
/// Hosts must authenticate and authorize the supplied scope before calling this service.
pub struct WorkflowActivationService {
    workflows: Arc<dyn WorkflowStore>,
    versions: Arc<dyn WorkflowVersionStore>,
    registry: Arc<FrozenPluginRegistry>,
    installer: PlanFlavorRevisionInstaller,
    binding_resolver: Option<Arc<dyn ExecutionBindingResolver>>,
    clock: Arc<dyn Clock>,
}

impl WorkflowActivationService {
    /// Compose activation with the deployment's shared catalog and scoped stores.
    #[must_use]
    pub fn new(
        workflows: Arc<dyn WorkflowStore>,
        versions: Arc<dyn WorkflowVersionStore>,
        registry: Arc<FrozenPluginRegistry>,
        installer: PlanFlavorRevisionInstaller,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            workflows,
            versions,
            registry,
            installer,
            binding_resolver: None,
            clock,
        }
    }

    /// Look at the slots of a definition through the resolver that its starts
    /// use. Without one the service does not know what the slots hold, and
    /// reports nothing about them.
    #[must_use]
    pub fn with_binding_resolver(mut self, resolver: Arc<dyn ExecutionBindingResolver>) -> Self {
        self.binding_resolver = Some(resolver);
        self
    }

    /// Routing context derived from the exact snapshot used for compilation.
    #[must_use]
    pub fn worker_flavor_context(&self) -> nebula_plugin::WorkerFlavorContext {
        nebula_plugin::WorkerFlavorContext::from_registry(&self.registry)
    }

    /// Make the checks of an activation, without installing or publishing the
    /// resulting plan: the same frozen compiler snapshot, the same slots.
    ///
    /// # Errors
    /// [`WorkflowActivationError::Refused`] with payload-free diagnostics when the
    /// definition cannot run, [`WorkflowActivationError::BindingResolution`] when
    /// what its slots hold could not be found out.
    pub async fn validate_definition(
        &self,
        scope: &Scope,
        definition: &WorkflowDefinition,
    ) -> Result<(), WorkflowActivationError> {
        self.compile(scope, WorkflowVersionId::new(), definition)
            .await
            .map(drop)
    }

    /// Compile a definition and check what its slots hold.
    ///
    /// Both are looked at even when the first one fails, so whoever repairs the
    /// definition sees every place at once.
    async fn compile(
        &self,
        scope: &Scope,
        workflow_revision: WorkflowVersionId,
        definition: &WorkflowDefinition,
    ) -> Result<ExecutablePlanRevision, WorkflowActivationError> {
        let compiled = self
            .registry
            .compile_graph_v1(workflow_revision, definition);
        let slots = self
            .unfilled_slots(
                scope,
                match &compiled {
                    Ok(plan) => plan.bindings(),
                    Err(error) => error.bindings(),
                },
            )
            .await;
        match (compiled, slots) {
            (Ok(plan), Ok(None)) => Ok(plan),
            (Ok(_), Err(error)) => Err(WorkflowActivationError::BindingResolution(error)),
            // What the compiler refuses is worth telling without the slots too.
            (compiled, slots) => Err(WorkflowActivationError::Refused(WorkflowFaults {
                compilation: compiled.err(),
                slots: slots.ok().flatten(),
            })),
        }
    }

    async fn unfilled_slots(
        &self,
        scope: &Scope,
        requirements: &[PlanBindingRequirement],
    ) -> Result<Option<UnfilledSlots>, BindingResolutionError> {
        let Some(resolver) = &self.binding_resolver else {
            return Ok(None);
        };
        if requirements.is_empty() {
            return Ok(None);
        }
        match fill_slots(resolver.as_ref(), scope, requirements).await {
            Ok(_) => Ok(None),
            Err(BindingResolutionError::Unfilled(slots)) => Ok(Some(slots)),
            Err(error) => Err(error),
        }
    }

    /// Refuse a workflow document, also an unfinished one, that writes a secret
    /// down. The secret fields are those of the frozen compiler snapshot.
    ///
    /// # Errors
    /// Returns one payload-free diagnostic for each secret.
    pub fn refuse_plain_secrets(
        &self,
        document: &serde_json::Value,
    ) -> Result<(), PlanCompilationError> {
        self.registry.refuse_plain_secrets(document)
    }

    /// Publish a compiled definition using the expected aggregate version.
    ///
    /// # Errors
    /// Returns typed validation, admission, CAS, backend, or indeterminate-commit errors.
    #[tracing::instrument(skip_all, fields(%workflow_id, expected_version, outcome = tracing::field::Empty, error_code = tracing::field::Empty))]
    pub async fn activate(
        &self,
        scope: &Scope,
        workflow_id: WorkflowId,
        expected_version: u64,
        definition: WorkflowDefinition,
    ) -> Result<WorkflowActivationReceipt, WorkflowActivationError> {
        let result = self
            .activate_inner(scope, workflow_id, expected_version, definition)
            .await;
        tracing::Span::current().record(
            "outcome",
            match &result {
                Ok(_) => "published",
                Err(
                    WorkflowActivationError::PublicationIndeterminate(_)
                    | WorkflowActivationError::RevisionInstallationIndeterminate,
                ) => "indeterminate",
                Err(_) => "rejected",
            },
        );
        if let Err(error) = &result {
            tracing::Span::current().record(
                "error_code",
                match error {
                    WorkflowActivationError::MissingWorkflow => "WORKFLOW_ACTIVATION:MISSING",
                    WorkflowActivationError::CasConflict => "WORKFLOW_ACTIVATION:CAS_CONFLICT",
                    WorkflowActivationError::InvalidDefinition => {
                        "WORKFLOW_ACTIVATION:INVALID_DEFINITION"
                    },
                    WorkflowActivationError::Refused(faults) if faults.compilation.is_none() => {
                        "WORKFLOW_ACTIVATION:UNFILLED_SLOTS"
                    },
                    WorkflowActivationError::Refused(_) => "WORKFLOW_ACTIVATION:COMPILATION",
                    WorkflowActivationError::BindingResolution(_) => {
                        "WORKFLOW_ACTIVATION:BINDING_RESOLUTION"
                    },
                    WorkflowActivationError::UnsupportedRecordedSemantics => {
                        "WORKFLOW_ACTIVATION:UNSUPPORTED_RECORDED_SEMANTICS"
                    },
                    WorkflowActivationError::RevisionNotAdmitted => {
                        "WORKFLOW_ACTIVATION:REVISION_NOT_ADMITTED"
                    },
                    WorkflowActivationError::RevisionInstallationIndeterminate => {
                        "WORKFLOW_ACTIVATION:REVISION_INSTALLATION_INDETERMINATE"
                    },
                    WorkflowActivationError::BackendUnavailable => {
                        "WORKFLOW_ACTIVATION:BACKEND_UNAVAILABLE"
                    },
                    WorkflowActivationError::PublicationIndeterminate(_) => {
                        "WORKFLOW_ACTIVATION:INDETERMINATE"
                    },
                },
            );
        }
        result
    }

    async fn activate_inner(
        &self,
        scope: &Scope,
        workflow_id: WorkflowId,
        expected_version: u64,
        mut definition: WorkflowDefinition,
    ) -> Result<WorkflowActivationReceipt, WorkflowActivationError> {
        let workflow_key = workflow_id.to_string();
        let mut row = self
            .workflows
            .get(scope, &workflow_key)
            .await
            .map_err(map_storage_error)?
            .ok_or(WorkflowActivationError::MissingWorkflow)?;
        if row.version != expected_version {
            return Err(WorkflowActivationError::CasConflict);
        }
        if definition.id != workflow_id || row.scope != *scope || row.id != workflow_key {
            return Err(WorkflowActivationError::InvalidDefinition);
        }
        let next = expected_version
            .checked_add(1)
            .ok_or(WorkflowActivationError::InvalidDefinition)?;
        let number = u32::try_from(next).map_err(|_| WorkflowActivationError::InvalidDefinition)?;
        definition.updated_at = self.clock.now();
        let workflow_revision = WorkflowVersionId::new();
        let plan = self.compile(scope, workflow_revision, &definition).await?;
        let graph = plan
            .execution_graph()
            .map_err(|_| WorkflowActivationError::UnsupportedRecordedSemantics)?;
        crate::recorded_graph::validate_recorded_graph(&graph)
            .map_err(|_| WorkflowActivationError::UnsupportedRecordedSemantics)?;
        // A later build with another version of an action has to know which form
        // the parameters were filled in for.
        self.registry.write_form_versions(&plan, &mut definition);
        let activation = WorkflowActivation::new(
            workflow_revision,
            PlanFlavorRevisionIds::new(plan.id(), plan.worker_flavor_revision_id()),
        );
        let version = WorkflowVersionRecord {
            activation: Some(activation),
            workflow_id: workflow_key.clone(),
            number,
            published: true,
            pinned: false,
            definition: serde_json::to_value(definition)
                .map_err(|_| WorkflowActivationError::InvalidDefinition)?,
        };
        self.installer
            .install(&self.registry, &plan)
            .await
            .map_err(map_install_error)?;
        row.version = next;
        // Retain the exact original payload to prove a lost acknowledgement without
        // selecting the current pointer or allocating another compiler identity.
        match self
            .workflows
            .publish_activated_version(scope, row, version.clone(), expected_version)
            .await
        {
            Ok(()) => Ok(WorkflowActivationReceipt { version }),
            Err(WorkflowPublicationError::OutcomeUnknown) => {
                match self.versions.get(scope, &workflow_key, number).await {
                    Ok(Some(persisted)) if persisted == version => {
                        Ok(WorkflowActivationReceipt { version: persisted })
                    },
                    _ => Err(WorkflowActivationError::PublicationIndeterminate(Box::new(
                        IndeterminateWorkflowPublication {
                            scope: scope.clone(),
                            workflow_id,
                            number,
                            activation,
                        },
                    ))),
                }
            },
            Err(WorkflowPublicationError::Storage(error)) => Err(map_storage_error(error)),
            Err(WorkflowPublicationError::RevisionNotAdmitted) => {
                Err(WorkflowActivationError::RevisionNotAdmitted)
            },
            Err(WorkflowPublicationError::InvalidPublication) => {
                Err(WorkflowActivationError::InvalidDefinition)
            },
            Err(_) => Err(WorkflowActivationError::BackendUnavailable),
        }
    }
}

fn map_storage_error(error: StorageError) -> WorkflowActivationError {
    match error {
        StorageError::NotFound { .. } | StorageError::ScopeViolation { .. } => {
            WorkflowActivationError::MissingWorkflow
        },
        StorageError::Conflict { .. } | StorageError::Duplicate { .. } => {
            WorkflowActivationError::CasConflict
        },
        _ => WorkflowActivationError::BackendUnavailable,
    }
}

fn map_install_error(error: crate::PlanFlavorRevisionBridgeError) -> WorkflowActivationError {
    use nebula_storage_port::RevisionCatalogError;
    match error {
        crate::PlanFlavorRevisionBridgeError::Catalog {
            source: RevisionCatalogError::Unavailable,
        } => WorkflowActivationError::BackendUnavailable,
        crate::PlanFlavorRevisionBridgeError::Catalog {
            source: RevisionCatalogError::OutcomeUnknown,
        } => WorkflowActivationError::RevisionInstallationIndeterminate,
        crate::PlanFlavorRevisionBridgeError::Catalog {
            source:
                RevisionCatalogError::PlanUnavailable { .. }
                | RevisionCatalogError::WorkerFlavorUnavailable { .. }
                | RevisionCatalogError::PlanFlavorMismatch { .. }
                | RevisionCatalogError::ContentConflict { .. }
                | RevisionCatalogError::Draining { .. }
                | RevisionCatalogError::Deleted { .. },
        } => WorkflowActivationError::RevisionNotAdmitted,
        _ => WorkflowActivationError::InvalidDefinition,
    }
}

impl fmt::Debug for WorkflowActivationService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkflowActivationService")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
