//! Starting a workflow that another build activated.
//!
//! An activation names an exact plan, and a plan belongs to the build it was
//! compiled on. When the build changes, a start compiles the activated version
//! again and uses the new plan if nobody has to look at the workflow first
//! ([`ExecutablePlanRevision::check_successor_of`]). The activation keeps
//! naming the first plan, so both builds start the workflow during an upgrade
//! and after a rollback, and every build is compared with what a person
//! activated and not with the build before it.

use std::{collections::HashMap, fmt, sync::Arc};

use nebula_core::WorkflowVersionId;
use nebula_error::{ActivationDiagnostic, ActivationDiagnostics};
use nebula_plugin::{
    ExecutablePlanRevision, FrozenPluginRegistry, PlanCompilationError, PlanSuccessionError,
};
use nebula_storage_port::{
    PlanFlavorRevisionIds, dto::WorkflowActivation, store::StartRevisionRejection,
};
use nebula_workflow::WorkflowDefinition;
use parking_lot::Mutex;
use serde_json::Value;

use super::{WorkflowStartError, WorkflowStartService};
use crate::{LoadedPlanFlavorRevision, PlanFlavorRevisionBridgeError, PlanFlavorRevisionInstaller};

/// How many workflow versions a service remembers something about. A forgotten
/// one is compiled again, with the same result.
const MAX_REMEMBERED: usize = 10_000;

/// How many places a log line about an incompatible workflow names.
const MAX_LOGGED_PLACES: usize = 10;

/// Why a workflow that another build activated does not start on this one.
///
/// Its diagnostics name what somebody has to look at before the workflow is
/// activated on this build.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BuildIncompatibility {
    /// The workflow does not fit the components of this build.
    #[error("the workflow does not compile on this build")]
    Compilation(#[source] PlanCompilationError),
    /// The workflow fits, but a component now promises something else.
    #[error("a component of the workflow changed on this build")]
    Component(#[source] PlanSuccessionError),
    /// This build does not run the format that the other one saved.
    #[error("another build saved the workflow in a format that this build does not run")]
    Format(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The workflow fits, but its plan has outgrown the limits of the catalog:
    /// a plan also holds the forms of the components, and those grow.
    #[error("the workflow is too large on this build")]
    TooLarge(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl BuildIncompatibility {
    /// What this is about, for a log.
    const fn reason(&self) -> &'static str {
        match self {
            Self::Compilation(_) => "compilation",
            Self::Component(_) => "component",
            Self::Format(_) => "format",
            Self::TooLarge(_) => "too_large",
        }
    }
}

impl ActivationDiagnostics for BuildIncompatibility {
    fn activation_diagnostics(&self) -> Vec<ActivationDiagnostic> {
        match self {
            Self::Compilation(error) => error.activation_diagnostics(),
            Self::Component(error) => error.activation_diagnostics(),
            Self::Format(_) => ActivationDiagnostic::new(
                "WORKFLOW_START:UNSUPPORTED_FORMAT",
                "/workflow",
                "<format-of-this-build>",
                "<format-of-another-build>",
                "check the workflow and activate it again on this build",
            )
            .into_iter()
            .collect(),
            Self::TooLarge(_) => ActivationDiagnostic::new(
                "WORKFLOW_START:PLAN_TOO_LARGE",
                "/workflow",
                "<plan-within-the-limits>",
                "<larger-plan>",
                "make the workflow smaller, for example split it or move large values out of the parameters of its nodes",
            )
            .into_iter()
            .collect(),
        }
    }
}

/// What a service found out about workflow versions. A version never changes,
/// and neither does the build while the service runs.
pub(super) struct Remembered<T>(Mutex<HashMap<WorkflowVersionId, T>>);

impl<T> Default for Remembered<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T: Clone> Remembered<T> {
    pub(super) fn get(&self, version: WorkflowVersionId) -> Option<T> {
        self.0.lock().get(&version).cloned()
    }

    pub(super) fn remember(&self, version: WorkflowVersionId, value: T) {
        let mut versions = self.0.lock();
        if versions.len() >= MAX_REMEMBERED {
            versions.clear();
        }
        versions.insert(version, value);
    }

    fn forget(&self, version: WorkflowVersionId) {
        self.0.lock().remove(&version);
    }
}

impl WorkflowStartService {
    /// What somebody has to look at before an activated version starts on this
    /// build. Nothing if it fits.
    ///
    /// This compiles a version of another build and compares it, as a start
    /// does, but stores nothing. The answer is remembered.
    ///
    /// # Errors
    ///
    /// Returns why the answer is not known, such as a catalog that is away.
    pub async fn check_activated(
        &self,
        activation: WorkflowActivation,
        definition: &Value,
    ) -> Result<Arc<[ActivationDiagnostic]>, WorkflowStartError> {
        let version = activation.workflow_version_id();
        if let Some(checked) = self.checked_versions.get(version) {
            return Ok(checked);
        }
        let loaded = self
            .loader
            .load_exact(activation.revisions(), self.registry.clone())
            .await;
        let result = match loaded {
            Ok(_) => Ok(()),
            Err(error) if error.is_from_another_build() => self
                .successor(activation, definition.clone())
                .await
                .and_then(|plan| {
                    PlanFlavorRevisionInstaller::record(&self.registry, &plan)
                        .and_then(|record| Ok(record.check_limits()?))
                        .map_err(install_failure)
                }),
            Err(error) => Err(unavailable(error)),
        };
        let places: Arc<[_]> = match result {
            Ok(()) => Arc::default(),
            Err(WorkflowStartError::IncompatibleBuild(reason)) => {
                nebula_error::canonical_diagnostics(reason.activation_diagnostics()).into()
            },
            Err(error) => return Err(error),
        };
        self.checked_versions.remember(version, places.clone());
        Ok(places)
    }

    /// The plan of an activated version on this build.
    pub(super) async fn plan_on_this_build(
        &self,
        activation: WorkflowActivation,
        definition: Value,
    ) -> Result<LoadedPlanFlavorRevision, WorkflowStartError> {
        let version = activation.workflow_version_id();
        if let Some(carried) = self.carried_plans.get(version) {
            match self.loader.load_exact(carried, self.registry.clone()).await {
                // The database went back to a moment before the plan was saved.
                Err(error) if error.is_absent() => self.carried_plans.forget(version),
                loaded => return loaded.map_err(unavailable),
            }
        }
        match self
            .loader
            .load_exact(activation.revisions(), self.registry.clone())
            .await
        {
            Err(error) if error.is_from_another_build() => {
                let carried = self.carry_over(activation, definition).await?;
                self.loader
                    .load_exact(carried, self.registry.clone())
                    .await
                    .map_err(unavailable)
            },
            loaded => loaded.map_err(unavailable),
        }
    }

    /// Compile and install the plan of this build for a version that another
    /// build activated.
    #[tracing::instrument(
        skip_all,
        fields(
            workflow_version_id = %activation.workflow_version_id(),
            activated_worker_flavor_revision_id = %activation.revisions().worker_flavor(),
        )
    )]
    async fn carry_over(
        &self,
        activation: WorkflowActivation,
        definition: Value,
    ) -> Result<PlanFlavorRevisionIds, WorkflowStartError> {
        let version = activation.workflow_version_id();
        let result = self.install_successor(activation, definition).await;
        match &result {
            Ok(ids) => {
                self.carried_plans.remember(version, *ids);
                tracing::info!(
                    executable_plan_revision_id = %ids.plan(),
                    "workflow carried over to this build"
                );
            },
            Err(WorkflowStartError::IncompatibleBuild(reason)) => {
                let places = reason.activation_diagnostics();
                tracing::warn!(
                    reason = reason.reason(),
                    place_count = places.len(),
                    places = ?places
                        .iter()
                        .take(MAX_LOGGED_PLACES)
                        .map(ToString::to_string)
                        .collect::<Vec<_>>(),
                    "workflow does not carry over to this build"
                );
            },
            Err(error) => {
                tracing::warn!(
                    error_code = error.code(),
                    "the plan of a workflow for this build is not available"
                );
            },
        }
        result
    }

    async fn install_successor(
        &self,
        activation: WorkflowActivation,
        definition: Value,
    ) -> Result<PlanFlavorRevisionIds, WorkflowStartError> {
        let plan = self.successor(activation, definition).await?;
        self.installer
            .install(&self.registry, &plan)
            .await
            .map_err(install_failure)?;
        Ok(PlanFlavorRevisionIds::new(
            plan.id(),
            plan.worker_flavor_revision_id(),
        ))
    }

    /// Compile first: what no longer fits is the most useful thing to report,
    /// also when this build cannot read the activated plan.
    async fn successor(
        &self,
        activation: WorkflowActivation,
        definition: Value,
    ) -> Result<ExecutablePlanRevision, WorkflowStartError> {
        let plan =
            compile_on_this_build(&self.registry, activation.workflow_version_id(), definition)
                .map_err(incompatible)?;
        let activated = self
            .loader
            .load_recorded(activation.revisions())
            .await
            .map_err(|error| {
                if error.is_unknown_to_this_build() {
                    incompatible(BuildIncompatibility::Format(Box::new(error)))
                } else {
                    unavailable(error)
                }
            })?;
        plan.check_successor_of(&activated)
            .map_err(|error| incompatible(BuildIncompatibility::Component(error)))?;
        Ok(plan)
    }
}

/// The plan of a stored workflow version on the build of `registry`.
pub(crate) fn compile_on_this_build(
    registry: &FrozenPluginRegistry,
    version: WorkflowVersionId,
    definition: Value,
) -> Result<ExecutablePlanRevision, BuildIncompatibility> {
    let definition = WorkflowDefinition::from_document(definition)
        .map_err(|error| BuildIncompatibility::Format(Box::new(error)))?;
    registry
        .compile_graph_v1(version, &definition)
        .map_err(BuildIncompatibility::Compilation)
}

fn incompatible(reason: BuildIncompatibility) -> WorkflowStartError {
    WorkflowStartError::IncompatibleBuild(Box::new(reason))
}

fn install_failure(error: PlanFlavorRevisionBridgeError) -> WorkflowStartError {
    if error.is_over_record_limits() {
        incompatible(BuildIncompatibility::TooLarge(Box::new(error)))
    } else if error.is_withdrawn() {
        WorkflowStartError::RevisionNotAdmitted(StartRevisionRejection::PairNotAdmitted)
    } else {
        unavailable(error)
    }
}

pub(super) fn unavailable(error: PlanFlavorRevisionBridgeError) -> WorkflowStartError {
    WorkflowStartError::RevisionUnavailable(Box::new(error))
}

impl<T> fmt::Debug for Remembered<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Remembered").finish_non_exhaustive()
    }
}
