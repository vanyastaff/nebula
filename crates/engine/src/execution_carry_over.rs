//! Going on with an execution that another build started.
//!
//! An execution belongs to one build: its contract, its place in the revision
//! catalog and the pins in its state name one plan of one worker flavor, and
//! only the workers of that flavor work on it. When no such worker is left, a
//! worker of another build may take the execution over. It compiles the workflow
//! version of the execution again and replaces the plan in one commit, if
//! nobody has to look at the execution first
//! ([`ExecutablePlanRevision::check_continuation_of`]). Otherwise the execution
//! stays as it is, and a worker of its own build can still finish it.
//!
//! What the execution was started with does not change: the version of the
//! workflow, its input, and the resources and credentials that were chosen for
//! it at the start.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    ops::ControlFlow,
    sync::Arc,
    time::Duration,
};

use chrono::{DateTime, Utc};
use nebula_core::{ActionKey, NodeKey, WorkerFlavorRevisionId, accessor::Clock};
use nebula_error::{ActivationDiagnostic, ActivationDiagnostics as _};
use nebula_execution::{
    ExecutionBindingEntryV2, ExecutionBindingManifestV2, ExecutionBindingSiteV2, ExecutionState,
    JournalEntry,
};
use nebula_plugin::{ExecutablePlanRevision, ExecutionProgress, FrozenPluginRegistry};
use nebula_storage_port::{
    FencingToken, PlanFlavorRevisionIds, StorageError, TransitionBatch, TransitionOutcome,
    dto::{
        ContractBundleRecord, ExecutionRecord, IterationCheckpointError, IterationCheckpointKey,
        OperationLedgerError,
    },
    store::{
        CheckpointStore, ExecutionStore, LeftBehindExecution, OperationLedger,
        StartAcceptanceStore, WorkflowVersionStore,
    },
};
use nebula_workflow::{DependencyGraph, NodeState};
use semver::Version;
use serde::Deserialize as _;
use serde_json::Value;

use crate::{
    CheckedExecutionContract, PlanFlavorRevisionBridgeError, PlanFlavorRevisionInstaller,
    PlanFlavorRevisionLoader,
    binding_resolver::carry_manifest,
    engine::{NextTurn, execution_listing, next_turn},
    recorded_contract::{RecordedContractRejection, checked_bundle},
    start_materialization::{BuildIncompatibility, compile_on_this_build, contract_record},
};

/// What to do about an execution that cannot go on here. Changing the workflow
/// or activating it again, which is the advice for a start, does not change an
/// execution that has begun.
const REMEDIATION: &str = "run a worker of the build that the execution belongs to, or cancel the execution, check whether the workflow needs a new activation, and start it again";

/// Where the records are that an execution is made of. All of them are on the
/// same backend.
#[derive(Clone)]
pub struct ExecutionRecords {
    /// The saved versions of the workflows.
    pub versions: Arc<dyn WorkflowVersionStore>,
    /// The executions with their leases.
    pub executions: Arc<dyn ExecutionStore>,
    /// The contracts that the executions were started with.
    pub contracts: Arc<dyn StartAcceptanceStore>,
    /// The calls that nodes have recorded.
    pub operations: Arc<dyn OperationLedger>,
    /// The steps that nodes have recorded.
    pub checkpoints: Arc<dyn CheckpointStore>,
}

impl fmt::Debug for ExecutionRecords {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExecutionRecords")
            .finish_non_exhaustive()
    }
}

/// What became of an execution that a worker wanted to take over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionCarryOver {
    /// It belongs to this build now, and any worker of it goes on with it.
    Moved {
        /// The plan and worker flavor before.
        from: PlanFlavorRevisionIds,
        /// The plan and worker flavor now.
        to: PlanFlavorRevisionIds,
    },
    /// There is nothing to take over: it is gone, has ended, belongs to this build
    /// already, or somebody works on it, did so a moment ago or is about to.
    NotNeeded,
    /// Its worker is gone, but it only waits. It stays with its build.
    NotDue {
        /// Its next timer or retry. Nothing if it waits for a signal alone.
        until: Option<DateTime<Utc>>,
    },
}

/// Why an execution does not go on under this build.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ExecutionCarryOverError {
    /// Something in the way has to be dealt with first. The entries name it.
    #[error("the execution cannot go on under this build")]
    Refused(Box<[ActivationDiagnostic]>),
    /// The stored records of the execution contradict each other.
    #[error("the stored records of the execution are inconsistent")]
    InvalidExecution,
    /// The plan of the execution or the one of this build cannot be read or
    /// saved now.
    #[error("the revisions of the execution are unavailable")]
    RevisionUnavailable(#[source] Box<PlanFlavorRevisionBridgeError>),
    /// The backend does not answer or refused the change.
    #[error("the records of the execution are unavailable")]
    Storage(#[from] StorageError),
    /// The recorded calls of a node cannot be read now.
    #[error("the recorded calls of the execution are unavailable")]
    Operations(#[from] OperationLedgerError),
    /// The recorded steps of a node cannot be read now.
    #[error("the recorded steps of the execution are unavailable")]
    Checkpoints(#[from] IterationCheckpointError),
}

impl ExecutionCarryOverError {
    /// Stable code for logs and spans.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Refused(_) => "EXECUTION_CARRY_OVER:REFUSED",
            Self::InvalidExecution => "EXECUTION_CARRY_OVER:INVALID_EXECUTION",
            Self::RevisionUnavailable(_) => "EXECUTION_CARRY_OVER:REVISION_UNAVAILABLE",
            Self::Storage(_) => "EXECUTION_CARRY_OVER:STORAGE",
            Self::Operations(_) => "EXECUTION_CARRY_OVER:OPERATIONS",
            Self::Checkpoints(_) => "EXECUTION_CARRY_OVER:CHECKPOINTS",
        }
    }
}

/// Moves executions of other builds to this one, and says what keeps them from
/// it.
pub struct ExecutionCarryOverService {
    records: ExecutionRecords,
    loader: PlanFlavorRevisionLoader,
    installer: PlanFlavorRevisionInstaller,
    registry: Arc<FrozenPluginRegistry>,
    clock: Arc<dyn Clock>,
}

/// An execution of another build as its records say.
struct Started {
    state: ExecutionState,
    contract: CheckedExecutionContract,
}

/// What such an execution is under this build.
struct Continuation {
    plan: ExecutablePlanRevision,
    /// The plan that it runs now.
    current: ExecutablePlanRevision,
    contract: ContractBundleRecord,
}

impl ExecutionCarryOverService {
    /// Compose the records, the catalog and the frozen registry of one
    /// deployment.
    #[must_use]
    pub fn new(
        records: ExecutionRecords,
        loader: PlanFlavorRevisionLoader,
        installer: PlanFlavorRevisionInstaller,
        registry: Arc<FrozenPluginRegistry>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            records,
            loader,
            installer,
            registry,
            clock,
        }
    }

    /// What keeps a stored execution from going on under this build. Nothing if
    /// it can, has ended or belongs to this build.
    ///
    /// This changes nothing. A worker of the build that the execution belongs
    /// to can go on with it whatever the answer is.
    ///
    /// # Errors
    ///
    /// Returns why the answer is not known.
    #[tracing::instrument(skip_all, fields(execution_id = %record.id))]
    pub async fn obstacles(
        &self,
        record: &ExecutionRecord,
    ) -> Result<Box<[ActivationDiagnostic]>, ExecutionCarryOverError> {
        let result = async {
            if let Some(started) = self.started(record).await? {
                let next = self.continuation(record, &started).await?;
                PlanFlavorRevisionInstaller::record(&self.registry, &next.plan)
                    .and_then(|record| Ok(record.check_limits()?))
                    .map_err(install_failure)?;
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => Ok(Box::default()),
            Err(ExecutionCarryOverError::Refused(places)) => Ok(places),
            Err(error) => Err(error),
        }
    }

    /// Take over an execution that another build left behind, if there is
    /// something to do for it and it can go on under this one.
    ///
    /// `holder` holds the lease of the execution for the change, for at most
    /// `ttl`. The plan, the contract and an entry in the journal are written in
    /// one commit. An execution that stays is never leased: a worker of its own
    /// build may come for it at any time.
    ///
    /// An execution whose state was saved after `idle_since` stays where it is:
    /// somebody works on it, or another build has just taken it. So does one
    /// that only waited at that time. Without these rules two builds side by
    /// side would hand it back and forth.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutionCarryOverError::Refused`] with what is in the way, or
    /// why it is not known. The execution is as it was.
    #[tracing::instrument(
        skip_all,
        fields(
            execution_id = %left.execution_id(),
            outcome = tracing::field::Empty,
            error_code = tracing::field::Empty,
        )
    )]
    pub async fn carry_over(
        &self,
        left: &LeftBehindExecution,
        idle_since: DateTime<Utc>,
        holder: &str,
        ttl: Duration,
    ) -> Result<ExecutionCarryOver, ExecutionCarryOverError> {
        let result = self.carry_over_inner(left, idle_since, holder, ttl).await;
        let span = tracing::Span::current();
        match &result {
            Ok(ExecutionCarryOver::Moved { from, to }) => {
                span.record("outcome", "moved");
                tracing::info!(
                    previous_worker_flavor_revision_id = %from.worker_flavor(),
                    executable_plan_revision_id = %to.plan(),
                    "execution carried over to this build"
                );
            },
            Ok(ExecutionCarryOver::NotNeeded) => {
                span.record("outcome", "not_needed");
            },
            Ok(ExecutionCarryOver::NotDue { .. }) => {
                span.record("outcome", "not_due");
            },
            Err(error) => {
                span.record("outcome", "error");
                span.record("error_code", error.code());
            },
        }
        result
    }

    async fn carry_over_inner(
        &self,
        left: &LeftBehindExecution,
        idle_since: DateTime<Utc>,
        holder: &str,
        ttl: Duration,
    ) -> Result<ExecutionCarryOver, ExecutionCarryOverError> {
        let (scope, id) = (left.scope(), left.execution_id());
        let executions = &self.records.executions;
        let Some(record) = executions.get(scope, id).await? else {
            return Ok(ExecutionCarryOver::NotNeeded);
        };
        if record.scope != *scope || record.id != id {
            return Err(ExecutionCarryOverError::InvalidExecution);
        }
        let (started, next) = match self.look(&record, left, idle_since).await {
            Ok(ControlFlow::Continue(goes_on)) => goes_on,
            Ok(ControlFlow::Break(stays)) => return Ok(stays),
            Err(error) if self.is_as_read(&record).await? => return Err(error),
            // A worker came or another one was faster while this one looked,
            // so what it saw does not belong together.
            Err(_) => return Ok(ExecutionCarryOver::NotNeeded),
        };

        let lease = match executions.acquire_lease(scope, id, holder, ttl).await {
            Ok(Some(lease)) => lease,
            Ok(None) | Err(StorageError::NotFound { .. }) => {
                return Ok(ExecutionCarryOver::NotNeeded);
            },
            Err(error) => return Err(error.into()),
        };
        let result = self.move_under(record, started, next, lease).await;
        // Nobody waits for the lease if this fails: it runs out by itself.
        if let Err(error) = executions.release_lease(scope, id, lease).await {
            tracing::debug!(%error, "the lease of a checked execution was not released");
        }
        result
    }

    /// Whether an execution can move, by its records alone.
    async fn look(
        &self,
        record: &ExecutionRecord,
        left: &LeftBehindExecution,
        idle_since: DateTime<Utc>,
    ) -> Result<ControlFlow<ExecutionCarryOver, (Started, Continuation)>, ExecutionCarryOverError>
    {
        let Some(started) = self.started(record).await? else {
            return Ok(ControlFlow::Break(ExecutionCarryOver::NotNeeded));
        };
        if started.state.updated_at > idle_since {
            return Ok(ControlFlow::Break(ExecutionCarryOver::NotNeeded));
        }
        if !left.is_due()
            && let NextTurn::Waits(until) = self.next_turn(&started, idle_since).await?
        {
            return Ok(ControlFlow::Break(ExecutionCarryOver::NotDue { until }));
        }
        let next = self.continuation(record, &started).await?;
        Ok(ControlFlow::Continue((started, next)))
    }

    /// Whether nobody has saved or leased the execution since it was read.
    async fn is_as_read(&self, record: &ExecutionRecord) -> Result<bool, ExecutionCarryOverError> {
        let now = self
            .records
            .executions
            .get(&record.scope, &record.id)
            .await?;
        Ok(now.is_some_and(|now| now.version == record.version && now.fencing == record.fencing))
    }

    /// Whether a worker that gave up its turn left something to do.
    async fn next_turn(
        &self,
        started: &Started,
        at: DateTime<Utc>,
    ) -> Result<NextTurn, ExecutionCarryOverError> {
        let invalid = || ExecutionCarryOverError::InvalidExecution;
        let revisions = revisions_of(&started.contract);
        let Ok(current) = self.loader.load_recorded(revisions).await else {
            // The check that comes next says why.
            return Ok(NextTurn::Due);
        };
        let graph = current.execution_graph().map_err(|_| invalid())?;
        let graph = DependencyGraph::from_parts(graph.nodes(), graph.connections())
            .map_err(|_| invalid())?;
        next_turn(&graph, started.state.clone(), at).map_err(|_| invalid())
    }

    async fn move_under(
        &self,
        record: ExecutionRecord,
        started: Started,
        next: Continuation,
        lease: FencingToken,
    ) -> Result<ExecutionCarryOver, ExecutionCarryOverError> {
        let Continuation {
            plan,
            current,
            contract: next,
        } = next;
        // A worker may have come and gone since the first check. The version of
        // the record tells that it has saved the state, but not that it has
        // recorded a call.
        self.check(&record, &started, &plan, &current).await?;
        self.installer
            .install(&self.registry, &plan)
            .await
            .map_err(install_failure)?;

        let Started {
            mut state,
            contract,
        } = started;
        let from = revisions_of(&contract);
        let to = PlanFlavorRevisionIds::new(plan.id(), plan.worker_flavor_revision_id());
        state.updated_at = self.clock.now();
        state.set_revision_ids(to.plan(), to.worker_flavor());
        let moved = JournalEntry::BuildChanged {
            timestamp: state.updated_at,
            previous_executable_plan_revision_id: from.plan(),
            previous_worker_flavor_revision_id: from.worker_flavor(),
            executable_plan_revision_id: to.plan(),
            worker_flavor_revision_id: to.worker_flavor(),
        };
        let batch = TransitionBatch::new(
            record.scope,
            record.id,
            record.version,
            lease,
            with_pins(record.state, &state)?,
            execution_listing(&state),
        )
        .with_journal(vec![nebula_storage_port::dto::JournalEntry {
            seq: None,
            payload: serde_json::to_value(moved)
                .map_err(|_| ExecutionCarryOverError::InvalidExecution)?,
        }])
        .with_contract(next);
        match self.records.executions.commit(batch).await? {
            TransitionOutcome::Applied { .. } => Ok(ExecutionCarryOver::Moved { from, to }),
            // Somebody was faster, or is about to take the execution. What is
            // left to do shows at the next look.
            TransitionOutcome::VersionConflict { .. } | TransitionOutcome::FencedOut => {
                Ok(ExecutionCarryOver::NotNeeded)
            },
        }
    }

    /// What a stored execution was started as, unless it has ended or belongs
    /// to this build.
    async fn started(
        &self,
        record: &ExecutionRecord,
    ) -> Result<Option<Started>, ExecutionCarryOverError> {
        let invalid = || ExecutionCarryOverError::InvalidExecution;
        let pinned = record.state.get("worker_flavor_revision_id");
        let pinned = pinned.map(WorkerFlavorRevisionId::deserialize);
        if record.status.is_terminal()
            || matches!(pinned, Some(Ok(id)) if id == self.registry.revision().id())
        {
            return Ok(None);
        }
        let stored = self
            .records
            .contracts
            .read_contract_bundle(&record.scope, &record.id)
            .await?
            .ok_or_else(invalid)?;
        let contract =
            checked_bundle(&record.scope, &record.id, &stored).map_err(
                |rejection| match rejection {
                    RecordedContractRejection::Malformed => unknown_format(),
                    _ => invalid(),
                },
            )?;
        let state = ExecutionState::deserialize(&record.state).map_err(|_| unknown_format())?;
        let pins = revisions_of(&contract);
        if state.execution_id != record.id.as_str()
            || state.workflow_id != record.workflow_id.as_str()
            || state.executable_plan_revision_id != Some(pins.plan())
            || state.worker_flavor_revision_id != Some(pins.worker_flavor())
        {
            return Err(invalid());
        }
        Ok(Some(Started { state, contract }))
    }

    /// Compile the execution for this build and check that it can go on. This
    /// stores nothing.
    ///
    /// Compile first: what no longer fits is the most useful thing to report,
    /// also when this build cannot read the plan of the execution.
    async fn continuation(
        &self,
        record: &ExecutionRecord,
        started: &Started,
    ) -> Result<Continuation, ExecutionCarryOverError> {
        let invalid = || ExecutionCarryOverError::InvalidExecution;
        let Started { state, contract } = started;
        let number = state.workflow_version_number.ok_or_else(invalid)?;
        let version = self
            .records
            .versions
            .get(&record.scope, &record.workflow_id, number)
            .await?
            .ok_or_else(|| {
                let gone = ActivationDiagnostic::new(
                    "EXECUTION_CARRY_OVER:WORKFLOW_GONE",
                    "/workflow",
                    "<version-of-the-execution>",
                    "<deleted>",
                    "run a worker of the build that the execution belongs to, or cancel the execution",
                );
                ExecutionCarryOverError::Refused(gone.into_iter().collect())
            })?;
        let is_same_version = version
            .activation
            .is_some_and(|it| it.workflow_version_id() == contract.workflow_version_id());
        if !is_same_version {
            return Err(invalid());
        }
        let plan = compile_on_this_build(
            &self.registry,
            contract.workflow_version_id(),
            version.definition,
        )
        .map_err(|reason| refused(reason.activation_diagnostics()))?;
        let current = self
            .loader
            .load_recorded(revisions_of(contract))
            .await
            .map_err(|error| {
                if error.is_unknown_to_this_build() {
                    unknown_format()
                } else {
                    ExecutionCarryOverError::RevisionUnavailable(Box::new(error))
                }
            })?;
        self.check(record, started, &plan, &current).await?;
        let manifest =
            carry_manifest(plan.bindings(), contract.binding_manifest()).map_err(|_| invalid())?;
        let contract =
            contract_record(&record.scope, &plan, Some(manifest)).map_err(|_| invalid())?;
        Ok(Continuation {
            plan,
            current,
            contract,
        })
    }

    /// Check that nobody has to look at the execution before `plan` takes the
    /// place of `current`.
    async fn check(
        &self,
        record: &ExecutionRecord,
        started: &Started,
        plan: &ExecutablePlanRevision,
        current: &ExecutablePlanRevision,
    ) -> Result<(), ExecutionCarryOverError> {
        let changed = plan.nodes_changed_since(current);
        let begun = self.begun(record, started, changed).await?;
        plan.check_continuation_of(current, &ExecutionProgress::new(begun, filled(started)))
            .map_err(|changed| refused(changed.diagnostics().to_vec()))
    }

    /// The nodes among `changed` that have recorded a call or a step and are
    /// not finished. The records of a node name the version of its action.
    ///
    /// The state does not tell: it is saved when a node ends, so a node whose
    /// worker died looks as if it had never begun.
    async fn begun(
        &self,
        record: &ExecutionRecord,
        started: &Started,
        changed: BTreeMap<NodeKey, (ActionKey, Version)>,
    ) -> Result<BTreeSet<NodeKey>, ExecutionCarryOverError> {
        let mut begun = BTreeSet::new();
        for (node, (action, version)) in changed {
            if !started.is_unfinished(&node) || started.is_waiting(&node) {
                continue;
            }
            let version = version.to_string();
            let step = IterationCheckpointKey::new(
                &record.scope,
                &record.id,
                node.as_str(),
                action.as_str(),
                &version,
            )?;
            let calls = self
                .records
                .operations
                .read_occurrences(&record.scope, &record.id, node.as_str())
                .await?;
            if !calls.is_empty()
                || self
                    .records
                    .checkpoints
                    .load_iteration_checkpoint(&step)
                    .await?
                    .is_some()
            {
                begun.insert(node);
            }
        }
        Ok(begun)
    }
}

impl Started {
    fn is_unfinished(&self, node: &NodeKey) -> bool {
        self.state
            .node_states
            .get(node)
            .is_none_or(|node| !node.state.is_terminal())
    }

    /// Whether the action of a node has run and only a timer or a signal is
    /// missing.
    fn is_waiting(&self, node: &NodeKey) -> bool {
        self.state
            .node_states
            .get(node)
            .is_some_and(|node| node.state == NodeState::Waiting)
    }
}

/// The slots of unfinished nodes that hold a resource or credential.
fn filled(started: &Started) -> BTreeSet<(NodeKey, String)> {
    let slot = |entry: &ExecutionBindingEntryV2| match entry.site() {
        ExecutionBindingSiteV2::Node(node) if started.is_unfinished(node) => {
            Some((node.clone(), entry.slot_key().to_owned()))
        },
        _ => None,
    };
    started
        .contract
        .binding_manifest()
        .into_iter()
        .flat_map(ExecutionBindingManifestV2::entries)
        .filter_map(slot)
        .collect()
}

fn revisions_of(contract: &CheckedExecutionContract) -> PlanFlavorRevisionIds {
    PlanFlavorRevisionIds::new(
        contract.executable_plan_revision_id(),
        contract.worker_flavor_revision_id(),
    )
}

/// The stored state with the pins of `state`. The rest stays as it was written,
/// with whatever a later build may have put there.
fn with_pins(mut stored: Value, state: &ExecutionState) -> Result<Value, ExecutionCarryOverError> {
    let invalid = || ExecutionCarryOverError::InvalidExecution;
    let fields = stored.as_object_mut().ok_or_else(invalid)?;
    for (name, value) in [
        (
            "executable_plan_revision_id",
            serde_json::to_value(state.executable_plan_revision_id),
        ),
        (
            "worker_flavor_revision_id",
            serde_json::to_value(state.worker_flavor_revision_id),
        ),
        ("updated_at", serde_json::to_value(state.updated_at)),
    ] {
        fields.insert(name.to_owned(), value.map_err(|_| invalid())?);
    }
    Ok(stored)
}

fn refused(places: impl IntoIterator<Item = ActivationDiagnostic>) -> ExecutionCarryOverError {
    let places = places
        .into_iter()
        .map(|place| place.with_remediation(REMEDIATION))
        .collect();
    ExecutionCarryOverError::Refused(nebula_error::canonical_diagnostics(places).into_boxed_slice())
}

/// A later build wrote a record in a way that this one does not know.
fn unknown_format() -> ExecutionCarryOverError {
    refused(ActivationDiagnostic::new(
        "EXECUTION_CARRY_OVER:UNSUPPORTED_FORMAT",
        "/workflow",
        "<format-of-this-build>",
        "<format-of-another-build>",
        REMEDIATION,
    ))
}

fn install_failure(error: PlanFlavorRevisionBridgeError) -> ExecutionCarryOverError {
    if error.is_over_record_limits() {
        refused(BuildIncompatibility::TooLarge(Box::new(error)).activation_diagnostics())
    } else {
        ExecutionCarryOverError::RevisionUnavailable(Box::new(error))
    }
}

impl fmt::Debug for ExecutionCarryOverService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExecutionCarryOverService")
            .finish_non_exhaustive()
    }
}
