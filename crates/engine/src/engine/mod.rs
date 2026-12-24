//! Workflow execution engine.
//!
//! Executes workflows using a frontier-based approach: each node is spawned
//! as soon as all its incoming edges are resolved and at least one is activated,
//! rather than waiting for an entire topological level. This enables branching,
//! skip propagation, error routing, and conditional edges.

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet, VecDeque},
    future::Future,
    pin::Pin,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use nebula_action::{ActionError, ActionResult};
use nebula_core::scope::ScopeLevel;
use nebula_core::{
    NodeKey, PortKey, QuestionId, ResourceKey,
    accessor::{Clock, CredentialAccessor, ResourceAccessor, SystemClock},
    id::{ExecutionId, InstanceId, WorkflowId},
    node_key,
};
use nebula_execution::{
    ErrorEnvelope, ExecutionStatus,
    context::ExecutionBudget,
    plan::ExecutionPlan,
    state::{ExecutionState, WaitSignal, WaitWake},
    status::ExecutionTerminationReason,
};
use nebula_expression::ExpressionEngine;
use nebula_metrics::naming::{
    NEBULA_ENGINE_LEASE_CONTENTION_TOTAL, NEBULA_WORKFLOW_EXECUTION_DURATION_SECONDS,
    NEBULA_WORKFLOW_EXECUTIONS_COMPLETED_TOTAL, NEBULA_WORKFLOW_EXECUTIONS_FAILED_TOTAL,
    NEBULA_WORKFLOW_EXECUTIONS_PAUSED_TOTAL, NEBULA_WORKFLOW_EXECUTIONS_STARTED_TOTAL,
    engine_lease_contention_reason,
};
use nebula_metrics::{Counter, Histogram, MetricsRegistry};
use nebula_plugin::{FrozenPluginRegistry, PluginRegistry};
use nebula_workflow::{DependencyGraph, NodeState, WorkflowDefinition};
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use nebula_storage_port::Scope;
use nebula_storage_port::dto::ResumeTarget;
use nebula_storage_port::dto::{ResumeTokenRow, ResumeTokenWaitKind, TokenHash};

// Resume-token minting stores only SHA-256 hashes and zeroizes plaintext bearers.
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use rand::Rng as _;
use secrecy::SecretString;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{
    error::EngineError,
    event::{ExecutionEvent, NodeFailedDetails},
    resolver::ParamResolver,
    resource::{BoundRow, NodeResourceRows, ResourceActivatorRegistry, RowRefusal, SlotRows},
    result::ExecutionResult,
    runtime::ActionRuntime,
};

/// Type alias for the optional event sender.
///
/// Bounded (rather than unbounded) so a slow consumer cannot drive engine
/// memory to unbounded growth. A workflow with ~10k nodes emits ~50k events;
/// the capacity below keeps roughly one in-flight workflow's worth of events
/// buffered per subscriber before the bus starts dropping.
type EventBus = nebula_eventbus::EventBus<ExecutionEvent>;

/// Resource reconciliation could not be started for this engine configuration.
#[cfg(feature = "rotation")]
#[derive(Debug, thiserror::Error)]
pub enum ResourceReconciliationStartupError {
    /// A stored-resource source was configured without its lifecycle manager.
    #[error("stored resources require a resource manager for reconciliation")]
    MissingManager,
    /// The engine already holds a live reconciliation generation.
    #[error("resource reconciliation is already running")]
    AlreadyRunning,
    /// The resource driver rejected its inputs or manager affinity.
    #[error("resource reconciliation driver could not start: {0}")]
    Driver(#[from] nebula_resource::ResourceFanoutSpawnError),
}

/// Stored resource rows one execution activates at once.
const MAX_CONCURRENT_ACTIVATIONS: usize = 8;

/// Activation-time slot identities: registration scope → resource key → identity.
type SlotIdentitiesByScope =
    HashMap<ScopeLevel, HashMap<ResourceKey, nebula_resource::SlotIdentity>>;

/// Projects a storage tenant scope onto the resource acquire scope.
///
/// Storage carries org / workspace ids as opaque strings; an id that does
/// not parse leaves that field unset, so the acquire walk simply cannot
/// reach rows registered at that level. Resource isolation fails closed.
fn resource_acquire_scope_for(scope: &Scope) -> nebula_core::scope::Scope {
    let org_id = nebula_core::OrgId::parse(&scope.org_id).ok();
    let workspace_id = nebula_core::WorkspaceId::parse(&scope.workspace_id).ok();
    if org_id.is_none() || workspace_id.is_none() {
        tracing::warn!(
            target: "nebula_engine",
            org_id_valid = org_id.is_some(),
            workspace_id_valid = workspace_id.is_some(),
            "execution tenant scope is not a typed id; tenant-scoped resources are unreachable"
        );
    }
    nebula_core::scope::Scope {
        org_id,
        workspace_id,
        ..Default::default()
    }
}

/// Resolves which recorded slot identity each resource key maps to for an
/// acquire issued from `scope`.
///
/// Walks the same levels as the registry acquire lookup, most specific
/// first, so a key registered at both a workspace and globally resolves to
/// the workspace row's identity. Cost is proportional to the rows at the
/// levels this scope reaches, not to every tenant's registrations.
fn slot_identities_visible_from(
    ids: &SlotIdentitiesByScope,
    scope: &nebula_core::scope::Scope,
) -> HashMap<ResourceKey, nebula_resource::SlotIdentity> {
    let mut visible = HashMap::new();
    for level in nebula_resource::scope_levels_for_acquire(scope) {
        let Some(rows) = ids.get(&level) else {
            continue;
        };
        for (key, identity) in rows {
            visible
                .entry(key.clone())
                .or_insert_with(|| identity.clone());
        }
    }
    visible
}

/// Default capacity for the engine's event bus. Tuned so a typical
/// interactive workflow (hundreds of nodes) never blocks, while a runaway
/// producer with a dead consumer cannot inflate memory without bound. Spec
/// 28 calls for broadcast to multiple subscribers (storage writer,
/// metrics collector, websocket broadcaster, audit writer) — `EventBus` is
/// the workspace-standard fan-out primitive.
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 1024;

/// Outcome of [`WorkflowEngine::satisfy_signal_waits`].
///
/// Distinguishes "signal waits armed for completion" from "nothing to do"
/// so callers can log counts accurately without treating zero as an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SatisfyOutcome {
    /// `n` signal-driven `Waiting` nodes were armed for completion (their
    /// `next_attempt_at` was set so the follow-up drive's Phase-0b completes
    /// them on the main port).
    Satisfied(usize),
    /// No signal-driven `Waiting` nodes existed — execution was already
    /// satisfied, cancelled, or never had wait nodes.
    NothingToSatisfy,
    /// The execution left the `Paused` state (terminal or `Cancelling`) between
    /// the caller's pre-lease status read and the under-lease reload — a
    /// concurrent Cancel/Terminate won the race. No nodes were touched; the
    /// Resume is moot and the caller should ack it without driving.
    ExecutionNotResumable,
}

/// Outcome of [`WorkflowEngine::cancel_dangling_nodes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelDanglingOutcome {
    /// `n` non-terminal nodes were transitioned to `Cancelled`.
    Cancelled(usize),
    /// Nothing to do — every node is already terminal (idempotent re-delivery),
    /// or the execution reached a non-cancel terminal outcome before the cancel
    /// landed. The caller may ack.
    NothingToCancel,
    /// The execution belongs to another build, whose state this one cannot
    /// read, and nothing was changed. A worker of a build that can read it
    /// carries out the recorded request.
    LeftToItsBuild,
}

/// Default execution-lease TTL.
///
/// Long enough to survive a GC pause or a slow checkpoint write; short
/// enough that a crashed runner's lease expires inside a minute and
/// redelivery doesn't feel stuck. See ADR 0008.
pub const DEFAULT_EXECUTION_LEASE_TTL: Duration = Duration::from_secs(30);

/// Default interval between execution-lease heartbeat renewals.
///
/// Set to `DEFAULT_EXECUTION_LEASE_TTL / 3` so that two consecutive
/// heartbeat misses still leave the lease valid for at least another TTL
/// cycle before acquire-on-expiry can kick in. See ADR 0008.
pub const DEFAULT_EXECUTION_LEASE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

/// How long a frontier may keep running after the host runtime asks it to stop.
///
/// Deliberately shorter than the orchestrator's own dispatch grace, so the
/// engine always reaches its cooperative unwind — releasing the lease — before
/// the orchestrator gives up and drops the dispatch future, which would strand
/// that lease for a full [`DEFAULT_EXECUTION_LEASE_TTL`].
pub const SHUTDOWN_FRONTIER_GRACE: Duration = Duration::from_secs(3);

/// How long [`WorkflowEngine::resume_live`] waits for the live frontier loop
/// to confirm a durable self-arm checkpoint before treating the Resume as
/// undelivered (ADR-0099 W-S2b, P1#1).
///
/// Generously larger than the live loop's longest non-`await` span between two
/// `recv()` polls (one frontier iteration), so a healthy loop always acks
/// inside the window; well under [`DEFAULT_EXECUTION_LEASE_TTL`], so a runner
/// that is genuinely wedged times out here long before its lease expires and
/// B1 reclaim takes over. A timeout resolves to a `Deferred` control-queue
/// outcome, which is safe because Resume redelivery is idempotent — the arm
/// either has not landed (redelivery re-arms) or has landed and a duplicate
/// Resume is a no-op on the already-armed node.
const RESUME_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Bounded capacity of a live frontier loop's resume channel (ADR-0099
/// W-S2b, P1#1). A Resume is rare relative to a loop iteration, so the loop
/// drains each request well before another arrives; the small buffer absorbs
/// a brief burst, and a full channel is treated by [`WorkflowEngine::resume_live`]
/// as no-delivery (defer for B1 reclaim) rather than a blocking send.
const RESUME_CHANNEL_CAPACITY: usize = 8;

/// Type alias for the boxed async credential-refresh function stored on the engine.
///
/// When set, the engine calls this function before dispatching any node that uses
/// credentials, passing the credential ID. The callee is responsible for refreshing
/// the credential (e.g., rotating short-lived tokens) before the action resolves it.
type CredentialRefreshFn = Arc<
    dyn Fn(&str) -> Pin<Box<dyn Future<Output = Result<(), ActionError>> + Send>> + Send + Sync,
>;

struct PlanFlavorRuntime {
    loader: Arc<crate::revision_catalog::PlanFlavorRevisionLoader>,
    registry: Arc<FrozenPluginRegistry>,
    bundles: Arc<dyn nebula_storage_port::store::StartAcceptanceStore>,
}

enum FactoryDispatch<'a> {
    DirectRegistry,
    Frozen {
        factories: &'a HashMap<NodeKey, Arc<dyn nebula_action::ActionFactory>>,
        plan: &'a nebula_plugin::ExecutablePlanRevision,
    },
}

enum NodeFactoryDispatch {
    DirectRegistry {
        factory: Arc<dyn nebula_action::ActionFactory>,
    },
    Frozen {
        factory: Arc<dyn nebula_action::ActionFactory>,
        effect_contract: nebula_action::effect::ActionEffectContract,
        action_version: semver::Version,
    },
}

impl NodeFactoryDispatch {
    /// The factory this node dispatches, whichever path resolved it.
    fn factory(&self) -> &Arc<dyn nebula_action::ActionFactory> {
        match self {
            Self::DirectRegistry { factory } | Self::Frozen { factory, .. } => factory,
        }
    }
}

/// The workflow execution engine.
///
/// Orchestrates graph execution with bounded concurrency, predecessor input
/// resolution, action dispatch, durable state transitions and metrics.
/// Durable turns use a checked recorded graph and frozen factories; direct
/// definition execution remains a separate technical path.
pub struct WorkflowEngine {
    runtime: Arc<ActionRuntime>,
    metrics: MetricsRegistry,
    workflow_executions_started: Counter,
    workflow_executions_completed: Counter,
    workflow_executions_failed: Counter,
    workflow_executions_paused: Counter,
    workflow_execution_duration_seconds: Histogram,
    /// Node registry for node-level metadata and versioning.
    plugin_registry: PluginRegistry,
    /// Closed `kind → typed factory` allowlist for stored-resource-row
    /// activation.
    ///
    /// A persisted resource row carries only a `kind` string plus opaque
    /// JSON; turning it into an admitted typed registration requires an erased
    /// [`ResourceFactory`](crate::ResourceFactory) that already knows its
    /// concrete `R`, canonical configuration schema, and `R::Topology`
    /// (see [`KindActivator`](crate::KindActivator)). The map is
    /// **closed**: a kind is registrable only if a factory was explicitly
    /// inserted; an unknown kind is a wiring fault caught at activation,
    /// never a silent no-op.
    ///
    /// Post ADR-0095 D2, `Plugin::resources()` returns
    /// `Vec<Arc<dyn ResourceFactory>>` — each factory carries both
    /// introspection (`key`, `metadata`, `validate`) and construction
    /// (`register`). The composition root can populate this allowlist
    /// directly from `plugin.resources()` without a separate wiring step.
    ///
    /// Defaults empty (fail-closed: every kind rejected) for engines wired
    /// without resource activation.
    ///
    /// [`plugin_registry`]: Self::plugin_registry
    resource_registrars: ResourceActivatorRegistry,
    /// Engine-owned reverse index `CredentialId → resolved resource rows`
    /// for the per-slot rotation fan-out.
    ///
    /// Always constructed (an empty index is a no-op fan-out), held here
    /// next to [`resource_registrars`] and the
    /// [`resource_manager`](Self::resource_manager) it is driven against
    /// because the three are the resource-rotation triad: the registrar
    /// path [`bind`](nebula_resource::ResourceFanoutIndex::bind)s a row when a
    /// credential resolves into a `#[credential]` slot, and the
    /// `ResourceFanoutDriver` drains it on a rotation/revoke event into the
    /// `Manager` slot ports. No `nebula-resource → nebula-engine` edge: the
    /// index now lives in `nebula-resource` and the rotation signal arrives
    /// via `nebula-eventbus`.
    ///
    /// Feature-gated with the index itself (`rotation`).
    ///
    /// [`resource_registrars`]: Self::resource_registrars
    #[cfg(feature = "rotation")]
    resource_fanout_index: Arc<nebula_resource::ResourceFanoutIndex>,
    /// Live-driver guard for
    /// [`spawn_resource_rotation_fanout`](Self::spawn_resource_rotation_fanout).
    ///
    /// The driver subscribes the credential bus; spawning it
    /// twice would subscribe twice and **double-dispatch every
    /// refresh/revoke** to the resource fan-out (non-idempotent hooks
    /// fire 2×, `RotationOutcome` metrics inflated). The composition root
    /// owns the single spawn, but a defensive structural guard (not a
    /// "remember to call it once" convention) makes a second call a
    /// typed `AlreadyRunning` error rather than a silent double-subscribe.
    /// The generation-qualified claim makes the `&self` method single-driver
    /// under a concurrent double-call while allowing a stopped driver to be
    /// replaced. Qualification prevents a late drop of an old handle from
    /// releasing a newer driver's claim.
    ///
    /// Feature-gated with the index itself (`rotation`).
    #[cfg(feature = "rotation")]
    resource_fanout_generation: Arc<AtomicU64>,
    /// Resolves node parameters (expressions, templates, references) to JSON.
    resolver: ParamResolver,
    /// Optional resource manager for providing resources to actions.
    resource_manager: Option<Arc<nebula_resource::Manager>>,
    /// Extra scope fields merged into each node's resource acquire context
    /// (`org_id`, `workspace_id`) when resources are registered above execution
    /// scope.
    resource_acquire_scope: Option<nebula_core::scope::Scope>,
    /// Per-execution acquire scope (`org_id` / `workspace_id` for this run).
    execution_acquire_scopes: DashMap<ExecutionId, nebula_core::scope::Scope>,
    /// Resolved **collision-free structural** slot identities recorded at
    /// activation, keyed by the registration scope first. Two tenants may
    /// register the same kind with differently shaped bindings; keying by
    /// resource key alone let the later registration overwrite the earlier
    /// one's identity, and the earlier tenant's acquires then missed its own
    /// row.
    resource_slot_identities: RwLock<SlotIdentitiesByScope>,
    /// Frozen slot-identity map per execution (snapshot at run start).
    resource_slot_identities_by_execution:
        DashMap<ExecutionId, Arc<HashMap<ResourceKey, nebula_resource::SlotIdentity>>>,
    /// Lazily activates the stored resource rows a durable execution's
    /// binding manifest names. `None` leaves stored rows inert.
    stored_resources: Option<Arc<crate::resource::StoredResourceActivator>>,
    /// Expression engine stored-row configs are resolved with.
    resource_expr_engine: Arc<ExpressionEngine>,
    /// Per-execution, per-node registry rows of the stored resources the
    /// manifest binds, overlaid on the scope snapshot for that node.
    resource_rows_by_execution: DashMap<ExecutionId, Arc<NodeResourceRows>>,
    /// Exact credential binding closure installed only while a durable execution is driven.
    credential_bindings_by_execution:
        DashMap<ExecutionId, Arc<nebula_execution::ExecutionBindingManifestV2>>,
    /// Owner partition paired with the exact credential binding closure.
    credential_scopes_by_execution: DashMap<ExecutionId, nebula_credential::TenantScope>,
    /// Optional storage-port bundle (execution-state / lease / journal /
    /// node-result / idempotency / checkpoint). `None` puts the engine in
    /// single-process library mode (no coordination seam, no lease).
    stores: Option<crate::store_seam::ExecutionStores>,
    /// Exact catalog and immutable factory snapshot are configured together.
    plan_flavor_runtime: Option<PlanFlavorRuntime>,
    /// Optional credential resolver function for providing credentials to actions.
    credential_resolver: Option<Arc<dyn nebula_credential::CredentialSlotResolver>>,
    /// Optional proactive credential refresh hook.
    ///
    /// When set, the engine calls this before dispatching any node that uses
    /// credentials. The callee is responsible for refreshing the credential so
    /// the resolver returns a fresh snapshot when the action requests it.
    credential_refresh: Option<CredentialRefreshFn>,
    /// Optional event sender for real-time execution monitoring (TUI, logging).
    event_bus: Option<EventBus>,
    /// Injectable clock for deterministic durable-timing paths (retry
    /// deadlines, wait expirations, token issue timestamps).
    ///
    /// Defaults to [`SystemClock`] at construction; override with
    /// [`WorkflowEngine::with_clock`] in tests to make wall-clock-sensitive
    /// timing behaviour deterministic and inspection-ready.
    clock: Arc<dyn Clock>,
    /// Shared per-`ActionKey` rate limiters built from node `rate_limit` policy.
    ///
    /// One bucket per action key per engine, not one per node dispatch: a
    /// per-dispatch bucket would reset on every attempt and enforce nothing
    /// across retries or across nodes sharing an action. The key is the
    /// action key rather than the node key because the policy limits the
    /// downstream service, which is shared by every node invoking it.
    rate_limiters: DashMap<String, Arc<nebula_resilience::rate_limiter::TokenBucket>>,
    /// Stable per-instance identifier used as the execution-lease holder.
    ///
    /// Generated once when constructing [`WorkflowEngine`] via [`InstanceId::new`]
    /// (monotonic ULID). A single process runs exactly one instance id
    /// for its lifetime; restarts rotate it so a post-restart runner
    /// cannot inadvertently inherit a lease from its previous
    /// incarnation. See ADR 0008.
    instance_id: InstanceId,
    /// TTL to apply when acquiring or renewing an execution lease.
    ///
    /// Defaults to [`DEFAULT_EXECUTION_LEASE_TTL`]. Tuned down only in
    /// tests via [`WorkflowEngine::with_lease_ttl`] to shorten
    /// time-based behavior.
    lease_ttl: Duration,
    /// Cancelled when the host runtime begins a graceful stop.
    ///
    /// A parked frontier can sit on a durable timer far longer than a process
    /// is willing to wait, so the host eventually stops waiting and drops the
    /// dispatch future. Dropping it runs `LeaseGuard::drop`, which cannot
    /// `await` and so cannot release — leaving a lease alive for its full TTL
    /// with nobody behind it, and blocking the successor that restarted
    /// precisely to take the work over.
    ///
    /// Observing the stop here instead lets the run unwind *cooperatively*:
    /// release the lease, persist nothing, and return
    /// [`EngineError::ShutdownInterrupted`]. Handover then costs a round trip
    /// rather than a TTL, and no clock is consulted to make it happen.
    ///
    /// Never cancelled unless a host wires it up (see
    /// [`WorkflowEngine::shutdown_token`]), so library-mode callers are
    /// unaffected.
    shutdown: CancellationToken,
    /// Interval between heartbeat renewals while a frontier loop runs.
    ///
    /// Defaults to [`DEFAULT_EXECUTION_LEASE_HEARTBEAT_INTERVAL`]. Tuned
    /// down only in tests via [`WorkflowEngine::with_lease_heartbeat_interval`].
    lease_heartbeat_interval: Duration,
    /// The shortest wait that a turn leaves to the next one, see
    /// [`WorkflowEngine::with_wait_release`]. `None` never does.
    wait_release: Option<Duration>,
    /// Volatile index of in-flight executions this runner owns.
    ///
    /// Published **after** `acquire_and_heartbeat_lease` succeeds — the lease
    /// is the authoritative single-runner fence, so publishing
    /// after the lease prevents an overlapping attempt for the same
    /// [`ExecutionId`] from overwriting the live token. Each entry is
    /// tagged with a monotonically-increasing [`RunningRegistrationId`]
    /// nonce, and the [`RunningRegistration`] guard's `Drop` uses
    /// [`DashMap::remove_if`] to remove only entries that still carry its
    /// own nonce — a defensive guard against an out-of-order drop from a
    /// losing attempt clobbering the winner's registration.
    ///
    /// A turn owns its lease for longer than it is listed here, so the
    /// registry alone cannot deliver every `Cancel`. The recorded request
    /// (`ExecutionStore::request_cancel`) covers the rest, by order: the
    /// consumer records the request before it looks here, and a turn looks
    /// for a recorded request after it was added
    /// ([`register_running`](Self::register_running)) and again after it was
    /// removed ([`release_turn_lease`](Self::release_turn_lease)). Whichever
    /// side is late sees what the other one wrote.
    ///
    /// [`cancel_execution`] looks up the token here and cancels it,
    /// closing the A3 control-queue `Cancel` path into the
    /// cooperative-cancel signal the frontier loop already observes.
    ///
    /// **Not durable.** This map lives only as long as the `WorkflowEngine`
    /// instance. On process crash the entries vanish with the runner; the
    /// durable truth is `executions` + `execution_control_queue`, and the
    /// replacement runner reloads from storage.
    ///
    /// [`execute_workflow`]: Self::execute_workflow
    /// [`resume_execution`]: Self::resume_execution
    /// [`cancel_execution`]: Self::cancel_execution
    running: Arc<DashMap<ExecutionId, RunningEntry>>,
    /// Optional handle for the background credential-refresh reclaim
    /// sweep. When set, dropping the engine aborts the spawned task —
    /// see [`nebula_credential::runtime::ReclaimSweepHandle`] (sub-spec
    /// , ).
    ///
    /// Wired by the composition root via
    /// [`Self::with_credential_reclaim_sweep`] when the deployment has a
    /// durable [`nebula_storage_port::store::RefreshClaimStore`] (Postgres
    /// or SQLite). Single-replica desktop mode without sentinel-event
    /// recording leaves this `None`.
    credential_reclaim_sweep: Option<nebula_credential::runtime::ReclaimSweepHandle>,
}

/// Monotonic per-registration identifier used to fence out-of-order drops
/// from concurrent attempts on the same [`ExecutionId`] ( / #482
/// Copilot review). A `u64` is fine — we'd need billions of registrations
/// per runner lifetime to wrap, and the counter resets on process restart
/// anyway.
type RunningRegistrationId = u64;

/// Process-wide monotonic counter for registration nonces.
static NEXT_REGISTRATION_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "rotation")]
static NEXT_RESOURCE_FANOUT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// A request to a live frontier loop to self-arm its parked signal waits for
/// completion (ADR-0099 W-S2b, P1#1).
///
/// Carries a one-shot `ack` channel the loop fires AFTER it durably
/// checkpoints the self-arm (or learns the arm failed), plus the
/// `resume_target` that selects which parked signal wait(s) to arm (W-S3a).
struct ResumeRequest {
    /// First-party claim; absent only on the technical signal API.
    control: Option<ClaimedControlTurnRequest>,
    /// The loop sends exactly one [`ResumeOutcome`] here once the self-arm
    /// has durably landed or failed. A dropped sender (the loop exited
    /// before replying) resolves the awaiting receiver to `Err`, which
    /// [`WorkflowEngine::resume_live`] maps to [`ResumeDelivery::LoopGone`].
    ack: oneshot::Sender<ResumeOutcome>,
    /// Which parked signal wait this Resume targets (W-S3a). `Some(target)`
    /// arms only the kind+identity match; `None` arms every signal wait (the
    /// W-S2b untargeted behavior).
    resume_target: Option<ResumeTarget>,
}

/// The durable result of a live loop processing a [`ResumeRequest`].
///
/// Sent on the request's `ack` channel STRICTLY after the self-arm
/// checkpoint resolves, so an `Armed` outcome is a durability guarantee, not
/// a "the loop woke up" signal.
#[derive(Debug)]
pub(crate) enum ResumeOutcome {
    /// Command and any arm were committed by the current execution owner.
    Claimed(ClaimedControlTurnOutcome),
    /// The loop armed `count` signal waits and the arm checkpoint landed
    /// durably. The control-queue row may be acked.
    Armed {
        /// Number of signal-`Waiting` nodes armed in this pass.
        count: usize,
    },
    /// The loop woke but found no signal-`Waiting` node to arm (spurious or
    /// already-armed wake). Nothing to do; the row may be acked.
    NothingToArm,
    /// The self-arm checkpoint failed (e.g. the loop lost its lease
    /// mid-iteration: `FencedOut` / `CasConflict`). The arm did NOT land; the
    /// row must NOT be acked.
    ArmFailed,
}

/// The outcome of [`WorkflowEngine::resume_live`] delivering a Resume to a
/// live frontier loop.
///
/// Distinguishes the durable-ack cases (`Acked`) from the no-delivery cases
/// (`NoLiveEntry` / `LoopGone` / `AckTimeout`) so `dispatch_resume` can ack
/// only when the arm is durable and otherwise defer for B1 reclaim.
#[derive(Debug)]
pub(crate) enum ResumeDelivery {
    /// The live loop received the request and replied with a durable
    /// [`ResumeOutcome`].
    Acked(ResumeOutcome),
    /// No live `RunningEntry` exists on this runner (cross-runner or
    /// just-paused), or its resume channel is closed/full — treated as
    /// no-delivery so the Resume defers rather than blocks.
    NoLiveEntry,
    /// A live entry existed and the request was sent, but the loop dropped
    /// the `ack` sender before replying (it exited / panicked) — the arm did
    /// not durably land.
    LoopGone,
    /// The loop did not reply within [`RESUME_ACK_TIMEOUT`] — it is wedged or
    /// far behind. Treated as no-delivery (defer); redelivery is idempotent.
    AckTimeout,
}

/// Value stored in [`WorkflowEngine::running`]. Pairs the live
/// [`CancellationToken`] with the [`RunningRegistrationId`] nonce so the
/// drop guard can use [`DashMap::remove_if`] instead of unconditional
/// `remove`.
///
/// `resume_tx` is the live-frontier resume channel (ADR-0099 W-S2b): a
/// bounded [`mpsc::Sender<ResumeRequest>`] the running loop selects on. A
/// `Resume` command for a still-`Running` execution (its turn goes on beside
/// the signal wait) cannot use the durable satisfy-CAS — that path acquires the lease the live loop already
/// holds (two-writers-one-row). Instead [`WorkflowEngine::resume_live`] sends
/// a [`ResumeRequest`] here; the loop wakes, self-arms the parked signal
/// node(s) under its OWN lease, durably checkpoints the arm, then replies on
/// the request's `ack` channel. The control-queue ack is gated on that
/// durable reply (P1#1), so a crash between the notify and the checkpoint
/// can no longer drop an acked-but-not-landed Resume — the durable row
/// remains the sole source of truth and an un-acked Resume is redelivered.
///
/// [`mpsc::Sender<ResumeRequest>`]: tokio::sync::mpsc::Sender
struct RunningEntry {
    registration_id: RunningRegistrationId,
    token: CancellationToken,
    resume_tx: mpsc::Sender<ResumeRequest>,
}

/// RAII guard that removes an execution from the [`WorkflowEngine::running`]
/// registry when dropped **only if the entry still carries its own
/// [`RunningRegistrationId`]**. Covers the normal exit path and every
/// early-return branch (e.g. heartbeat-lost `EngineError::Leased`) without
/// manually threading a `remove` call through each site. The nonce check
/// prevents a losing attempt from removing the winning attempt's token —
/// see [`WorkflowEngine::running`] doc for the hazard.
struct RunningRegistration {
    running: Arc<DashMap<ExecutionId, RunningEntry>>,
    execution_id: ExecutionId,
    registration_id: RunningRegistrationId,
}

impl Drop for RunningRegistration {
    fn drop(&mut self) {
        // `remove_if` only removes when the predicate matches; if a winner
        // has already published a newer `RunningEntry` we leave theirs
        // intact (fence against the hazard Copilot flagged on #482).
        self.running.remove_if(&self.execution_id, |_k, entry| {
            entry.registration_id == self.registration_id
        });
    }
}

mod checkpoint;
pub use checkpoint::inspect_execution_outputs;
mod failure_cause;
use failure_cause::failure_cause;
mod frontier;
mod handoff;
mod input_ports;
mod listing;
mod outcome;
mod persistence;
mod resume;
mod timer_scan;
pub use listing::execution_listing;
use outcome::*;
pub use resume::{
    ClaimedStartOutcome, ClaimedStartRequest, RecoveryTurnOutcome, RecoveryTurnRequest,
};
pub(crate) use resume::{NextTurn, next_turn};
pub use timer_scan::DEFAULT_TIMER_SCAN_INTERVAL;
mod control_turn;
pub use control_turn::{ClaimedControlTurnOutcome, ClaimedControlTurnRequest};

impl WorkflowEngine {
    /// Create a new engine with the given components.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::Telemetry`] if the shared registry rejects
    /// registration for the canonical workflow metric identities.
    pub fn new(runtime: Arc<ActionRuntime>, metrics: MetricsRegistry) -> Result<Self, EngineError> {
        let workflow_executions_started =
            metrics.counter(NEBULA_WORKFLOW_EXECUTIONS_STARTED_TOTAL)?;
        let workflow_executions_completed =
            metrics.counter(NEBULA_WORKFLOW_EXECUTIONS_COMPLETED_TOTAL)?;
        let workflow_executions_failed =
            metrics.counter(NEBULA_WORKFLOW_EXECUTIONS_FAILED_TOTAL)?;
        let workflow_executions_paused =
            metrics.counter(NEBULA_WORKFLOW_EXECUTIONS_PAUSED_TOTAL)?;
        let workflow_execution_duration_seconds =
            metrics.histogram(NEBULA_WORKFLOW_EXECUTION_DURATION_SECONDS)?;

        let expression_engine = Arc::new(ExpressionEngine::with_cache_size(1024));
        let instance_id = InstanceId::new();
        tracing::info!(
            instance_id = %instance_id,
            "workflow engine starting; lease holder string bound for this process's lifetime"
        );
        Ok(Self {
            runtime,
            metrics,
            workflow_executions_started,
            workflow_executions_completed,
            workflow_executions_failed,
            workflow_executions_paused,
            workflow_execution_duration_seconds,
            plugin_registry: PluginRegistry::new(),
            resource_registrars: ResourceActivatorRegistry::new(),
            #[cfg(feature = "rotation")]
            resource_fanout_index: Arc::new(nebula_resource::ResourceFanoutIndex::new()),
            #[cfg(feature = "rotation")]
            resource_fanout_generation: Arc::new(AtomicU64::new(0)),
            resolver: ParamResolver::new(Arc::clone(&expression_engine)),
            resource_expr_engine: expression_engine,
            stored_resources: None,
            resource_rows_by_execution: DashMap::new(),
            resource_manager: None,
            resource_acquire_scope: None,
            execution_acquire_scopes: DashMap::new(),
            resource_slot_identities: RwLock::new(HashMap::new()),
            resource_slot_identities_by_execution: DashMap::new(),
            credential_bindings_by_execution: DashMap::new(),
            credential_scopes_by_execution: DashMap::new(),
            stores: None,
            plan_flavor_runtime: None,
            credential_resolver: None,
            credential_refresh: None,
            event_bus: None,
            clock: Arc::new(SystemClock),
            rate_limiters: DashMap::new(),
            instance_id,
            shutdown: CancellationToken::new(),
            lease_ttl: DEFAULT_EXECUTION_LEASE_TTL,
            lease_heartbeat_interval: DEFAULT_EXECUTION_LEASE_HEARTBEAT_INTERVAL,
            wait_release: None,
            running: Arc::new(DashMap::new()),
            credential_reclaim_sweep: None,
        })
    }

    /// Signal a cooperative cancel to an in-flight execution this runner owns.
    ///
    /// Returns `true` if the execution's [`CancellationToken`] was found in
    /// this engine's registry and cancelled; `false` if this runner has no
    /// frontier loop for that `execution_id`. A `false` return is not an
    /// error — it is the honest answer for the cross-runner case where a
    /// sibling runner owns the live loop.
    ///
    /// Cancellation is idempotent: calling this twice for the same id while
    /// the loop is still draining is a no-op on the second call. The map
    /// entry is removed when the frontier loop's `RunningRegistration`
    /// guard drops, not by this call — so repeat observers of the token see
    /// the same cancelled state.
    ///
    /// This is the engine-side hook that
    /// [`crate::control_dispatch::EngineControlDispatch`]'s `dispatch_cancel`
    /// calls after the idempotency guard; the durable API-level CAS to
    /// `Cancelled` has already landed on the execution row by the time a
    /// `Cancel` command reaches the consumer (control-queue cancel enqueue path).
    pub fn cancel_execution(&self, execution_id: ExecutionId) -> bool {
        match self.running.get(&execution_id) {
            Some(entry) => {
                entry.value().token.cancel();
                true
            },
            None => false,
        }
    }

    /// Deliver a `Resume` to a LIVE frontier loop owned by THIS runner and
    /// wait for the loop's durable self-arm result (ADR-0099 W-S2b, P1#1).
    ///
    /// Sends a [`ResumeRequest`] to the live `RunningEntry` for
    /// `execution_id`; the loop wakes, self-arms its signal-`Waiting` node(s)
    /// under its OWN lease, durably checkpoints the arm, then replies on the
    /// request's `ack` channel. The returned [`ResumeDelivery`] reports
    /// whether that durable arm landed:
    ///
    /// - [`ResumeDelivery::Acked`] — the loop replied; the inner
    ///   [`ResumeOutcome`] says whether the arm landed (`Armed` /
    ///   `NothingToArm` — durably resolved, may ack) or failed (`ArmFailed` —
    ///   the loop lost its lease mid-iteration; must defer).
    /// - [`ResumeDelivery::NoLiveEntry`] — no live loop on this runner
    ///   (cross-runner / just-paused), or the channel is closed/full. A full
    ///   channel is treated as no-delivery (defer) rather than a blocking
    ///   send, so a backed-up loop never stalls the control consumer.
    /// - [`ResumeDelivery::LoopGone`] — the loop dropped the `ack` sender
    ///   before replying (it exited / panicked); the arm did not land.
    /// - [`ResumeDelivery::AckTimeout`] — no reply within
    ///   [`RESUME_ACK_TIMEOUT`]; the loop is wedged or far behind.
    ///
    /// Routing the Resume through the live loop (rather than writing the row
    /// directly) is load-bearing: a `Running` execution's lease is held by its
    /// own loop, so the durable satisfy-CAS would deadlock/race that owner
    /// (two-writers-one-row). The live loop remains the sole writer of its own
    /// row.
    ///
    /// `Acked(Armed)` is returned ONLY after the live loop durably
    /// checkpointed the arm; every other variant means the arm is not durable,
    /// so the caller must defer (the control-queue row stays un-acked for B1
    /// reclaim). Deferring is always safe: Resume redelivery is idempotent — a
    /// duplicate Resume to an already-armed node is a [`ResumeOutcome::NothingToArm`]
    /// no-op.
    ///
    /// No-live-owner recovery (a `Running` execution with no live loop on ANY
    /// runner) and cross-runner Resume routing/affinity remain a future
    /// (W-S3) slice: today a `NoLiveEntry` simply defers for B1 reclaim.
    pub(crate) async fn resume_live(
        &self,
        execution_id: ExecutionId,
        resume_target: Option<ResumeTarget>,
    ) -> ResumeDelivery {
        // Build the reply channel, then drop the `running` map guard BEFORE
        // awaiting the ack — holding a `DashMap` ref across `.await` could
        // block other shards' access to the same bucket.
        let ack_rx = {
            let (ack_tx, ack_rx) = oneshot::channel();
            let Some(entry) = self.running.get(&execution_id) else {
                return ResumeDelivery::NoLiveEntry;
            };
            // `try_send` (not `send().await`): a full or closed channel is a
            // no-delivery signal, not something to block the control consumer
            // on. Capacity is small (a Resume is rare relative to a loop
            // iteration); a full channel means a prior Resume is still
            // un-drained, so deferring this one and letting B1 redeliver is
            // both safe and idempotent.
            if entry
                .value()
                .resume_tx
                .try_send(ResumeRequest {
                    ack: ack_tx,
                    resume_target,
                    control: None,
                })
                .is_err()
            {
                return ResumeDelivery::NoLiveEntry;
            }
            ack_rx
        };
        match tokio::time::timeout(RESUME_ACK_TIMEOUT, ack_rx).await {
            Ok(Ok(outcome)) => ResumeDelivery::Acked(outcome),
            // The loop dropped the `ack` sender before replying (exited /
            // panicked) — the self-arm checkpoint did not land.
            Ok(Err(_)) => ResumeDelivery::LoopGone,
            Err(_) => ResumeDelivery::AckTimeout,
        }
    }

    /// This engine instance's execution-lease holder identifier.
    ///
    /// Rendered in [`EngineError::Leased`] so operators can see which
    /// runner currently owns an execution. Stable for the lifetime of
    /// this process. See ADR 0008.
    #[must_use]
    pub fn instance_id(&self) -> InstanceId {
        self.instance_id
    }

    /// The token this engine watches for a graceful stop.
    ///
    /// A host runtime cancels it when it begins shutting down; every
    /// in-flight execution then releases its lease and returns
    /// [`EngineError::ShutdownInterrupted`] instead of being dropped with the
    /// lease still held. Executions are redelivered by the successor's reclaim
    /// sweep.
    #[must_use]
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Override the execution-lease TTL.
    ///
    /// Primarily for tests that need to exercise expiry behavior under
    /// `tokio::time::pause()`. Production callers should leave this at
    /// [`DEFAULT_EXECUTION_LEASE_TTL`]; changing it alters redelivery
    /// latency after a hard crash.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_lease_ttl(mut self, ttl: Duration) -> Self {
        self.lease_ttl = ttl;
        self
    }

    /// Return the shared limiter for `action_key`, creating it from `policy`
    /// on first use.
    ///
    /// The limiter is keyed by action key, so concurrent nodes and retries of
    /// the same action draw from one quota. A later node declaring a different
    /// rate for an already-seen action key keeps the first limiter: the
    /// effective policy for an action is its first-seen declaration for the
    /// engine's lifetime, and [`crate::error::codes::RATE_LIMIT_POLICY`]
    /// records the mismatch in the tracing log so an operator can see it
    /// rather than infer it from throttling behavior.
    ///
    /// # Errors
    ///
    /// Returns a setup-refusal envelope when the declared
    /// `max_requests`/`window_secs` pair cannot be represented by
    /// [`nebula_resilience::rate_limiter::TokenBucket`]'s configuration
    /// bounds.
    fn rate_limiter_for_action(
        &self,
        action_key: &str,
        policy: &nebula_workflow::node::RateLimit,
    ) -> Result<Arc<nebula_resilience::rate_limiter::TokenBucket>, ErrorEnvelope> {
        if let Some(existing) = self.rate_limiters.get(action_key) {
            return Ok(Arc::clone(existing.value()));
        }

        let window_secs = policy.window_secs.max(1);
        let refill_rate = f64::from(policy.max_requests) / window_secs as f64;
        let limiter = nebula_resilience::rate_limiter::TokenBucket::new(
            policy.max_requests as usize,
            refill_rate,
        )
        .map_err(|error| {
            // The message is operator-facing and bounded; it names the policy
            // values, never action inputs or credentials.
            setup_refusal(
                nebula_error::ErrorCode::new(crate::error::codes::RATE_LIMIT_POLICY),
                format!(
                    "rate_limit {{ max_requests: {}, window_secs: {} }} is not a valid \
                     limiter configuration: {error}",
                    policy.max_requests, policy.window_secs,
                ),
            )
        })?;

        let limiter = Arc::new(limiter);
        // `entry` rather than `insert` so a racing first dispatcher of the
        // same action key cannot replace the bucket another node already
        // started drawing from.
        let entry = self
            .rate_limiters
            .entry(action_key.to_owned())
            .or_insert_with(|| Arc::clone(&limiter));
        Ok(Arc::clone(entry.value()))
    }

    /// Override the execution-lease heartbeat interval.
    ///
    /// Primarily for tests that need sub-second heartbeats under
    /// `tokio::time::pause()`. Production callers should leave this at
    /// [`DEFAULT_EXECUTION_LEASE_HEARTBEAT_INTERVAL`]. The effective interval
    /// is bounded to one third of the backend-normalized TTL and at least
    /// one millisecond, so overrides cannot disable lease renewal.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_lease_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.lease_heartbeat_interval = interval;
        self
    }

    /// End a turn whose execution has nothing to do for `min_wait` or longer.
    ///
    /// Without it a turn holds its worker slot and its lease until the last
    /// timer of the execution, so a few executions that wait for a day keep a
    /// server from starting others. With it the execution becomes `Paused`,
    /// and the stored row says when it goes on. A shorter wait stays with its
    /// turn, so that it ends on time.
    ///
    /// Set it only where something else starts the next turn once the timer is
    /// due: the recovery of accepted turns, or
    /// [`spawn_timer_scanner`](Self::spawn_timer_scanner). The run method then
    /// returns with [`ExecutionStatus::Paused`].
    #[must_use = "builder methods must be chained or built"]
    pub const fn with_wait_release(mut self, min_wait: Duration) -> Self {
        self.wait_release = Some(min_wait);
        self
    }

    /// Override the wall-clock source used for durable timing paths.
    ///
    /// The engine uses this clock for retry deadlines, wait expirations,
    /// and resume-token issue timestamps — all values that must be
    /// deterministic and comparable across retries and process restarts.
    ///
    /// The default is [`SystemClock`] (real wall time). Inject a
    /// `FakeClock` in unit tests to assert timing behaviour without
    /// sleeping.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Access the node registry.
    pub fn plugin_registry(&self) -> &PluginRegistry {
        &self.plugin_registry
    }

    /// The closed `kind → typed registrar` allowlist.
    ///
    /// This is the only path from a stored resource row (a `kind` string
    /// plus opaque JSON) to an admitted [`ResourceFactory`](crate::ResourceFactory)
    /// registration. A kind is registrable only if a registrar was explicitly
    /// wired in (via [`with_resource_registrars`](Self::with_resource_registrars));
    /// an unknown kind is a wiring fault surfaced at activation, never a
    /// silent no-op . Defaults empty
    /// (fail-closed) when the engine is built without resource activation.
    ///
    /// The activation path (resolving a persisted row's `kind` through
    /// this allowlist) is built on top of this accessor; this method is
    /// the live producer the §M11.5 fan-out / resource activation consumes.
    #[must_use]
    pub fn resource_registrars(&self) -> &ResourceActivatorRegistry {
        &self.resource_registrars
    }

    /// The engine-owned per-slot rotation reverse index.
    ///
    /// This is the `bind` producer for the §M11.5 fan-out: the
    /// resource-activation path (`ResourceActivatorRegistry::register` →
    /// `ResourceFactory::register`, which resolves a credential into a
    /// `#[credential]` slot) records a row here so a later rotation /
    /// revoke fans to exactly that resolved row. It is also the index the
    /// [`spawn_resource_rotation_fanout`](Self::spawn_resource_rotation_fanout)
    /// driver drains. Empty until a row binds — an empty index is a
    /// no-op fan-out, never an error.
    #[cfg(feature = "rotation")]
    #[must_use]
    pub fn resource_fanout_index(&self) -> &Arc<nebula_resource::ResourceFanoutIndex> {
        &self.resource_fanout_index
    }

    /// The fan-out index while a driver spawned by
    /// [`spawn_resource_rotation_fanout`](Self::spawn_resource_rotation_fanout)
    /// with a credential resolver reconciles its rows, `None` otherwise.
    ///
    /// Stored rows register rotation-bound only through this: a
    /// rotation-bound row serves once the fan-out has reread its
    /// credentials, which only a live, resolver-backed driver does.
    #[cfg(feature = "rotation")]
    fn live_resource_fanout(&self) -> Option<&Arc<nebula_resource::ResourceFanoutIndex>> {
        let live = self.resource_fanout_generation.load(Ordering::Acquire) != 0
            && self.credential_resolver.is_some();
        live.then_some(&self.resource_fanout_index)
    }

    /// Start resource reconciliation against the engine's
    /// [`resource_fanout_index`](Self::resource_fanout_index) +
    /// [`resource_manager`](Self::with_resource_manager) to the
    /// credential resolver. An optional event stream accelerates durable
    /// reconciliation; closing it does not stop a resolver-backed driver.
    ///
    /// `credential_bus` is the bus the credential-runtime composition root
    /// publishes on after a refresh CAS-persists fresh material or a credential
    /// is revoked. A `CredentialEvent::Refreshed` drives
    /// `ResourceFanoutIndex::dispatch_refresh`, and `CredentialEvent::Revoked`
    /// drives `dispatch_revoke`, for every resolved resource row that bound the
    /// credential.
    ///
    /// Returns a [`nebula_resource::ResourceFanoutDriver`] handle; **hold
    /// it** for as long as fan-out should run — dropping it aborts the
    /// driver task.
    ///
    /// Returns `Ok(None)` only for a pure-action engine with neither a manager
    /// nor a stored-resource source. An incomplete resource configuration fails
    /// explicitly; a second live driver returns `AlreadyRunning` and subscribes
    /// nothing. The generation is claimed atomically, and is released only after
    /// the driver and its children stop. Join the stopped driver with
    /// [`ResourceFanoutDriver::wait`](nebula_resource::ResourceFanoutDriver::wait)
    /// before starting a replacement or shutting down the resource manager.
    /// Failed startup rolls back only the generation it claimed.
    ///
    /// # Errors
    ///
    /// Returns [`ResourceReconciliationStartupError`] for a stored-resource source
    /// without a manager, an already-running driver, missing driver inputs, or
    /// conflicting manager affinity. Failures are never suppressed as absence.
    ///
    /// No `nebula-resource → nebula-engine` edge: the index is now owned
    /// by `nebula-resource` and rotation signals arrive via
    /// `nebula-eventbus`.
    #[cfg(feature = "rotation")]
    #[must_use = "the returned driver handle must be held; dropping it aborts the fan-out"]
    pub fn spawn_resource_rotation_fanout(
        &self,
        credential_bus: Option<Arc<nebula_eventbus::EventBus<nebula_credential::CredentialEvent>>>,
    ) -> Result<Option<nebula_resource::ResourceFanoutDriver>, ResourceReconciliationStartupError>
    {
        // Only a deployment with a resource manager has anything to fan
        // rotations to. Resolve it *before* claiming the single-shot so a
        // no-manager call does not burn the guard.
        let Some(manager) = self.resource_manager.as_ref() else {
            if self.stored_resources.is_some() {
                tracing::error!(target: "nebula_engine", "stored-resource reconciliation has no manager");
                return Err(ResourceReconciliationStartupError::MissingManager);
            }
            return Ok(None);
        };
        let manager = Arc::clone(manager);

        // Claim the live-driver slot. If it was already set, the driver is
        // already running on its own subscriber —
        // spawning again would double-subscribe and double-dispatch every
        // event, so reject the duplicate without subscribing.
        let generation = loop {
            let generation = NEXT_RESOURCE_FANOUT_GENERATION.fetch_add(1, Ordering::Relaxed);
            if generation != 0 {
                break generation;
            }
        };
        if self
            .resource_fanout_generation
            .compare_exchange(0, generation, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            tracing::debug!(
                target: "nebula_engine",
                "spawn_resource_rotation_fanout called again; fan-out driver \
                 already running — no second subscriber spawned"
            );
            return Err(ResourceReconciliationStartupError::AlreadyRunning);
        }

        let generation_state = Arc::clone(&self.resource_fanout_generation);
        let release_generation: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = generation_state.compare_exchange(
                generation,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        });
        let rollback =
            std::mem::DropGuard::new(Arc::clone(&release_generation), |release| release());
        let driver = match nebula_resource::ResourceFanoutDriver::try_spawn(
            Arc::clone(&self.resource_fanout_index),
            manager,
            self.credential_resolver.clone(),
            credential_bus,
            release_generation,
        ) {
            Ok(driver) => driver,
            Err(error) => {
                tracing::error!(
                    target: "nebula_engine",
                    %error,
                    "resource reconciliation rejected startup configuration"
                );
                return Err(ResourceReconciliationStartupError::Driver(error));
            },
        };
        let _ = std::mem::DropGuard::dismiss(rollback);
        Ok(Some(driver))
    }

    /// Gracefully stop the attached resource manager within `budget`.
    ///
    /// Call once the host has stopped driving executions, so no guard is
    /// still outstanding: half of the budget drains in-flight handles, the
    /// other half lets release workers close instances. Best-effort, like
    /// lease release on shutdown: a failure is logged and the process exits
    /// anyway, which leaves connections to be dropped as after a crash.
    /// Without a manager this is a no-op.
    pub async fn shutdown_resources(&self, budget: Duration) {
        let Some(manager) = &self.resource_manager else {
            return;
        };
        let half = budget / 2;
        let config = nebula_resource::ShutdownConfig::default()
            .with_drain_timeout(half)
            .with_release_queue_timeout(half);
        match manager.graceful_shutdown(config).await {
            Ok(report) => tracing::info!(
                target: "nebula_engine",
                outstanding_handles = report.outstanding_handles_after_drain,
                release_queue_drained = report.release_queue_drained,
                "resource manager stopped"
            ),
            Err(error) => tracing::warn!(
                target: "nebula_engine",
                %error,
                "resource manager did not stop cleanly"
            ),
        }
    }

    /// Attach a resource manager for providing resources to actions.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_resource_manager(mut self, manager: Arc<nebula_resource::Manager>) -> Self {
        #[cfg(feature = "rotation")]
        manager.attach_rotation_index(&self.resource_fanout_index);
        self.resource_manager = Some(manager);
        self
    }

    /// Merge `org_id` / `workspace_id` into the scope used for resource acquire.
    ///
    /// Prefer [`execute_workflow_with_acquire_scope`](Self::execute_workflow_with_acquire_scope)
    /// when each run carries its own tenant; this builder sets the engine default.
    #[must_use]
    pub fn with_resource_acquire_scope(mut self, scope: nebula_core::scope::Scope) -> Self {
        self.resource_acquire_scope = Some(scope);
        self
    }

    /// Merges engine-default and per-run tenant fields for resource acquire.
    ///
    /// Per-run values override the engine default field-by-field; unset run
    /// fields fall back to the engine default.
    fn merged_acquire_scope(
        engine_default: &Option<nebula_core::scope::Scope>,
        run_scope: Option<&nebula_core::scope::Scope>,
    ) -> nebula_core::scope::Scope {
        let default = engine_default.as_ref();
        let run = run_scope;
        nebula_core::scope::Scope {
            org_id: run
                .and_then(|s| s.org_id)
                .or_else(|| default.and_then(|s| s.org_id)),
            workspace_id: run
                .and_then(|s| s.workspace_id)
                .or_else(|| default.and_then(|s| s.workspace_id)),
            ..Default::default()
        }
    }

    fn install_execution_resource_context(
        &self,
        execution_id: ExecutionId,
        workflow_id: WorkflowId,
        run_acquire_scope: Option<nebula_core::scope::Scope>,
    ) {
        let acquire_scope =
            Self::merged_acquire_scope(&self.resource_acquire_scope, run_acquire_scope.as_ref());
        // The snapshot is taken against the same scope bag the node acquire
        // context carries, so each key maps to the identity of the row the
        // registry walk reaches first.
        let lookup_scope = nebula_core::scope::Scope {
            execution_id: Some(execution_id),
            workflow_id: Some(workflow_id),
            ..acquire_scope.clone()
        };
        let slot_snap = self
            .resource_slot_identities
            .read()
            .map(|ids| Arc::new(slot_identities_visible_from(&ids, &lookup_scope)))
            .unwrap_or_else(|err| {
                tracing::error!(
                    target: "nebula_engine",
                    ?err,
                    "resource_slot_identities lock poisoned; empty slot map for execution"
                );
                Arc::new(HashMap::new())
            });
        self.resource_slot_identities_by_execution
            .insert(execution_id, slot_snap);
        self.execution_acquire_scopes
            .insert(execution_id, acquire_scope);
    }

    /// Drops the per-execution resource context installed by
    /// [`install_execution_resource_context`](Self::install_execution_resource_context).
    fn remove_execution_resource_context(&self, execution_id: ExecutionId) {
        self.resource_slot_identities_by_execution
            .remove(&execution_id);
        self.execution_acquire_scopes.remove(&execution_id);
        self.resource_rows_by_execution.remove(&execution_id);
    }

    /// Activate every stored resource `manifest` binds and remember, per
    /// node, which registry row each of its resource slots resolves to.
    ///
    /// A row that fails to activate does not fail the turn: the node that asks
    /// for it gets the reason, and other rows, other slots and other nodes
    /// proceed.
    async fn activate_bound_resources(
        &self,
        execution_id: ExecutionId,
        scope: &Scope,
        manifest: &nebula_execution::ExecutionBindingManifestV2,
        cancel: &CancellationToken,
    ) {
        let rows = self
            .resolve_bound_rows(execution_id, scope, manifest, |_| true, cancel)
            .await;
        if !rows.is_empty() {
            self.resource_rows_by_execution
                .insert(execution_id, Arc::new(rows));
        }
    }

    /// Activates again what `nodes`, about to be retried, could not get for a
    /// reason that passes: a storage outage, a credential being refreshed.
    /// Otherwise a retry in the same turn would only repeat the refusal.
    async fn reactivate_refused_rows(
        &self,
        execution_id: ExecutionId,
        scope: &Scope,
        nodes: &[NodeKey],
        cancel: &CancellationToken,
    ) {
        let Some(rows) = self
            .resource_rows_by_execution
            .get(&execution_id)
            .map(|rows| Arc::clone(rows.value()))
        else {
            return;
        };
        let refused: HashSet<&NodeKey> = nodes
            .iter()
            .filter(|node| rows.get(*node).is_some_and(|slots| slots.may_recover()))
            .collect();
        let manifest = self
            .credential_bindings_by_execution
            .get(&execution_id)
            .map(|manifest| Arc::clone(manifest.value()));
        let Some(manifest) = manifest.filter(|_| !refused.is_empty()) else {
            return;
        };
        let again = self
            .resolve_bound_rows(
                execution_id,
                scope,
                &manifest,
                |node| refused.contains(node),
                cancel,
            )
            .await;
        let mut rows = Arc::unwrap_or_clone(rows);
        rows.extend(again);
        self.resource_rows_by_execution
            .insert(execution_id, Arc::new(rows));
    }

    /// Activates the stored rows `manifest` binds to the nodes `wanted`
    /// selects, and says what each of their resource slots resolves to.
    async fn resolve_bound_rows(
        &self,
        execution_id: ExecutionId,
        scope: &Scope,
        manifest: &nebula_execution::ExecutionBindingManifestV2,
        wanted: impl Fn(&NodeKey) -> bool,
        cancel: &CancellationToken,
    ) -> NodeResourceRows {
        let bound: Vec<_> = manifest
            .entries()
            .iter()
            .filter_map(|entry| match (entry.site(), entry.target()) {
                (
                    nebula_execution::ExecutionBindingSiteV2::Node(node),
                    nebula_execution::ExecutionBindingTargetV2::Resource {
                        resource_id,
                        contract,
                    },
                ) if wanted(node) => Some((node, entry.slot_key(), *resource_id, contract.key())),
                _ => None,
            })
            .collect();
        if bound.is_empty() {
            return NodeResourceRows::new();
        }
        let resolved = |row_of: &dyn Fn(nebula_core::ResourceId) -> BoundRow| {
            let mut nodes: HashMap<&NodeKey, SlotRows> = HashMap::new();
            for (node, slot, resource_id, kind) in &bound {
                nodes.entry(*node).or_default().bind(
                    slot,
                    (*kind).clone(),
                    *resource_id,
                    row_of(*resource_id),
                );
            }
            nodes
                .into_iter()
                .map(|(node, slots)| (node.clone(), Arc::new(slots)))
                .collect()
        };
        let (Some(activator), Some(manager)) = (&self.stored_resources, &self.resource_manager)
        else {
            tracing::warn!(
                target: "nebula_engine::resource_activation",
                %execution_id,
                bound_resources = bound.len(),
                "execution binds stored resources but no activator/manager is configured"
            );
            return resolved(&|_| BoundRow::Refused(RowRefusal::no_activator()));
        };
        let context = crate::resource::ActivationContext {
            registrars: &self.resource_registrars,
            manager,
            credentials: self.credential_resolver.as_deref(),
            expr_engine: &self.resource_expr_engine,
            #[cfg(feature = "rotation")]
            fanout: self.live_resource_fanout(),
        };
        let mut distinct: Vec<(nebula_core::ResourceId, ResourceKey)> = bound
            .iter()
            .map(|(_, _, resource_id, key)| (*resource_id, (*key).clone()))
            .collect();
        distinct.sort_unstable_by_key(|(resource_id, _)| *resource_id);
        distinct.dedup_by(|left, right| left.0 == right.0);
        // A bounded number at once: a manifest may name many rows, and each
        // activation reads storage, resolves credentials and registers.
        let activations: Vec<_> = {
            use futures::StreamExt as _;
            // Built up front (futures do nothing until polled): a closure
            // inside the stream would defeat `Send` inference for callers.
            let pending: Vec<_> = distinct
                .iter()
                .map(|(resource_id, key)| async {
                    let outcome = activator
                        .activate(&context, scope, *resource_id, key, cancel)
                        .await;
                    (*resource_id, outcome)
                })
                .collect();
            futures::stream::iter(pending)
                .buffer_unordered(MAX_CONCURRENT_ACTIVATIONS)
                .collect()
                .await
        };
        let mut activated = HashMap::new();
        for (resource_id, outcome) in activations {
            let row = match outcome {
                Ok(row) => BoundRow::Registered(row.slot_identity),
                Err(error) => {
                    tracing::warn!(
                        target: "nebula_engine::resource_activation",
                        error_code = "ENGINE:RESOURCE_ACTIVATION_FAILED",
                        %execution_id,
                        %resource_id,
                        error = %error,
                        "stored resource could not be activated; nodes binding it cannot acquire it"
                    );
                    BoundRow::Refused(RowRefusal::activation_failed(&error))
                },
            };
            activated.insert(resource_id, row);
        }

        // Every distinct row was activated above, so none is missing here; one
        // that were would be refused, never served by another row of the kind.
        resolved(&|resource_id| {
            activated
                .get(&resource_id)
                .cloned()
                .unwrap_or(BoundRow::Refused(RowRefusal::no_activator()))
        })
    }

    /// Current status of every stored resource row this engine has
    /// activated, for [`ResourceStatusPublisher`](crate::ResourceStatusPublisher).
    ///
    /// Reads only in-memory state (activator rows and the exact manager row
    /// each resolved to); a row whose registry row is gone is left out. A
    /// row whose latest stored version failed to activate is reported as
    /// failed at that version, and so is a row that a bound credential keeps
    /// from serving: revoked, deleted, waiting for a new login or for an
    /// unfinished operation. The last two end on their own once the
    /// credential is usable again.
    #[must_use]
    pub fn resource_status_snapshot(&self) -> crate::resource_status::ResourceStatusView {
        match (&self.stored_resources, &self.resource_manager) {
            (Some(activator), Some(manager)) => {
                crate::resource_status::ResourceStatusView::of(activator, manager)
            },
            _ => crate::resource_status::ResourceStatusView::default(),
        }
    }

    /// Retires activated stored rows whose definition was deleted since.
    ///
    /// Activation retires a deleted row only when an execution names it
    /// again, which after a deletion usually never happens; without this
    /// sweep the row's runtime, connections and credential bindings would
    /// live until the process ends. The worker runs this independently of status
    /// publication, so diagnostic storage cannot block lifecycle maintenance.
    /// A row an activation holds right now is left to that activation.
    pub async fn retire_deleted_resources(&self) {
        let (Some(activator), Some(manager)) = (&self.stored_resources, &self.resource_manager)
        else {
            return;
        };
        let context = crate::resource::ActivationContext {
            registrars: &self.resource_registrars,
            manager,
            credentials: self.credential_resolver.as_deref(),
            expr_engine: &self.resource_expr_engine,
            #[cfg(feature = "rotation")]
            fanout: self.live_resource_fanout(),
        };
        activator.retire_deleted(&context).await;
    }

    /// Activate stored resources from a store for durable executions.
    ///
    /// Requires a resource manager ([`with_resource_manager`](Self::with_resource_manager))
    /// and, for rows that bind credentials, a credential resolver
    /// ([`with_credential_resolver`](Self::with_credential_resolver)).
    #[must_use = "builder methods must be chained or built"]
    pub fn with_stored_resources(
        mut self,
        activator: crate::resource::StoredResourceActivator,
    ) -> Self {
        self.stored_resources = Some(Arc::new(activator));
        self
    }

    /// Record a resolved **collision-free structural** slot identity for a
    /// resource key (activation-time).
    ///
    /// The recorded [`SlotIdentity`](nebula_resource::SlotIdentity) is the
    /// exact structural key `Manager::register_resolved` derived for the same
    /// resolved `(slot, credential)` bindings, so the action-time acquire
    /// path addresses the *same* registry row (no digest aliasing across
    /// tenants). `scope` is the level the row was registered at; an execution
    /// sees the identity recorded at the most specific level its acquire
    /// scope reaches.
    pub fn record_resource_slot_identity(
        &self,
        scope: ScopeLevel,
        key: ResourceKey,
        slot_identity: nebula_resource::SlotIdentity,
    ) {
        match self.resource_slot_identities.write() {
            Ok(mut ids) => {
                ids.entry(scope).or_default().insert(key, slot_identity);
            },
            Err(err) => {
                tracing::error!(
                    target: "nebula_engine",
                    ?err,
                    ?scope,
                    %key,
                    ?slot_identity,
                    "resource_slot_identities lock poisoned; slot identity not recorded"
                );
            },
        }
    }

    /// Live-register a resource kind and record its slot identity for acquire.
    ///
    /// Callers should prefer this over
    /// [`ResourceActivatorRegistry::register`](crate::ResourceActivatorRegistry::register)
    /// alone so action-time resource handles address the same
    /// `slot_identity` as the manager registry row.
    ///
    /// # Errors
    ///
    /// Same as [`ResourceActivatorRegistry::register`].
    pub async fn register_resource(
        &self,
        kind: &str,
        manager: &nebula_resource::Manager,
        request: crate::RegisterRequest<'_>,
    ) -> Result<(), crate::RegistrarError> {
        let scope = request.scope.clone();
        let outcome = self
            .resource_registrars
            .register(kind, manager, request)
            .await?;
        self.record_resource_slot_identity(scope, outcome.resource_key, outcome.slot_identity);
        Ok(())
    }

    /// Live-register under `rotation`, bind the fan-out index, and record slot identity.
    ///
    /// # Errors
    ///
    /// Same as [`ResourceActivatorRegistry::register_and_bind`].
    #[cfg(feature = "rotation")]
    pub async fn register_resource_and_bind(
        &self,
        kind: &str,
        manager: &nebula_resource::Manager,
        request: crate::RegisterRequest<'_>,
        fanout_index: Option<&Arc<nebula_resource::ResourceFanoutIndex>>,
    ) -> Result<(), crate::RegistrarError> {
        let scope = request.scope.clone();
        let outcome = self
            .resource_registrars
            .register_and_bind(kind, manager, request, fanout_index)
            .await?;
        self.record_resource_slot_identity(scope, outcome.resource_key, outcome.slot_identity);
        Ok(())
    }

    /// Thread in the closed `kind → typed registrar` allowlist.
    ///
    /// `impl Plugin` is the runtime source of truth for *what* a plugin
    /// contributes (`actions()` / `resources()` / `credentials()` —
    /// INTEGRATION_MODEL, "Plugin packaging" §). But `Plugin::resources()`
    /// yields admitted `Arc<dyn ResourceFactory>` entries. Each factory owns
    /// the concrete resource/topology constructors and caches metadata whose
    /// schema was derived from that resource's `Config` type. The composition
    /// root inserts those factories into the closed
    /// [`ResourceActivatorRegistry`] and threads it here. Scope is
    /// row/activation context, not a
    /// plugin-declaration field, and is supplied per-call via
    /// [`RegisterRequest`](crate::RegisterRequest) — never defaulted, since
    /// a wrong scope is an isolation hole.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_resource_registrars(mut self, registrars: ResourceActivatorRegistry) -> Self {
        self.resource_registrars = registrars;
        self
    }

    /// Wire a resolved plugin's actions into the engine's executable registry.
    ///
    /// Registers every action factory declared by `plugin` into the engine's
    /// live [`ActionRegistry`](crate::ActionRegistry) (making those actions
    /// dispatchable) **and** records the plugin in the engine's
    /// [`PluginRegistry`] (making its metadata queryable).
    ///
    /// # Idempotency / duplicate policy
    ///
    /// - Registering the **same plugin key** twice is rejected with
    ///   `PluginWiringError::DuplicatePlugin`.
    /// - If any **action key** contributed by the plugin already exists in the
    ///   `ActionRegistry`, wiring is aborted before any mutation and
    ///   `PluginWiringError::DuplicateActionKey` is returned.
    ///
    /// # Out of scope (explicit deferrals)
    ///
    /// Resource and credential wiring are not handled here; see
    /// `crate::plugin_wiring::PluginWiringError` doc for rationale. Actions
    /// that require no resources or credentials work end-to-end via this path.
    ///
    /// # Errors
    ///
    /// Returns `PluginWiringError` on duplicate plugin or duplicate action key.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use std::sync::Arc;
    ///
    /// use nebula_engine::{Plugin, PluginManifest, ResolvedPlugin, WorkflowEngine};
    /// # use nebula_engine::{
    /// #     ActionRegistry, ActionRuntime, DataPassingPolicy, InProcessRunner,
    /// # };
    /// # use nebula_action::result::ActionResult;
    /// # use nebula_metrics::MetricsRegistry;
    ///
    /// // A minimal plugin only needs to surface its manifest.
    /// #[derive(Debug)]
    /// struct EchoPlugin(PluginManifest);
    /// impl Plugin for EchoPlugin {
    ///     fn manifest(&self) -> &PluginManifest {
    ///         &self.0
    ///     }
    /// }
    ///
    /// # let registry = Arc::new(ActionRegistry::new());
    /// # let runner = Arc::new(InProcessRunner::new());
    /// # let metrics = MetricsRegistry::new();
    /// # let runtime = Arc::new(
    /// #     ActionRuntime::try_new(registry, runner, DataPassingPolicy::default(), metrics.clone())
    /// #         .unwrap(),
    /// # );
    /// let manifest = PluginManifest::builder("echo", "Echo").build().unwrap();
    /// let plugin = Arc::new(ResolvedPlugin::from(EchoPlugin(manifest)).unwrap());
    ///
    /// let engine = WorkflowEngine::new(runtime, metrics)?.with_plugin(plugin)?;
    ///
    /// assert!(engine.plugin_registry().contains(&"echo".parse().unwrap()));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn with_plugin(
        mut self,
        plugin: Arc<nebula_plugin::ResolvedPlugin>,
    ) -> Result<Self, crate::plugin_wiring::PluginWiringError> {
        use crate::plugin_wiring::PluginWiringError;

        let plugin_key = plugin.key().clone();

        // Guard: duplicate plugin key in the plugin registry.
        if self.plugin_registry.contains(&plugin_key) {
            tracing::warn!(
                target: "nebula_engine::plugin_wiring",
                plugin_key = %plugin_key,
                "with_plugin: rejected duplicate plugin key"
            );
            return Err(PluginWiringError::DuplicatePlugin { plugin_key });
        }

        // Guard: pre-flight check for duplicate action keys before any mutation.
        // `ActionRegistry::get_factory` uses `&self` (interior-mutable DashMap),
        // so we can probe without taking ownership of the registry.
        for (action_key, _factory) in plugin.actions() {
            if self.runtime.registry().get_factory(action_key).is_some() {
                tracing::warn!(
                    target: "nebula_engine::plugin_wiring",
                    plugin_key = %plugin_key,
                    action_key = %action_key,
                    "with_plugin: rejected duplicate action key"
                );
                return Err(PluginWiringError::DuplicateActionKey {
                    plugin_key,
                    action_key: action_key.clone(),
                });
            }
        }

        // on_load runs before any mutation: a failing hook aborts wiring with
        // nothing registered (atomicity). ADR-0095 D2 load contract.
        plugin.plugin().on_load().map_err(|source| {
            tracing::warn!(
                target: "nebula_engine::plugin_wiring",
                plugin_key = %plugin_key,
                error = %source,
                "with_plugin: on_load hook failed — wiring aborted"
            );
            PluginWiringError::OnLoad {
                plugin_key: plugin_key.clone(),
                source,
            }
        })?;

        // on_load succeeded — commit the registrations.
        let span = tracing::info_span!(
            "nebula_engine::plugin_wiring::with_plugin",
            plugin_key = %plugin_key,
        );
        let _guard = span.enter();

        for (metadata, factory) in plugin.action_definitions() {
            let action_key = metadata.base().key();
            debug_assert!(Arc::ptr_eq(metadata, factory.definition()));
            self.runtime
                .registry()
                .register_factory(Arc::clone(factory));
            tracing::debug!(
                target: "nebula_engine::plugin_wiring",
                %action_key,
                "registered action factory from plugin"
            );
        }

        // Register into the plugin registry for metadata / catalog queries.
        // Both guards above confirmed the key is absent; surface any unexpected
        // registry fault as a typed error rather than a panic.
        self.plugin_registry
            .register(plugin)
            .map_err(|_| PluginWiringError::DuplicatePlugin {
                plugin_key: plugin_key.clone(),
            })?;

        tracing::info!(
            target: "nebula_engine::plugin_wiring",
            plugin_key = %plugin_key,
            "plugin wired into engine"
        );

        Ok(self)
    }

    /// Attach a credential resolver for providing credentials to actions.
    ///
    /// The resolver receives only tenant-scoped, manifest-authorized requests
    /// and returns an opaque projected guard. When not set, actions receive the
    /// default no-op accessor, which denies all credential access.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_credential_resolver(
        mut self,
        resolver: Arc<dyn nebula_credential::CredentialSlotResolver>,
    ) -> Self {
        self.credential_resolver = Some(resolver);
        self
    }

    /// Attach a proactive credential refresh hook.
    ///
    /// When set, the engine calls `refresh_fn(credential_id)` before dispatching
    /// any node whose resolver is configured. This allows short-lived credentials
    /// (OAuth tokens, STS sessions) to be renewed before the action consumes them.
    ///
    /// The refresh is best-effort: errors are logged but do not abort execution.
    /// The function is injected by the caller — the engine has no knowledge of
    /// the underlying credential store or rotation strategy.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use nebula_engine::WorkflowEngine;
    /// use nebula_action::ActionError;
    /// # use std::sync::Arc;
    /// # use nebula_engine::{
    /// #     ActionRegistry, ActionRuntime, DataPassingPolicy, InProcessRunner,
    /// # };
    /// # use nebula_action::result::ActionResult;
    /// # use nebula_metrics::MetricsRegistry;
    /// # let registry = Arc::new(ActionRegistry::new());
    /// # let runner = Arc::new(InProcessRunner::new());
    /// # let metrics = MetricsRegistry::new();
    /// # let runtime = Arc::new(
    /// #     ActionRuntime::try_new(registry, runner, DataPassingPolicy::default(), metrics.clone())
    /// #         .unwrap(),
    /// # );
    /// let engine = WorkflowEngine::new(runtime, metrics)?;
    /// let engine_id = engine.instance_id();
    ///
    /// // A real hook rotates short-lived material before the node runs; this
    /// // no-op leaves the credential as-is.
    /// let engine = engine.with_credential_refresh(|id: &str| {
    ///     let id = id.to_owned();
    ///     async move {
    ///         let _ = id;
    ///         Ok::<(), ActionError>(())
    ///     }
    /// });
    ///
    /// // The builder consumes and returns the same engine instance.
    /// assert_eq!(engine.instance_id(), engine_id);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use = "builder methods must be chained or built"]
    pub fn with_credential_refresh<F, Fut>(mut self, refresh_fn: F) -> Self
    where
        F: Fn(&str) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), ActionError>> + Send + 'static,
    {
        self.credential_refresh = Some(Arc::new(move |id: &str| {
            Box::pin(refresh_fn(id))
                as Pin<Box<dyn Future<Output = Result<(), ActionError>> + Send>>
        }));
        self
    }

    /// Attach the background credential refresh reclaim sweep handle.
    ///
    /// Per sub-spec + the engine spawns a periodic task that
    /// calls the owner-qualified `RefreshClaimReclaimer`, which atomically
    /// accounts `RefreshInFlight` poison and commits the threshold-driven
    /// credential transition. It publishes `CredentialEvent::ReauthRequired`
    /// only after the durable transition is confirmed.
    ///
    /// The composition root constructs the handle via
    /// [`nebula_credential::runtime::ReclaimSweepHandle::spawn`] and
    /// passes it here. Storing the handle on the engine ensures the
    /// task is aborted when the engine drops (clean shutdown).
    #[must_use = "builder methods must be chained or built"]
    pub fn with_credential_reclaim_sweep(
        mut self,
        handle: nebula_credential::runtime::ReclaimSweepHandle,
    ) -> Self {
        self.credential_reclaim_sweep = Some(handle);
        self
    }

    /// Set the storage-port bundle for persistent execution state.
    ///
    /// When set, the engine persists execution state after creation and
    /// after each node completes through these scoped port handles (state
    /// CAS via [`nebula_storage_port::TransitionBatch`], lease fencing,
    /// node results, idempotency) and threads its lease
    /// [`nebula_storage_port::FencingToken`] into every committed batch.
    /// Without it, state is in-memory only (single-process library mode).
    #[must_use = "builder methods must be chained or built"]
    pub fn with_execution_stores(mut self, stores: crate::store_seam::ExecutionStores) -> Self {
        self.stores = Some(stores);
        self
    }

    /// Configure exact revisions, retained factories, and execution-owned bundles.
    /// The bundle reader must use the same backend as the execution stores.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_plan_flavor_runtime(
        mut self,
        loader: Arc<crate::revision_catalog::PlanFlavorRevisionLoader>,
        registry: Arc<FrozenPluginRegistry>,
        bundles: Arc<dyn nebula_storage_port::store::StartAcceptanceStore>,
    ) -> Self {
        self.plan_flavor_runtime = Some(PlanFlavorRuntime {
            loader,
            registry,
            bundles,
        });
        self
    }

    /// Worker routing identity derived from the exact configured factory snapshot.
    #[must_use]
    pub fn worker_flavor_context(&self) -> Option<nebula_plugin::WorkerFlavorContext> {
        self.plan_flavor_runtime
            .as_ref()
            .map(|runtime| nebula_plugin::WorkerFlavorContext::from_registry(&runtime.registry))
    }

    /// Attach an event bus for real-time execution monitoring.
    ///
    /// When set, the engine publishes [`ExecutionEvent`]s for node
    /// lifecycle transitions (started, completed, failed, skipped) and
    /// execution completion. Used by the CLI TUI for live monitoring and
    /// by the spec 28 subscribers (storage writer, metrics
    /// collector, websocket broadcaster, audit writer).
    ///
    /// The bus fans out to every subscriber independently — each gets a
    /// bounded queue sized per bus construction. Slow subscribers drop
    /// events (they can observe the drop via their own `Subscriber`), the
    /// engine never blocks.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_event_bus(mut self, bus: EventBus) -> Self {
        self.event_bus = Some(bus);
        self
    }

    /// Emit an execution event if a bus is configured.
    ///
    /// Hot path is one `broadcast::send` plus the bus's own accounting —
    /// a dead or backed-up subscriber surfaces as a drop in its
    /// `EventBusStats::dropped_count`, never as back-pressure on the
    /// engine itself.
    pub(crate) fn emit_event(&self, event: ExecutionEvent) {
        if let Some(bus) = &self.event_bus {
            let _ = bus.emit(event);
        }
    }

    /// Emit [`ExecutionEvent::FrontierIntegrityViolation`] when the    /// guard has populated a non-terminal payload. Called at every finish
    /// site *before* [`ExecutionEvent::ExecutionFinished`]; isolating it in
    /// one helper keeps that ordering contract in a single place.
    ///
    /// Unlike [`Self::emit_event`], this helper escalates a dropped event
    /// to `tracing::error!` — the integrity violation is the one event
    /// whose contract is "operators must see it", so a slow consumer
    /// leaves an attributable log record instead of a `warn!` drop.
    fn emit_frontier_integrity_if_violated(
        &self,
        execution_id: ExecutionId,
        non_terminal_nodes: Option<Vec<(NodeKey, NodeState)>>,
    ) {
        let Some(non_terminal_nodes) = non_terminal_nodes else {
            return;
        };
        let non_terminal_count = non_terminal_nodes.len();
        let event = ExecutionEvent::FrontierIntegrityViolation {
            execution_id,
            non_terminal_nodes,
        };
        let Some(bus) = &self.event_bus else {
            return;
        };
        if !matches!(bus.emit(event), nebula_eventbus::PublishOutcome::Sent) {
            tracing::error!(
                %execution_id,
                non_terminal_count,
                "frontier integrity violation event dropped by event bus (slow subscriber)"
            );
        }
    }

    /// Replay a workflow execution from a specific node.
    ///
    /// Nodes upstream of `replay_from` use pinned (stored) outputs.
    /// Nodes at and downstream are re-executed.
    ///
    /// # Lease semantics (intentional, ROADMAP §M2.2 / T5)
    ///
    /// `replay_execution` mints a **fresh** `ExecutionId` per call and
    /// runs the frontier loop without acquiring a lease — there is no
    /// `acquire_and_heartbeat_lease` call on this path. The replay is
    /// a new logical execution: it does not contend with a sibling
    /// runner that holds the lease for the source execution, and it
    /// has its own (fresh) lease-less identity. This invariant is
    /// locked down by the `replay_does_not_contend_for_held_lease`
    /// integration test in `crates/engine/tests/lease_takeover.rs`.
    pub async fn replay_execution(
        &self,
        scope: &Scope,
        workflow: &WorkflowDefinition,
        plan: nebula_execution::ReplayPlan,
        budget: ExecutionBudget,
    ) -> Result<ExecutionResult, EngineError> {
        budget
            .validate_for_execution()
            .map_err(|msg| EngineError::PlanningFailed(msg.to_string()))?;

        let execution_id = ExecutionId::new();
        let started = Instant::now();

        // Build graph and node map.
        let graph = self.dependency_graph(workflow)?;
        let node_ids: Vec<NodeKey> = workflow.nodes.iter().map(|n| n.id.clone()).collect();
        let node_map: HashMap<NodeKey, &nebula_workflow::NodeDefinition> =
            workflow.nodes.iter().map(|n| (n.id.clone(), n)).collect();

        // Build both predecessor AND successor maps.
        //
        // - Predecessors are needed to compute seeds: a node whose entire incoming edge set is
        //   pinned is ready to start.
        // - Successors are needed by `ReplayPlan::partition_nodes` to forward-traverse from
        //   `replay_from` and identify the re-run set. Issue #254 — the old predecessor-only
        //   partition classified unrelated sibling branches as rerun, duplicating their side
        //   effects on every replay.
        let mut predecessors: HashMap<NodeKey, Vec<NodeKey>> = HashMap::new();
        let mut successors: HashMap<NodeKey, Vec<NodeKey>> = HashMap::new();
        for conn in &workflow.connections {
            predecessors
                .entry(conn.to_node.clone())
                .or_default()
                .push(conn.from_node.clone());
            successors
                .entry(conn.from_node.clone())
                .or_default()
                .push(conn.to_node.clone());
        }

        // Partition nodes into pinned (use stored outputs) and rerun.
        let (pinned, _rerun) = plan.partition_nodes(&node_ids, &successors);

        // Pre-populate outputs with pinned values.
        //
        // The `ReplayPlan` contract requires `pinned_outputs` to be
        // complete for every pinned node. Iterate the set and fail
        // loudly on a missing entry — this surfaces stale or
        // incomplete plans at replay start instead of letting the
        // frontier loop silently feed `Null` to a downstream node. The
        // previous filter-in-map-keys approach hid missing pins the
        // same way `#[serde(skip)]` on `pinned_outputs` did (#253).
        let outputs: Arc<DashMap<NodeKey, serde_json::Value>> = Arc::new(DashMap::new());
        for node_key in &pinned {
            let Some(output) = plan.pinned_outputs.get(node_key) else {
                return Err(EngineError::PlanningFailed(format!(
                    "replay plan is missing pinned output for node {node_key}; \
                     every node in the partition's pinned set must have a stored output"
                )));
            };
            outputs.insert(node_key.clone(), output.clone());
        }

        // Build execution state — mark pinned nodes as Completed via
        // the versioned transition API so downstream CAS readers see
        // the version move (issue #255).
        let mut exec_state = ExecutionState::new(execution_id, workflow.id, &node_ids);
        exec_state.transition_status(ExecutionStatus::Running)?;
        // Use override inputs if provided — computed up front so the
        // same value is persisted on the execution state (issue #311)
        // and fed to the frontier loop.
        let input = plan
            .input_overrides
            .get(&plan.replay_from)
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        exec_state.set_workflow_input(input.clone());
        // Persist the budget so a later resume of this replayed
        // execution honours the same limits (issue #289).
        exec_state.set_budget(budget.clone());
        for node_key in &pinned {
            // Pinned nodes are forced through Ready→Running→Completed for
            // bookkeeping; the transitions are best-effort. A rejected one
            // (e.g. unexpected current state) is non-fatal because the node
            // was already completed in a prior run, but it is logged so the
            // divergence is visible.
            for target in [NodeState::Ready, NodeState::Running, NodeState::Completed] {
                if let Err(error) = exec_state.transition_node(node_key.clone(), target) {
                    tracing::warn!(
                        %execution_id,
                        %node_key,
                        ?target,
                        error = %error,
                        "replay: pinned node bookkeeping transition rejected"
                    );
                }
            }
        }

        let semaphore = Arc::new(Semaphore::new(budget.max_concurrent_nodes));
        let cancel_token = CancellationToken::new();
        // Replay is lease-less and not published into the `running` registry,
        // so no `Resume` can target it. Drop the Sender immediately: the
        // receiver's first `recv()` then yields `None` (the
        // `ResumeChannelClosed` no-op arm), satisfying `run_frontier`'s
        // contract without ever delivering a Resume.
        let mut resume_rx = {
            let (_resume_tx, resume_rx) = mpsc::channel::<ResumeRequest>(1);
            resume_rx
        };
        let mut repo_version = 0u64;

        // Determine seed nodes: nodes in rerun set whose predecessors are all pinned.
        let seed_nodes: Vec<NodeKey> = node_ids
            .iter()
            .filter(|n| !pinned.contains(*n))
            .filter(|n| {
                predecessors
                    .get(*n)
                    .is_none_or(|preds| preds.iter().all(|p| pinned.contains(p))) // no predecessors = entry node
            })
            .cloned()
            .collect();

        let error_strategy = workflow.config.error_strategy;
        let workflow_retry_policy = workflow.config.retry_policy.clone();

        // Run the frontier loop — same as execute_workflow, just different seed + pre-populated
        // outputs.
        let failed_node = self
            .run_frontier(
                scope,
                &graph,
                &node_map,
                FactoryDispatch::DirectRegistry,
                &outputs,
                &semaphore,
                &cancel_token,
                &mut resume_rx,
                &mut exec_state,
                execution_id,
                workflow.id,
                &input,
                &mut repo_version,
                // replay_execution is intentionally lease-less (no
                // fencing token); checkpoints take the legacy path.
                None,
                &budget,
                &started,
                Duration::ZERO,
                error_strategy,
                workflow_retry_policy,
                seed_nodes,
                HashMap::new(),
                HashMap::new(),
            )
            .await;

        self.runtime.clear_execution_output_totals(execution_id);

        let failed_node = failed_node?;
        let elapsed = started.elapsed();
        let FinalStatusDecision {
            status: final_status,
            termination_reason,
            integrity_violation,
        } = settle_final_status(&failed_node, &cancel_token, &mut exec_state);

        self.emit_frontier_integrity_if_violated(execution_id, integrity_violation);
        tracing::info!(
            target = "engine",
            %execution_id,
            ?final_status,
            ?termination_reason,
            ?elapsed,
            "execution_finished"
        );
        self.emit_event(ExecutionEvent::ExecutionFinished {
            execution_id,
            success: final_status == ExecutionStatus::Completed,
            elapsed,
            termination_reason: termination_reason.clone(),
        });

        let node_outputs: HashMap<NodeKey, serde_json::Value> = outputs
            .iter()
            .map(|r| (r.key().clone(), r.value().clone()))
            .collect();

        let node_errors: HashMap<NodeKey, String> = exec_state
            .node_states
            .iter()
            .filter_map(|(id, ns)| {
                // Projected for the in-process result surface: `Display` renders the typed code
                // plus the bounded, framework-authored message, so it cannot carry the failed
                // action's own text into a caller.
                ns.error_message
                    .as_ref()
                    .map(|error| (id.clone(), error.to_string()))
            })
            .collect();

        Ok(ExecutionResult {
            execution_id,
            status: final_status,
            node_outputs,
            node_errors,
            duration: elapsed,
            termination_reason,
        })
    }

    /// Acquire the execution lease and spawn a heartbeat task.
    ///
    /// Implements the ADR 0008 lease lifecycle: the engine is the
    /// authoritative "who runs this execution right now" signal. Second
    /// runners find a live lease and return [`EngineError::Leased`]
    /// rather than dispatch nodes in parallel.
    ///
    /// On success, returns a [`LeaseGuard`] that must be shut down with
    /// [`LeaseGuard::shutdown`] after the frontier loop exits. The guard
    /// also exposes [`LeaseGuard::heartbeat_lost`] so the caller can
    /// detect stolen / expired leases and refuse to persist further
    /// state (a durability invariant).
    ///
    /// Returns `Ok(None)` when no storage stores are configured — in
    /// that mode the engine is a single-process library with no
    /// coordination seam, and the caller proceeds without a lease.
    async fn acquire_and_heartbeat_lease(
        &self,
        scope: &Scope,
        execution_id: ExecutionId,
        frontier_cancel: CancellationToken,
    ) -> Result<Option<LeaseGuard>, EngineError> {
        let holder = self.instance_id.to_string();
        let (ttl, heartbeat_interval) = self.execution_lease_policy();

        // Lease acquisition on the port store (`ExecutionStore::acquire_lease`
        // returns the fencing token threaded into every commit). When no
        // stores are configured — single-process library mode — no lease is
        // taken and the caller gets `Ok(None)`. A live lease held by another
        // runner surfaces as `EngineError::Leased`.
        let backend: crate::store_seam::LeaseBackend = if let Some(stores) = self.stores.clone() {
            let token = stores
                .execution
                .acquire_lease(scope, &execution_id.to_string(), &holder, ttl)
                .await
                .map_err(|source| EngineError::LeaseAcquisition { source })?;
            let Some(token) = token else {
                let labels = self
                    .metrics
                    .interner()
                    .single("reason", engine_lease_contention_reason::ALREADY_HELD);
                self.metrics
                    .counter_labeled(NEBULA_ENGINE_LEASE_CONTENTION_TOTAL, &labels)?
                    .inc();
                tracing::warn!(
                    %execution_id,
                    %holder,
                    "execution lease is held by another runner; refusing to dispatch (§12.2, #325)"
                );
                return Err(EngineError::Leased {
                    execution_id,
                    holder,
                });
            };
            crate::store_seam::LeaseBackend::new(stores.execution.clone(), scope.clone(), token)
        } else {
            // No storage seam configured — single-process library mode,
            // proceed without a lease.
            return Ok(None);
        };

        tracing::debug!(
            %execution_id,
            %holder,
            ttl_secs = ttl.as_secs(),
            heartbeat_secs = heartbeat_interval.as_secs(),
            "execution lease acquired"
        );

        Ok(Some(self.spawn_lease_guard(
            backend,
            execution_id,
            holder,
            frontier_cancel,
        )))
    }

    /// Adopt a lease a durable handoff already minted and run the same
    /// heartbeat loop an acquired lease gets.
    ///
    /// The handoff (a control-start acceptance or a turn recovery) acquires
    /// the lease and records the turn in one transaction; the engine must
    /// drive the turn under that fence rather than acquire again — a live
    /// lease blocks acquisition outright, even for the same holder. Renewal
    /// and release are fence-gated, so the holder string recorded at handoff
    /// time never gates this engine's ownership; the fence does.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::PlanningFailed`] when no execution stores are
    /// configured: a handoff fence without a storage seam is a wiring bug,
    /// not a library-mode fallback.
    /// Returns [`EngineError::Leased`] if the fence has expired or been replaced,
    /// and [`EngineError::LeaseAdoption`] if its initial renewal cannot be confirmed.
    async fn adopt_handoff_lease(
        &self,
        scope: &Scope,
        execution_id: ExecutionId,
        fence: nebula_storage_port::FencingToken,
        frontier_cancel: CancellationToken,
    ) -> Result<LeaseGuard, EngineError> {
        let stores = self.stores.clone().ok_or_else(|| {
            EngineError::PlanningFailed("handoff lease adoption requires execution stores".into())
        })?;
        let holder = self.instance_id.to_string();
        let (ttl, heartbeat_interval) = self.execution_lease_policy();
        // The handoff may have granted a much shorter TTL than this engine's
        // heartbeat period. Establish the engine's renewal window synchronously
        // under the acknowledged fence before allowing any action to run.
        let renewed = stores
            .execution
            .renew_lease(scope, &execution_id.to_string(), fence, ttl)
            .await
            .map_err(|source| EngineError::LeaseAdoption { source })?;
        if !renewed {
            return Err(EngineError::Leased {
                execution_id,
                holder: "another runtime owner or expired lease".to_owned(),
            });
        }
        tracing::debug!(
            %execution_id,
            %holder,
            fence_generation = fence.generation(),
            ttl_secs = ttl.as_secs(),
            heartbeat_ms = heartbeat_interval.as_millis(),
            "adopting handoff-minted execution lease"
        );
        let backend =
            crate::store_seam::LeaseBackend::new(stores.execution.clone(), scope.clone(), fence);
        Ok(self.spawn_lease_guard(backend, execution_id, holder, frontier_cancel))
    }

    /// List a turn that owns its lease as a live run: from here on a `Cancel`
    /// or a `Resume` drained in this process reaches it through `running`.
    ///
    /// A `Cancel` drained between the lease and this call recorded its request
    /// and found no live run, so the lease's heartbeat looks for one now
    /// rather than at its next renewal.
    fn register_running(
        &self,
        execution_id: ExecutionId,
        token: CancellationToken,
        lease: Option<&LeaseGuard>,
    ) -> (RunningRegistration, mpsc::Receiver<ResumeRequest>) {
        let registration_id = NEXT_REGISTRATION_ID.fetch_add(1, Ordering::Relaxed);
        let (resume_tx, resume_rx) = mpsc::channel::<ResumeRequest>(RESUME_CHANNEL_CAPACITY);
        self.running.insert(
            execution_id,
            RunningEntry {
                registration_id,
                token,
                resume_tx,
            },
        );
        if let Some(guard) = lease {
            guard.registered.notify_one();
        }
        let registration = RunningRegistration {
            running: Arc::clone(&self.running),
            execution_id,
            registration_id,
        };
        (registration, resume_rx)
    }

    /// End a turn: take it off the list of live runs, release its lease, then
    /// finish a cancel recorded after the heartbeat last looked.
    ///
    /// A turn that parks the execution ends while the execution is still
    /// non-terminal. A `Cancel` drained meanwhile recorded the request first
    /// and then either tripped the token of a turn that no longer looks at
    /// it, or found the lease held, and left the cancel to this turn. The read
    /// below, strictly after the registration is gone and the lease is free,
    /// closes that window: either it sees the request and cancels here, or
    /// the request was recorded after it, and then the consumer finds neither
    /// a live run nor a held lease and cancels there.
    ///
    /// Returns whether it was cancelled here.
    async fn release_turn_lease(
        &self,
        scope: &Scope,
        execution_id: ExecutionId,
        registration: Option<RunningRegistration>,
        lease: Option<LeaseGuard>,
        status: ExecutionStatus,
    ) -> bool {
        drop(registration);
        let Some(guard) = lease else {
            return false;
        };
        if !guard.shutdown().await || status.is_terminal() {
            return false;
        }
        let Some(stores) = &self.stores else {
            return false;
        };
        match stores
            .execution
            .cancel_requested(scope, &execution_id.to_string())
            .await
        {
            Ok(false) => {},
            Ok(true) => match self.cancel_dangling_nodes(scope, execution_id).await {
                Ok(outcome) => {
                    tracing::info!(
                        %execution_id,
                        ?outcome,
                        "applied a cancel recorded while this turn held the lease"
                    );
                    return matches!(outcome, CancelDanglingOutcome::Cancelled(_));
                },
                // Another runner holds the lease: the consumer finishing this
                // cancel itself, or a new turn that observes the request on
                // acquire.
                Err(EngineError::Leased { .. }) => {},
                Err(error) => tracing::warn!(
                    %execution_id,
                    %error,
                    "could not apply a cancel recorded while this turn held the lease; \
                     the next lease holder applies it"
                ),
            },
            Err(error) => tracing::warn!(
                %execution_id,
                %error,
                "could not read the recorded cancel request after releasing the lease; \
                 the next lease holder applies it"
            ),
        }
        false
    }

    fn execution_lease_policy(&self) -> (Duration, Duration) {
        let ttl = self
            .lease_ttl
            .clamp(Duration::from_secs(1), Duration::from_hours(24));
        let heartbeat = self
            .lease_heartbeat_interval
            .min(ttl / 3)
            .max(Duration::from_millis(1));
        (ttl, heartbeat)
    }

    /// Spawn the lease heartbeat task and assemble the [`LeaseGuard`] around
    /// an already-established [`crate::store_seam::LeaseBackend`].
    ///
    /// Shared by both lease entry points: `acquire_and_heartbeat_lease`
    /// (engine acquires) and [`adopt_handoff_lease`](Self::adopt_handoff_lease)
    /// (the durable handoff acquired and this engine renews/releases under
    /// its fence).
    fn spawn_lease_guard(
        &self,
        backend: crate::store_seam::LeaseBackend,
        execution_id: ExecutionId,
        holder: String,
        frontier_cancel: CancellationToken,
    ) -> LeaseGuard {
        let (ttl, heartbeat_interval) = self.execution_lease_policy();

        // Spawn a heartbeat task. A shared `heartbeat_lost` token
        // trips when a renew returns `Ok(false)` (stolen or expired) or
        // errors — the frontier loop observes it via the
        // caller-provided `frontier_cancel` which we mirror.
        let heartbeat_lost = CancellationToken::new();
        let heartbeat_backend = backend.clone();
        let heartbeat_holder = holder.clone();
        let heartbeat_shutdown = CancellationToken::new();
        let registered = Arc::new(tokio::sync::Notify::new());
        let heartbeat_registered = Arc::clone(&registered);
        let metrics = self.metrics.clone();
        let heartbeat_lost_cloned = heartbeat_lost.clone();
        let heartbeat_shutdown_cloned = heartbeat_shutdown.clone();
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(heartbeat_interval);
            // The first tick fires immediately; skip it — we just
            // acquired.
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                tokio::select! {
                    () = heartbeat_shutdown_cloned.cancelled() => {
                        // Normal shutdown from the caller after frontier exits.
                        break;
                    }
                    () = heartbeat_registered.notified() => {
                        // A cancel recorded while no runner held the lease,
                        // while a previous holder did, or before this turn was
                        // listed as a live run is this turn's to honour from
                        // the start.
                        observe_recorded_cancel(
                            &heartbeat_backend,
                            execution_id,
                            &frontier_cancel,
                        )
                        .await;
                    }
                    _ = ticker.tick() => {
                        match heartbeat_backend
                            .renew(execution_id, ttl)
                            .await
                        {
                            Ok(true) => {
                                tracing::trace!(
                                    %execution_id,
                                    holder = %heartbeat_holder,
                                    "execution lease renewed"
                                );
                                observe_recorded_cancel(
                                    &heartbeat_backend,
                                    execution_id,
                                    &frontier_cancel,
                                )
                                .await;
                            }
                            Ok(false) => {
                                let labels = metrics
                                    .interner()
                                    .single(
                                        "reason",
                                        engine_lease_contention_reason::HEARTBEAT_LOST,
                                    );
                                if let Ok(c) = metrics.counter_labeled(
                                    NEBULA_ENGINE_LEASE_CONTENTION_TOTAL,
                                    &labels,
                                ) {
                                    c.inc();
                                }
                                tracing::error!(
                                    %execution_id,
                                    holder = %heartbeat_holder,
                                    "execution lease heartbeat lost — another runner or \
                                     expiry took it; aborting this runner to avoid corrupting \
                                     state the new holder now drives (ADR 0008, §12.2)"
                                );
                                heartbeat_lost_cloned.cancel();
                                frontier_cancel.cancel();
                                break;
                            }
                            Err(e) => {
                                // Storage-layer error on renew — conservative:
                                // treat as loss and stop the runner. The
                                // alternative (continue despite unknown lease
                                // state) risks two runners — the exact
                                // failure mode #325 is fixing.
                                let labels = metrics
                                    .interner()
                                    .single(
                                        "reason",
                                        engine_lease_contention_reason::HEARTBEAT_LOST,
                                    );
                                if let Ok(c) = metrics.counter_labeled(
                                    NEBULA_ENGINE_LEASE_CONTENTION_TOTAL,
                                    &labels,
                                ) {
                                    c.inc();
                                }
                                tracing::error!(
                                    %execution_id,
                                    holder = %heartbeat_holder,
                                    error = %e,
                                    "execution lease heartbeat renew failed; aborting \
                                     runner conservatively (ADR 0008, §12.2)"
                                );
                                heartbeat_lost_cloned.cancel();
                                frontier_cancel.cancel();
                                break;
                            }
                        }
                    }
                }
            }
        });

        LeaseGuard {
            backend,
            execution_id,
            holder,
            handle: Some(handle),
            shutdown: heartbeat_shutdown,
            heartbeat_lost,
            registered,
        }
    }

    /// The connections of a workflow that runs without a compiled plan. The
    /// registry says which of its nodes are gates.
    fn dependency_graph(
        &self,
        workflow: &WorkflowDefinition,
    ) -> Result<DependencyGraph, EngineError> {
        let graph = DependencyGraph::from_definition(workflow)
            .map_err(|e| EngineError::PlanningFailed(e.to_string()))?;
        let registry = self.runtime.registry();
        let is_gate = |node: &nebula_workflow::NodeDefinition| {
            match &node.interface_version {
                Some(version) => registry.get_factory_versioned(&node.action_key, version),
                None => registry.get_factory(&node.action_key),
            }
            .is_some_and(|(definition, _)| definition.is_gate())
        };
        let gates: Vec<_> = workflow
            .nodes
            .iter()
            .filter(|node| is_gate(node))
            .map(|node| node.id.clone())
            .collect();
        Ok(graph.with_gates(gates))
    }

    /// Validate named support bindings and reject a connection whose source
    /// port is absent from the metadata of the factory that will execute it.
    /// Root flow uses the default input, never a named support binding.
    /// Exact resume supplies factories from
    /// the retained plan snapshot on every turn; direct embedded execution
    /// resolves the explicitly pinned registry version before creating state.
    /// Dynamic output declarations remain open by definition.
    fn validate_declared_output_ports(
        &self,
        graph: &DependencyGraph,
        node_map: &HashMap<NodeKey, &nebula_workflow::NodeDefinition>,
    ) -> Result<(), EngineError> {
        self.validate_declared_output_ports_with(graph, node_map, None)
    }

    fn validate_declared_output_ports_exact(
        &self,
        graph: &DependencyGraph,
        node_map: &HashMap<NodeKey, &nebula_workflow::NodeDefinition>,
        factories: &HashMap<NodeKey, Arc<dyn nebula_action::ActionFactory>>,
    ) -> Result<(), EngineError> {
        self.validate_declared_output_ports_with(graph, node_map, Some(factories))
    }

    fn validate_declared_output_ports_with(
        &self,
        graph: &DependencyGraph,
        node_map: &HashMap<NodeKey, &nebula_workflow::NodeDefinition>,
        factories: Option<&HashMap<NodeKey, Arc<dyn nebula_action::ActionFactory>>>,
    ) -> Result<(), EngineError> {
        self.validate_declared_input_ports(graph, node_map, factories)?;
        // `(from_node, to_node, port, declared)` per offending connection.
        // Collected as plain data (not yet wrapped in `EngineError`) so it
        // can be sorted below — `node_map` is a `HashMap`, so iterating it
        // directly would make "the first offender" nondeterministic across
        // runs when more than one connection is bad.
        let mut offenders: Vec<(NodeKey, NodeKey, PortKey, Vec<PortKey>)> = Vec::new();

        for (source_id, node) in node_map {
            let outgoing = graph.outgoing_connections(source_id.clone());
            if outgoing.is_empty() {
                continue;
            }

            let ports = match factories {
                None => self
                    .runtime
                    .registry()
                    .output_ports_versioned(&node.action_key, node.interface_version.as_ref()),
                Some(factories) => Some(
                    factories
                        .get(source_id)
                        .ok_or(EngineError::ExactFactoryUnavailable)?
                        .definition()
                        .outputs()
                        .to_vec(),
                ),
            };
            let Some(declared) = ports else {
                tracing::warn!(
                    %source_id,
                    action_key = %node.action_key,
                    interface_version = ?node.interface_version,
                    "undeclared-output-port pre-flight: source action is not registered (or its \
                     pinned interface_version has no matching registered entry); skipping \
                     validation for its outgoing connections (fail-open)"
                );
                continue;
            };

            if declared.iter().any(nebula_action::OutputPort::is_dynamic) {
                // Dynamic-port carve-out — see doc comment above.
                continue;
            }

            for conn in outgoing {
                let port = conn.effective_from_port();
                let is_declared =
                    port.as_str() == "error" || declared.iter().any(|p| p.key() == port.as_str());
                if is_declared {
                    continue;
                }

                let declared_keys: Vec<PortKey> = declared
                    .iter()
                    .filter_map(|p| match p {
                        nebula_action::OutputPort::Flow { key, .. } => Some(key.clone()),
                        // Dynamic ports were already ruled out above; any
                        // future `OutputPort` variant fails safe to
                        // "excluded" rather than panicking (the enum is
                        // `#[non_exhaustive]`).
                        _ => None,
                    })
                    .collect();
                offenders.push((
                    conn.from_node.clone(),
                    conn.to_node.clone(),
                    port.clone(),
                    declared_keys,
                ));
            }
        }

        // Deterministic order: sort by (from_node, to_node, port) rendered
        // as strings (`NodeKey`/`PortKey` have no `Ord` impl) so the
        // "first" offender returned as the `Err` is stable across runs and
        // hash-seed reseeds, not an artifact of `HashMap` iteration order.
        offenders.sort_by(|a, b| {
            (a.0.to_string(), a.1.to_string(), a.2.as_str()).cmp(&(
                b.0.to_string(),
                b.1.to_string(),
                b.2.as_str(),
            ))
        });

        for (from_node, to_node, port, declared) in &offenders {
            tracing::error!(
                %from_node,
                %to_node,
                %port,
                ?declared,
                "undeclared output port on connection"
            );
        }

        let mut offenders = offenders.into_iter();
        match offenders.next() {
            Some((from_node, to_node, port, declared)) => Err(EngineError::UndeclaredOutputPort {
                from_node,
                to_node,
                port,
                declared,
            }),
            None => Ok(()),
        }
    }

    /// Execute a workflow from start to finish.
    ///
    /// Builds an execution plan for validation, then processes nodes
    /// frontier-by-frontier. Each node is spawned as soon as all its
    /// incoming edges are resolved and at least one is activated,
    /// up to `budget.max_concurrent_nodes`.
    ///
    /// Entry nodes receive the workflow-level `input`. Subsequent nodes
    /// receive the output of their activated predecessors.
    ///
    /// This entry point is available only for in-process execution without
    /// persistent stores. Durable starts must first be accepted through
    /// [`DurableExecutionEmitter`](crate::DurableExecutionEmitter), then driven
    /// from their accepted control delivery.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::PersistentStartRequiresAcceptance`] when
    /// persistent execution stores are configured.
    pub async fn execute_workflow(
        &self,
        scope: &Scope,
        workflow: &WorkflowDefinition,
        input: serde_json::Value,
        budget: ExecutionBudget,
    ) -> Result<ExecutionResult, EngineError> {
        if self.stores.is_some() {
            tracing::warn!(
                target: "nebula_engine::start",
                "refused direct start because persistent stores require durable acceptance"
            );
            return Err(EngineError::PersistentStartRequiresAcceptance);
        }
        self.execute_workflow_scoped(scope, workflow, input, budget, None)
            .await
    }

    /// Like [`execute_workflow`](Self::execute_workflow) with per-run resource-acquire scope.
    ///
    /// `scope` is the storage tenant scope; pass
    /// [`crate::store_seam::single_tenant_scope`] for tests and library mode.
    ///
    /// `run_acquire_scope` supplies `org_id` / `workspace_id` for resource acquisition.
    /// Fields set here override the engine default from
    /// [`with_resource_acquire_scope`](Self::with_resource_acquire_scope).
    ///
    /// This entry point has the same durable-start restriction as
    /// [`execute_workflow`](Self::execute_workflow).
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::PersistentStartRequiresAcceptance`] when
    /// persistent execution stores are configured.
    pub async fn execute_workflow_with_acquire_scope(
        &self,
        scope: &Scope,
        workflow: &WorkflowDefinition,
        input: serde_json::Value,
        budget: ExecutionBudget,
        run_acquire_scope: Option<nebula_core::scope::Scope>,
    ) -> Result<ExecutionResult, EngineError> {
        if self.stores.is_some() {
            tracing::warn!(
                target: "nebula_engine::start",
                "refused direct start because persistent stores require durable acceptance"
            );
            return Err(EngineError::PersistentStartRequiresAcceptance);
        }
        self.execute_workflow_scoped(scope, workflow, input, budget, run_acquire_scope)
            .await
    }

    #[cfg(test)]
    async fn execute_unit_fixture(
        &self,
        scope: &Scope,
        workflow: &WorkflowDefinition,
        input: serde_json::Value,
        budget: ExecutionBudget,
    ) -> Result<ExecutionResult, EngineError> {
        assert!(
            self.stores.is_none(),
            "persistent engine fixtures must enter through durable acceptance"
        );
        self.execute_workflow_scoped(scope, workflow, input, budget, None)
            .await
    }

    /// Internal implementation — thread `scope` through the storage port calls.
    ///
    /// Called by [`execute_workflow`](Self::execute_workflow),
    /// [`execute_workflow_with_acquire_scope`](Self::execute_workflow_with_acquire_scope), and
    /// [`replay_execution`](Self::replay_execution) with a caller-supplied scope; called by
    /// [`resume_execution`](Self::resume_execution) with the per-message tenant scope from the
    /// control-queue row. The test-only `execute_unit_fixture` caller is restricted
    /// to storeless execution so persistent fixtures cannot bypass durable acceptance.
    async fn execute_workflow_scoped(
        &self,
        scope: &Scope,
        workflow: &WorkflowDefinition,
        input: serde_json::Value,
        budget: ExecutionBudget,
        run_acquire_scope: Option<nebula_core::scope::Scope>,
    ) -> Result<ExecutionResult, EngineError> {
        budget
            .validate_for_execution()
            .map_err(|msg| EngineError::PlanningFailed(msg.to_string()))?;

        let execution_id = ExecutionId::new();
        let started = Instant::now();

        self.install_execution_resource_context(execution_id, workflow.id, run_acquire_scope);
        let _execution_resource_guard = std::mem::DropGuard::new(execution_id, |id| {
            self.remove_execution_resource_context(id);
        });

        // 1. Validate workflow (reuse ExecutionPlan for validation)
        let _plan = ExecutionPlan::from_workflow(execution_id, workflow, budget.clone())
            .map_err(|e| EngineError::PlanningFailed(e.to_string()))?;

        // 2. Build dependency graph
        let graph = self.dependency_graph(workflow)?;

        // 2a. Build node lookup map. Built here (rather than immediately
        // before the frontier loop) so the pre-flight below can consult it
        // before anything is persisted or leased — see that call's comment.
        let node_map: HashMap<NodeKey, &nebula_workflow::NodeDefinition> =
            workflow.nodes.iter().map(|n| (n.id.clone(), n)).collect();

        // 2b. Fresh-execution-only pre-flight: reject connections wired to
        // an output port the source action never declared (W0 U2). MUST run
        // here, before the execution row is created (`stores.execution.create`
        // below) and before the lease is acquired (`acquire_and_heartbeat_lease`
        // below) — nothing has been persisted or leased yet at this point, so
        // an `Err` here requires zero teardown. (An earlier version of this
        // check ran after both, whose `?` skipped this function's only
        // `persist_final_state` / `guard.shutdown()` call sites and orphaned
        // the execution row `Running` with a held lease — caught in review.)
        // Not run on the resume path — see `validate_declared_output_ports`
        // doc comment.
        self.validate_declared_output_ports(&graph, &node_map)?;

        // 3. Validate action key mappings exist for all nodes
        // 4. Initialize execution state
        let node_ids: Vec<NodeKey> = workflow.nodes.iter().map(|n| n.id.clone()).collect();
        let mut exec_state = ExecutionState::new(execution_id, workflow.id, &node_ids);
        exec_state.transition_status(ExecutionStatus::Running)?;
        // Persist the original trigger payload so that resume can
        // feed entry nodes the same input instead of substituting
        // Null (issue #311).
        exec_state.set_workflow_input(input.clone());
        // Persist the execution budget so that resume enforces the
        // same concurrency, timeout, and output-size limits the
        // original run was configured with, rather than falling back
        // to `ExecutionBudget::default()` (issue #289).
        exec_state.set_budget(budget.clone());

        // 4b. Persist initial execution state. The spec-16 port `create`
        // starts the row at version 0 (the first `commit` CASes against
        // `expected_version == 0`); the checkpoints below track from this
        // baseline.
        let mut repo_version: u64 = 0;
        if let Some(stores) = &self.stores {
            let state_json = serde_json::to_value(&exec_state)
                .map_err(|e| EngineError::PlanningFailed(format!("serialize state: {e}")))?;
            stores
                .execution
                .create(
                    scope,
                    &execution_id.to_string(),
                    &workflow.id.to_string(),
                    state_json,
                )
                .await
                .map_err(|e| EngineError::PlanningFailed(format!("persist initial state: {e}")))?;
        }

        // 5. Create cancellation token
        let cancel_token = CancellationToken::new();

        // 5a. Acquire the execution lease before dispatching nodes (ADR
        // 0008, #325). Second runners that race in after the
        // `create` above but before lease acquire will observe a held
        // lease and get `EngineError::Leased`; we do not sleep-retry.
        //
        // The lease row is a column on the `executions` row so we must
        // acquire strictly after `create`. The lease scope covers the
        // frontier loop AND the final persist — holding through
        // persist is load-bearing: a stale writer whose heartbeat has
        // just died must not overwrite the canonical state a new
        // holder already began driving.
        let lease = self
            .acquire_and_heartbeat_lease(scope, execution_id, cancel_token.clone())
            .await?;

        // Fencing token threaded into every checkpoint / final-state
        // commit. `Some` when a port lease is held; `None` only in
        // single-process library mode (no lease).
        let fencing = lease.as_ref().and_then(LeaseGuard::fencing_token);

        // 5b. Publish the cancel token into the running registry ONLY
        // after the lease is ours. The lease is the authoritative
        // single-runner fence ; publishing after it prevents
        // an overlapping attempt for the same `ExecutionId` from
        // overwriting the live token (#482 Copilot review). The guard's
        // nonce-scoped `Drop` (`RunningRegistration::drop`) removes the
        // entry on every exit path — normal completion, heartbeat-lost
        // `Leased`, final-persist errors — and is defensive against
        // clobbering a winner's registration if a losing attempt ever
        // slips through.
        //
        // Live-frontier resume channel (W-S2b): the Sender is published on the
        // `RunningEntry` alongside the cancel token so a `Resume` for this
        // still-`Running` execution (a signal wait parked with a timeout)
        // reaches the live loop; the Receiver is owned by `run_frontier`. The
        // ack on each `ResumeRequest` gates the control-queue ack on the
        // durable self-arm checkpoint (P1#1).
        let (registration, mut resume_rx) =
            self.register_running(execution_id, cancel_token.clone(), lease.as_ref());

        // 6. Record start metric
        self.workflow_executions_started.inc();

        // 7. `node_map` was built in step 2a (before persistence/lease, for
        // the pre-flight); reused here for the frontier loop.

        // 8. Shared output storage (concurrent access from worker tasks)
        let outputs: Arc<DashMap<NodeKey, serde_json::Value>> = Arc::new(DashMap::new());
        let semaphore = Arc::new(Semaphore::new(budget.max_concurrent_nodes));

        // 9. Execute using frontier-based loop
        let error_strategy = workflow.config.error_strategy;
        let workflow_retry_policy = workflow.config.retry_policy.clone();
        let seed_nodes: Vec<NodeKey> = graph.entry_nodes();
        // Race the frontier against a graceful stop.
        //
        // `biased` so a frontier that is already finished always wins: an
        // execution that completed must not be reported as abandoned merely
        // because the stop arrived in the same poll.
        //
        // After the stop, the frontier still gets [`SHUTDOWN_FRONTIER_GRACE`]
        // to land on its own — a step that is nearly done should finish rather
        // than be redelivered. Past that it is abandoned, but abandoned
        // *cooperatively*: control returns here, so the lease is released
        // below instead of being stranded for a TTL by a bare drop.
        // Scoped so the frontier future — which borrows `exec_state`
        // mutably — is dropped before the final-status logic reads it back.
        let landed = {
            let frontier = self.run_frontier(
                scope,
                &graph,
                &node_map,
                FactoryDispatch::DirectRegistry,
                &outputs,
                &semaphore,
                &cancel_token,
                &mut resume_rx,
                &mut exec_state,
                execution_id,
                workflow.id,
                &input,
                &mut repo_version,
                fencing,
                &budget,
                &started,
                Duration::ZERO,
                error_strategy,
                workflow_retry_policy,
                seed_nodes,
                HashMap::new(),
                HashMap::new(),
            );
            tokio::pin!(frontier);
            tokio::select! {
                biased;
                failed_node = &mut frontier => Some(failed_node),
                () = self.shutdown.cancelled() => {
                    tokio::time::timeout(SHUTDOWN_FRONTIER_GRACE, &mut frontier)
                        .await
                        .ok()
                }
            }
        };
        self.refuse_late_commands(execution_id, &mut resume_rx)
            .await;
        let Some(failed_node) = landed else {
            tracing::warn!(
                %execution_id,
                grace_ms = SHUTDOWN_FRONTIER_GRACE.as_millis() as u64,
                "runtime shutting down: abandoning the frontier and releasing the \
                 execution lease so a successor can take over without waiting out the TTL"
            );
            self.runtime.clear_execution_output_totals(execution_id);
            // Release before returning, and persist nothing. A successor that
            // reclaims this row must find the execution exactly as the last
            // committed transition left it.
            if let Some(guard) = lease {
                guard.shutdown().await;
            }
            return Err(EngineError::ShutdownInterrupted { execution_id });
        };

        self.runtime.clear_execution_output_totals(execution_id);

        let failed_node = match failed_node {
            Ok(failed_node) => failed_node,
            Err(error) => {
                if let Some(guard) = lease {
                    guard.shutdown().await;
                }
                return Err(error);
            },
        };
        let elapsed = started.elapsed();

        // 10. Determine final status and emit events
        let heartbeat_lost = lease.as_ref().is_some_and(LeaseGuard::heartbeat_lost);
        let FinalStatusDecision {
            status: final_status,
            termination_reason,
            integrity_violation,
        } = settle_final_status(&failed_node, &cancel_token, &mut exec_state);

        // If the heartbeat lost the lease mid-run, a sibling runner
        // now owns the canonical state. We MUST NOT persist the final
        // state or emit ExecutionFinished from this runner — the new
        // holder will drive completion — control-queue lease handoff.
        if heartbeat_lost {
            tracing::error!(
                %execution_id,
                "final state persistence skipped: heartbeat lost this runner's lease; \
                 another runner now owns the execution (#325)"
            );
            // Release whatever lease state we hold cleanly, then bubble
            // the typed error — this runner does not own the terminal
            // transition, so reporting a status would silently overwrite
            // the new holder's state.
            if let Some(guard) = lease {
                guard.shutdown().await;
            }
            return Err(EngineError::Leased {
                execution_id,
                holder: self.instance_id.to_string(),
            });
        }
        let saved = self
            .save_turn_end(scope, &exec_state, &mut repo_version, fencing, final_status)
            .await;
        self.emit_frontier_integrity_if_violated(execution_id, integrity_violation);
        let (reported_status, termination_reason) = self
            .end_turn(
                scope,
                &exec_state,
                registration,
                lease,
                saved,
                elapsed,
                termination_reason,
            )
            .await?;

        // 11. Collect outputs and errors
        let node_outputs: HashMap<NodeKey, serde_json::Value> = outputs
            .iter()
            .map(|r| (r.key().clone(), r.value().clone()))
            .collect();

        let node_errors: HashMap<NodeKey, String> = exec_state
            .node_states
            .iter()
            .filter_map(|(id, ns)| {
                // See the sibling projection in `finalize`: the envelope renders only the typed
                // code and the bounded framework-authored message.
                ns.error_message
                    .as_ref()
                    .map(|error| (id.clone(), error.to_string()))
            })
            .collect();

        Ok(ExecutionResult {
            execution_id,
            status: reported_status,
            node_outputs,
            node_errors,
            duration: elapsed,
            termination_reason,
        })
    }

    /// Test-only accessor: ask the injected clock for the current time.
    ///
    /// Used by tests that call [`with_clock`] with a fake clock to assert
    /// that the injected clock is actually stored and consulted — without
    /// needing to drive a full workflow execution.
    #[cfg(test)]
    pub(crate) fn clock_now(&self) -> DateTime<Utc> {
        self.clock.now()
    }
}

/// Bundled parameters for a single node execution task.
struct NodeTask {
    runtime: Arc<ActionRuntime>,
    factory_dispatch: NodeFactoryDispatch,
    cancel: CancellationToken,
    sem: Arc<Semaphore>,
    outputs: Arc<DashMap<NodeKey, serde_json::Value>>,
    execution_id: ExecutionId,
    node_key: NodeKey,
    workflow_id: WorkflowId,
    action_key: String,
    /// Workflow node handed to
    /// [`nebula_action::ActionFactory::instantiate`] (slot bindings,
    /// parameters, version pinning live on the node).
    node: Arc<nebula_workflow::NodeDefinition>,
    input: crate::resolver::PreparedNodeInput,
    /// Data for support input ports, keyed by port name.
    support_inputs: HashMap<PortKey, Vec<serde_json::Value>>,
    /// Credential accessor injected into the action context.
    credentials: Arc<dyn CredentialAccessor>,
    /// Resource accessor injected into the action context.
    resources: Arc<dyn ResourceAccessor>,
    /// Optional proactive credential refresh hook.
    ///
    /// Called before the action executes when a credential resolver is
    /// configured. The argument passed to the hook is the **action key**, not a
    /// credential ID. The caller (engine builder) controls the mapping from
    /// action key to credential IDs — this is a best-effort pre-dispatch hint.
    ///
    /// Per-node credential declarations are not part of the recorded action
    /// dependency metadata yet, so this hook receives the action key.
    credential_refresh: Option<CredentialRefreshFn>,
    /// Optional rate limiter shared with other nodes using the same ActionKey.
    rate_limiter: Option<Arc<nebula_resilience::rate_limiter::TokenBucket>>,
    /// Authenticated execution scope and lease acquired by the driving turn.
    scope: Scope,
    fencing: Option<nebula_storage_port::FencingToken>,
    /// Execution aggregate owner used to record admission refusals under this live fence.
    execution_store: Option<Arc<dyn nebula_storage_port::store::ExecutionStore>>,
    /// ADR-0120 operation ledger for durable effect-slot tracking (#978).
    operation_ledger: Option<Arc<dyn nebula_storage_port::store::OperationLedger>>,
    /// Encrypts the requests `operation_ledger` keeps, from the same
    /// execution stores.
    request_vault: Option<Arc<dyn nebula_storage_port::store::RequestVault>>,
    /// Where a journaled stateful action's iteration checkpoints live, from
    /// the turn's execution stores.
    checkpoints: Option<Arc<dyn nebula_storage_port::store::CheckpointStore>>,
    /// Clock used to bound a granted provider call by its pinned lifetime.
    clock: Arc<dyn Clock>,
    /// Attempt provenance; never part of the logical effect occurrence address.
    attempt_generation: u64,
    /// The layers of the node's manager-backed resource accessor, from
    /// which a journaled action's accessor is derived; `None` without a
    /// resource manager.
    engine_resources: Option<NodeResourceLayers>,
    /// The execution's wall-clock deadline; it bounds how long a journaled
    /// node waits for its units after the action returns.
    execution_deadline: Option<Instant>,
    /// Where the node's effect journal records its counters.
    metrics: MetricsRegistry,
}

/// The layers of a node's manager-backed resource accessor
/// ([`LayeredResourceAccessor`](crate::scoped_resources::LayeredResourceAccessor)):
/// a journaled action's accessor keeps the branch-scoped layer — and its
/// fail-closed refusal of a managed row a scope shadows — and changes only
/// the authority of the global rows.
#[derive(Clone)]
struct NodeResourceLayers {
    /// The branch-scoped layer the node's accessor consults first.
    scoped: Arc<dyn crate::scoped_resources::ScopedResourceMap>,
    /// The global, manager-backed rows.
    rows: crate::resource_accessor::EngineResourceAccessor,
}

impl NodeResourceLayers {
    /// The node's accessor: the scoped layer over `rows`.
    fn layered(
        &self,
        rows: crate::resource_accessor::EngineResourceAccessor,
    ) -> Arc<dyn ResourceAccessor> {
        Arc::new(crate::scoped_resources::LayeredResourceAccessor::new(
            Arc::clone(&self.scoped),
            Arc::new(rows),
        ))
    }
}

/// Why a journaled action on a run without execution stores has read-only
/// resource handles.
const JOURNAL_NEEDS_STORES: &str = "journaled effects need execution stores";

/// The node-attempt identity an admission refusal is observed under, borrowed
/// field by field so a partially consumed [`NodeTask`] can still report it.
struct AdmissionRefusalObserver<'a> {
    execution_store: Option<&'a Arc<dyn nebula_storage_port::store::ExecutionStore>>,
    fencing: Option<nebula_storage_port::FencingToken>,
    scope: &'a Scope,
    execution_id: ExecutionId,
    node_key: &'a NodeKey,
    attempt_generation: u64,
    metrics: &'a MetricsRegistry,
}

impl AdmissionRefusalObserver<'_> {
    /// Record the actual pre-dispatch admission refusal before publishing its result.
    /// The backend validates this owner and derives the retained turn identity.
    ///
    /// The observation never changes the node's failure: the rate-limit refusal
    /// stays the retryable error the error strategy decides on. An owner that
    /// cannot observe it (no execution lease, no accepted-turn marker, a stale
    /// lease, a backend failure) is counted on
    /// `nebula_execution_control_observations_unrecorded_total` and warned,
    /// never turned into a new error. An engine composed without durable
    /// execution stores has no journal and no backend to label, so it records
    /// nothing here.
    #[tracing::instrument(name = "record_admission_refusal", skip_all, fields(execution_id = %self.execution_id, org_id = %self.scope.org_id, workspace_id = %self.scope.workspace_id, node_key = %self.node_key, backend = tracing::field::Empty, outcome = tracing::field::Empty, observation_acknowledgement = tracing::field::Empty, reason = "admission_throttled", execution_lease_generation = tracing::field::Empty))]
    async fn record(self) {
        use nebula_execution::ExecutionControlOutcome::Throttled;
        use nebula_storage_port::store::{
            ExecutionAdmissionRefusal, ExecutionAdmissionRefusalOutcome,
        };
        let Some(store) = self.execution_store else {
            return;
        };
        let span = tracing::Span::current();
        let backend = store.backend_kind();
        span.record("backend", backend.as_str());
        span.record("outcome", Throttled.as_str());
        let unrecorded = |cause: &'static str| {
            span.record("observation_acknowledgement", cause);
            crate::control_metrics::record_unrecorded_execution_control_outcome(
                self.metrics,
                backend,
                Throttled,
                cause,
            );
        };
        let Some(fence) = self.fencing else {
            unrecorded("no_execution_lease");
            return;
        };
        span.record("execution_lease_generation", fence.generation());
        let execution_key = self.execution_id.to_string();
        let Some(attempt) = self
            .attempt_generation
            .checked_sub(1)
            .and_then(|attempt| u32::try_from(attempt).ok())
        else {
            unrecorded("attempt_unrepresentable");
            return;
        };
        let request = ExecutionAdmissionRefusal::new(
            self.scope,
            &execution_key,
            fence,
            self.node_key,
            attempt,
        );
        match store.record_execution_admission_refusal(&request).await {
            Ok(ExecutionAdmissionRefusalOutcome::Attributed {
                backend,
                observation_acknowledgement,
            }) => {
                span.record(
                    "observation_acknowledgement",
                    observation_acknowledgement.as_str(),
                );
                crate::control_metrics::observe_execution_control_decision(
                    self.metrics,
                    backend,
                    Throttled,
                    observation_acknowledgement,
                );
            },
            Ok(ExecutionAdmissionRefusalOutcome::FencedOut) => unrecorded("fenced_out"),
            Ok(ExecutionAdmissionRefusalOutcome::MissingAcceptedTurn) => {
                unrecorded("missing_accepted_turn");
            },
            Ok(_) => unrecorded("unsupported_outcome"),
            Err(error) => {
                tracing::warn!(%error, "admission refusal could not be recorded");
                unrecorded(crate::control_metrics::unrecorded_cause(&error));
            },
        }
    }
}

impl NodeTask {
    /// The effect journal of this node attempt: built only for a frozen
    /// journaled action of a journaled
    /// [`JournalShape`](crate::effect_driver::JournalShape) (stateless,
    /// stateful per iteration, or agent per turn) with no remote
    /// capability, under this turn's operation ledger and execution lease.
    /// Building it costs nothing durable. Control actions decide flow and
    /// keep read-only handles; stream and other actions keep them.
    fn effect_journal(&self) -> Option<crate::effect_driver::NodeEffectJournal> {
        let NodeFactoryDispatch::Frozen {
            factory,
            effect_contract: nebula_action::effect::ActionEffectContract::Journaled(_),
            action_version,
        } = &self.factory_dispatch
        else {
            return None;
        };
        if !crate::effect_driver::JournalShape::of(factory.definition().kind()).is_journaled()
            || factory.remote_effect_factory().is_some()
        {
            return None;
        }
        let (Some(ledger), Some(request_vault), Some(fencing)) =
            (&self.operation_ledger, &self.request_vault, self.fencing)
        else {
            return None;
        };
        let shape = crate::effect_driver::JournalShape::of(factory.definition().kind());
        // Only a stateful action's iterations and an agent's turns are
        // checkpointed.
        let checkpoints = shape.is_gated().then(|| self.checkpoints.clone()).flatten();
        Some(crate::effect_driver::NodeEffectJournal::new(
            crate::effect_driver::JournalAuthority {
                ledger: Arc::clone(ledger),
                request_vault: Arc::clone(request_vault),
                scope: self.scope.clone(),
                fencing,
                execution_id: self.execution_id,
                node_key: self.node_key.clone(),
                action_key: self.action_key.clone(),
                action_version: action_version.clone(),
                attempt_generation: self.attempt_generation,
                clock: Arc::clone(&self.clock),
                metrics: self.metrics.clone(),
                shape,
                checkpoints,
            },
        ))
    }

    /// The resource accessor of a journaled action: resource handles under
    /// `journal` — or read-only without one, saying why when the action's
    /// kind is not journaled ([`JournalShape`](crate::effect_driver::JournalShape))
    /// or the run has no execution stores. The node's scoped layer stays in
    /// front: a key a branch scope holds is never served by a global row.
    fn journaled_resources(
        &self,
        journal: Option<&crate::effect_driver::NodeEffectJournal>,
    ) -> Arc<dyn ResourceAccessor> {
        let storeless = self.operation_ledger.is_none()
            || self.request_vault.is_none()
            || self.fencing.is_none();
        // The kind's reason comes first: a run with stores would not
        // journal the action either.
        let read_only_detail = crate::effect_driver::JournalShape::read_only_detail(
            self.factory_dispatch.factory().definition().kind(),
        )
        .or_else(|| storeless.then_some(JOURNAL_NEEDS_STORES));
        match (&self.engine_resources, journal, read_only_detail) {
            (Some(layers), Some(journal), _) => {
                layers.layered(layers.rows.clone().with_journal(Arc::new(journal.clone())))
            },
            (Some(layers), None, Some(detail)) => {
                layers.layered(layers.rows.clone().with_read_only_detail(detail))
            },
            _ => self.resources.clone(),
        }
    }

    /// The resource accessor the action of `contract` is dispatched with.
    ///
    /// Every action reaches resources through resource handles only — the
    /// accessor has no raw-lease route. A stateless, stateful or agent
    /// journaled one on a durable turn gets handles under this node
    /// attempt's effect journal;
    /// every other node (a journaled one without a journal, a `ReadOnly` or
    /// `Remote` one) gets read-only handles, whose `Idempotent` and `Write`
    /// units are refused before any provider call.
    fn dispatch_resources(
        &self,
        contract: &nebula_action::effect::ActionEffectContract,
        journal: Option<&crate::effect_driver::NodeEffectJournal>,
    ) -> Arc<dyn ResourceAccessor> {
        match contract {
            nebula_action::effect::ActionEffectContract::Journaled(_) => {
                self.journaled_resources(journal)
            },
            _ => self.resources.clone(),
        }
    }

    /// How long a journaled node waits for its units after the action
    /// returned: the unit deadline cap, or less when the execution's
    /// wall-clock budget ends sooner.
    fn journal_drain_limit(execution_deadline: Option<Instant>) -> Duration {
        crate::effect_driver::journal_drain_limit(execution_deadline)
    }

    /// The node's result under its effect journal's verdict, which
    /// overrides it: a node never finishes on a result its ledger
    /// contradicts — whether the action ran or the node exited before
    /// dispatching it.
    async fn under_journal_verdict(
        journal: &crate::effect_driver::NodeEffectJournal,
        execution_id: ExecutionId,
        node_key: &NodeKey,
        execution_deadline: Option<Instant>,
        result: Result<ActionResult<serde_json::Value>, EngineError>,
    ) -> Result<ActionResult<serde_json::Value>, EngineError> {
        match journal
            .conclude_node(
                Self::journal_drain_limit(execution_deadline),
                result.is_ok(),
            )
            .await
        {
            Ok(crate::effect_driver::Concluded::Clean) => result,
            // The node is failing past an effect an earlier attempt
            // recorded: its failure may be retried, never recovered or
            // routed past by an error strategy.
            Ok(crate::effect_driver::Concluded::SkippedRecordedEffect) => {
                result.map_err(|error| EngineError::SkippedJournaledEffect(Box::new(error)))
            },
            Err(verdict) => {
                tracing::warn!(
                    execution_id = %execution_id,
                    node_key = %node_key,
                    code = verdict.code(),
                    deferred = verdict.is_deferred(),
                    node_succeeded = result.is_ok(),
                    "effect journal verdict overrides the node result"
                );
                Err(EngineError::Effect(verdict))
            },
        }
    }

    /// Execute this node: acquire semaphore, check cancellation, run action.
    ///
    /// A node with an effect journal concludes it on every exit — after the
    /// action returned and on each early one (cancellation, input
    /// resolution, credential refresh, rate limit, contract checks) — so a
    /// call an earlier dispatch of the node may have made, whose outcome the
    /// ledger does not know, fails the node unknown instead of a failure an
    /// error strategy could retry or continue past.
    async fn run(
        self,
    ) -> (
        NodeKey,
        Result<ActionResult<serde_json::Value>, EngineError>,
    ) {
        let node_key = self.node_key.clone();
        let outputs = Arc::clone(&self.outputs);
        let execution_id = self.execution_id;
        let execution_deadline = self.execution_deadline;
        // Building the journal writes nothing durable.
        let journal = self.effect_journal();
        let sem = Arc::clone(&self.sem);
        // The permit is held until the journal concluded: units its action
        // left running count against the node concurrency.
        let permit = sem.acquire().await;
        let result = match &permit {
            Ok(_) => self.dispatch(journal.as_ref()).await,
            Err(_) => Err(EngineError::Cancelled),
        };
        let result = match &journal {
            Some(journal) => {
                Self::under_journal_verdict(
                    journal,
                    execution_id,
                    &node_key,
                    execution_deadline,
                    result,
                )
                .await
            },
            None => result,
        };
        drop(permit);
        if let Ok(action_result) = &result
            && let Ok(Some(output)) = handoff::handoff(action_result)
        {
            // The primary output feeds downstream node input resolution.
            outputs.insert(node_key.clone(), output);
        }
        (node_key, result)
    }

    /// Checks cancellation, resolves the input, refreshes credentials,
    /// takes a rate-limit permit and dispatches the action. Every exit
    /// returns to [`run`](Self::run), which concludes the node's journal.
    async fn dispatch(
        self,
        journal: Option<&crate::effect_driver::NodeEffectJournal>,
    ) -> Result<ActionResult<serde_json::Value>, EngineError> {
        if self.cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }

        let resources = self.dispatch_resources(
            self.factory_dispatch
                .factory()
                .definition()
                .effect_contract(),
            journal,
        );

        let input = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(EngineError::Cancelled),
            result = self.input.resolve() => result?,
        };
        if self.cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }

        // Proactive credential refresh: call the hook before the action runs
        // so that any short-lived credential is rotated while still valid.
        //
        // Failure modes (Batch 5D / #306):
        //   - cancel fires first → return EngineError::Cancelled. We must NOT block shutdown on a
        //     dying credential store.
        //   - refresh returns Err → surface a typed ActionError::CredentialRefreshFailed through
        //     EngineError::Action. The frontier loop routes this through `classify_failure` +
        //     `route_failure_edges`, where the workflow-level ErrorStrategy decides whether
        //     execution fails fast or continues/ignores the failure, and whether any `OnError` edge
        // is activated (split from the old `handle_node_failure` per #297). This
        //     replaces the old "log a WARN and proceed with a potentially stale credential" path,
        //     which leaked into N opaque downstream auth errors per failure.
        //   - refresh returns Ok → fall through to the action dispatch.
        if let Some(ref refresh_fn) = self.credential_refresh {
            let refresh_fut = (refresh_fn)(&self.action_key);
            tokio::pin!(refresh_fut);
            let refresh_result = tokio::select! {
                biased;
                () = self.cancel.cancelled() => {
                    return Err(EngineError::Cancelled);
                }
                res = &mut refresh_fut => res,
            };

            match refresh_result {
                Ok(()) => {},
                Err(source) => {
                    let action_err =
                        ActionError::credential_refresh_failed(self.action_key.clone(), source);
                    return Err(EngineError::Action(action_err));
                },
            }
        }

        let base = match nebula_core::BaseContext::builder(nebula_core::scope::Scope {
            execution_id: Some(self.execution_id),
            workflow_id: Some(self.workflow_id),
            ..nebula_core::scope::Scope::default()
        })
        .principal(nebula_core::scope::Principal::System)
        .cancellation(self.cancel.child_token())
        .build()
        {
            Ok(ctx) => Arc::new(ctx),
            Err(e) => return Err(EngineError::PlanningFailed(e.to_string())),
        };
        let action_ctx = nebula_action::ActionRuntimeContext::new(
            base,
            self.execution_id,
            self.node_key.clone(),
            self.workflow_id,
        )
        .with_credentials(self.credentials.clone())
        .with_resources(resources)
        .with_support_inputs(nebula_action::SupportInputs::new(self.support_inputs));

        // Acquire rate limit permit if configured. If the limiter rejects the
        // request, fail the node so ErrorStrategy decides abort/continue.
        if let Some(ref limiter) = self.rate_limiter {
            use nebula_resilience::rate_limiter::RateLimiter;
            if let Err(e) = limiter.acquire().await {
                // Input and support inputs are already consumed; borrow only
                // the attempt identity the observation needs.
                AdmissionRefusalObserver {
                    execution_store: self.execution_store.as_ref(),
                    fencing: self.fencing,
                    scope: &self.scope,
                    execution_id: self.execution_id,
                    node_key: &self.node_key,
                    attempt_generation: self.attempt_generation,
                    metrics: &self.metrics,
                }
                .record()
                .await;
                tracing::warn!(
                    node_key = %self.node_key.clone(),
                    action_key = %self.action_key,
                    error = ?e,
                    "rate limit exceeded; failing node"
                );
                let action_err = ActionError::retryable_with_hint(
                    format!("rate limit exceeded: {e:?}"),
                    nebula_action::error::RetryHintCode::RateLimited,
                );
                return Err(EngineError::Runtime(
                    crate::runtime::RuntimeError::ActionError(action_err),
                ));
            }
        }

        // Production dispatch via the factory path: the runtime calls
        // `factory.instantiate(node, ctx)` to build a fresh erased
        // action, then dispatches the matching variant. The factory
        // spine is the sole dispatch path as of ADR-0098 D0 PR3.

        match self.factory_dispatch {
            NodeFactoryDispatch::DirectRegistry { factory } => self
                .runtime
                .execute_resolved_action(factory, &self.node, input, &action_ctx)
                .await
                .map_err(EngineError::Runtime),
            NodeFactoryDispatch::Frozen {
                factory,
                effect_contract,
                action_version,
            } => {
                use nebula_action::effect::ActionEffectContract;
                let metadata = factory.definition();
                if metadata.effect_contract() != &effect_contract
                    || metadata.base().version() != &action_version
                {
                    return Err(crate::EffectExecutionError::InvalidContract.into());
                }
                match &effect_contract {
                    ActionEffectContract::ReadOnly if factory.remote_effect_factory().is_none() => {
                        self.runtime
                            .execute_resolved_action(factory, &self.node, input, &action_ctx)
                            .await
                            .map_err(EngineError::Runtime)
                    },
                    // A stateless, stateful or agent journaled action on a
                    // durable turn runs under its node attempt's effect
                    // journal, whose verdict `run` lays over the result; a
                    // stateful one's loop keeps the journal's iteration
                    // barrier, an agent's per turn.
                    ActionEffectContract::Journaled(_)
                        if factory.remote_effect_factory().is_none() =>
                    {
                        match journal {
                            Some(journal) => self
                                .runtime
                                .execute_journaled_action(
                                    factory,
                                    &self.node,
                                    input,
                                    &action_ctx,
                                    journal.admission(self.execution_deadline),
                                )
                                .await
                                .map_err(EngineError::Runtime),
                            // No journal (no execution stores, a control
                            // action, or a stream or other unjournaled
                            // kind):
                            // the context's accessor hands out read-only
                            // handles saying why, so reads run and writes
                            // through handles are refused as NotSent before
                            // any provider call.
                            None => self
                                .runtime
                                .execute_resolved_action(factory, &self.node, input, &action_ctx)
                                .await
                                .map_err(EngineError::Runtime),
                        }
                    },
                    ActionEffectContract::Remote(descriptor) => {
                        let Some(remote) = factory.remote_effect_factory() else {
                            return Err(crate::EffectExecutionError::MissingAuthority.into());
                        };
                        if metadata.kind() != nebula_action::ActionKind::Stateless {
                            return Err(crate::EffectExecutionError::InvalidContract.into());
                        }
                        let (Some(ledger), Some(fencing)) =
                            (self.operation_ledger.as_ref(), self.fencing)
                        else {
                            return Err(crate::EffectExecutionError::MissingAuthority.into());
                        };
                        let turn = crate::effect_driver::EffectTurn {
                            ledger: ledger.as_ref(),
                            scope: &self.scope,
                            fencing,
                            execution_id: self.execution_id,
                            workflow_id: self.workflow_id,
                            node_key: &self.node_key,
                            action_key: &self.action_key,
                            action_version: &action_version,
                            attempt_generation: self.attempt_generation,
                            clock: self.clock.as_ref(),
                            cancellation: &self.cancel,
                        };
                        if !Arc::ptr_eq(factory.definition(), remote.definition()) {
                            return Err(crate::EffectExecutionError::InvalidContract.into());
                        }
                        let input = remote
                            .prepare_input(nebula_action::ActionInput::Resolved(input))
                            .map_err(EngineError::Action)?;
                        turn.execute(remote, descriptor, input)
                            .await
                            .map_err(|error| {
                                if error == crate::EffectExecutionError::Cancelled {
                                    EngineError::Cancelled
                                } else {
                                    EngineError::Effect(error)
                                }
                            })
                    },
                    _ => Err(crate::EffectExecutionError::MissingAuthority.into()),
                }
            },
        }
    }
}

// ── Edge evaluation ─────────────────────────────────────────────────────────

/// The edges that fired, by target node: the source of each and the port it left.
/// A source may have several edges to one target, and not all of them fire.
type ActivatedEdges = HashMap<NodeKey, HashSet<(NodeKey, PortKey)>>;

/// Process outgoing edges from a completed/failed/skipped node.
///
/// For each outgoing edge, evaluates whether it should activate, updates
/// the tracking maps, and checks if any target node becomes ready or should
/// be skipped.
///
/// Returns `true` if the error was handled (at least one OnError edge activated).
#[expect(clippy::too_many_arguments)]
fn process_outgoing_edges(
    source_id: NodeKey,
    result: Option<&ActionResult<serde_json::Value>>,
    error_msg: Option<&str>,
    graph: &DependencyGraph,
    activated_edges: &mut ActivatedEdges,
    resolved_edges: &mut HashMap<NodeKey, usize>,
    required_count: &HashMap<NodeKey, usize>,
    ready_queue: &mut VecDeque<NodeKey>,
    exec_state: &mut ExecutionState,
) -> bool {
    let outgoing = graph.outgoing_connections(source_id.clone());
    let node_failed = error_msg.is_some();
    let mut error_handled = false;

    for conn in &outgoing {
        let target = conn.to_node.clone();
        let effective_port = conn.effective_from_port();
        let activate = evaluate_edge(effective_port, result, node_failed);

        // Increment the per-edge resolved count (not per-source, so that multiple
        // edges from the same source node to the same target are each counted).
        *resolved_edges.entry(target.clone()).or_insert(0) += 1;
        if activate {
            activated_edges
                .entry(target.clone())
                .or_default()
                .insert((source_id.clone(), effective_port.clone()));
            if node_failed {
                error_handled = true;
            }
        }

        // Check if target is now fully resolved
        let resolved = resolved_edges.get(&target).copied().unwrap_or(0);
        let required = required_count.get(&target).copied().unwrap_or(0);

        if resolved == required {
            if is_let_through(&target, graph, exec_state, activated_edges) {
                ready_queue.push_back(target);
            } else {
                propagate_skip(
                    target,
                    graph,
                    exec_state,
                    resolved_edges,
                    activated_edges,
                    required_count,
                    ready_queue,
                );
            }
        }
    }

    error_handled
}

/// Whether a node runs once all of its edges are resolved.
///
/// Any edge that fired is a way in. A gate (a question to a person) asks for
/// more: a node behind it runs only if the answer led there. Without this, a
/// payment that takes its data from a node before the question would be made
/// although the person declined it.
///
/// - A gate refuses a node when it did not take a port that leads there,
///   directly or through nodes that were skipped for it.
/// - The refusal does not count when an input arrived from the gate itself or
///   from a node behind it: somebody else approved after nobody answered. It is
///   not enough that connections lead there. If the approved payment failed,
///   nothing arrived from behind the question.
/// - A gate that did not run refuses nothing: small sums go past the question.
fn is_let_through(
    target: &NodeKey,
    graph: &DependencyGraph,
    exec_state: &ExecutionState,
    activated_edges: &ActivatedEdges,
) -> bool {
    let Some(ways_in) = activated_edges
        .get(target)
        .filter(|edges| !edges.is_empty())
    else {
        return false;
    };
    if !graph.has_gates() {
        return true;
    }
    let mut seen = HashSet::new();
    let mut to_follow = vec![target.clone()];
    while let Some(node) = to_follow.pop() {
        let fired = activated_edges.get(&node);
        for edge in graph.incoming_connections(node.clone()) {
            let source = &edge.from_node;
            let port = edge.effective_from_port();
            if fired.is_some_and(|fired| fired.contains(&(source.clone(), port.clone()))) {
                continue;
            }
            let is_skipped = exec_state
                .node_states
                .get(source)
                .is_some_and(|node| node.state == NodeState::Skipped);
            if is_skipped {
                if seen.insert(source.clone()) {
                    to_follow.push(source.clone());
                }
            } else if graph.is_gate(source)
                && !ways_in.iter().any(|(from, _)| graph.leads_to(source, from))
            {
                tracing::debug!(node = %target, gate = %source, "the answer does not lead to the node");
                return false;
            }
        }
    }
    true
}

/// Evaluate whether an edge should activate given the source node's outcome.
///
/// Port-driven routing (spec 28 ): the engine matches the edge's
/// effective source port (`from_port`, defaulting to `"out"`) against the
/// port the upstream `ActionResult` produced on. There is no "edge
/// condition" — conditionals are carried by explicit `ControlAction` nodes
/// (e.g. `If`, `Switch`, `Router` — the canonical 7 from
/// `nebula_action::control`) whose own `ActionResult` decides which port
/// fires.
///
/// Rules:
/// - `Skip` / `Drop` / `Terminate` → no edges activate on any port.
/// - `Wait` → no edges activate from the `Wait` result; downstream edges
///   are gated until the node reaches `Completed` (when the wait condition
///   is satisfied). This is defense-in-depth: the park path in Phase 3
///   structurally skips `process_outgoing_edges` on `Wait`, so this guard
///   fires only if that skip is somehow bypassed.
/// - Failed node → only edges with `from_port == "error"` activate; action authors wire their
///   failure path to whichever `ControlAction` fits (typically a `Switch` keyed on error class) or
///   to a recovery node.
/// - `Success` → activates edges on `"out"` (or `None`).
/// - `Branch { selected }` → activates edges whose effective source port equals `selected` (legacy
///   alias for `Route`).
/// - `Route { port }` → activates edges whose effective source port equals `port`.
/// - `MultiOutput { outputs }` → activates edges whose effective source port is present in
///   `outputs`.
/// - `Continue` / `Break` → engine treats these like `Success` for edge activation (they
///   hit the default `out` port); persistent state handling lives outside this routing decision.
fn evaluate_edge(
    effective_port: &PortKey,
    result: Option<&ActionResult<serde_json::Value>>,
    node_failed: bool,
) -> bool {
    use ActionResult::{Branch, Drop, MultiOutput, Route, Skip, Terminate, Wait};

    // Skip / Drop / Terminate never activate any edge.
    if matches!(result, Some(Skip { .. } | Drop { .. } | Terminate { .. })) {
        return false;
    }

    // Wait gates all downstream edges until the wait condition is
    // satisfied (the park path in Phase 3 structurally skips
    // `process_outgoing_edges`, so this is defense-in-depth).
    if matches!(result, Some(Wait { .. })) {
        return false;
    }

    // Failures route exclusively through the `"error"` port. Downstream
    // must wire an explicit `ControlAction` (typically a `Switch` keyed on
    // error class) or recovery node to fan out by error class.
    if node_failed {
        return effective_port.as_str() == "error";
    }

    match result {
        Some(Branch { selected, .. }) => effective_port.as_str() == selected.as_str(),
        Some(Route { port, .. }) => effective_port.as_str() == port.as_str(),
        Some(MultiOutput {
            outputs: port_outputs,
            ..
        }) => port_outputs.contains_key(effective_port.as_str()),
        // Success and every other main-port variant fire the default `out` port.
        _ => effective_port.as_str() == "out",
    }
}

/// Recursively mark a node and its unreachable successors as skipped.
fn propagate_skip(
    node_key: NodeKey,
    graph: &DependencyGraph,
    exec_state: &mut ExecutionState,
    resolved_edges: &mut HashMap<NodeKey, usize>,
    activated_edges: &ActivatedEdges,
    required_count: &HashMap<NodeKey, usize>,
    ready_queue: &mut VecDeque<NodeKey>,
) {
    // Guard against double-processing
    if let Some(ns) = exec_state.node_states.get(&node_key)
        && ns.state.is_terminal()
    {
        return;
    }

    // Versioned transition (issue #255).
    let _ = exec_state.transition_node(node_key.clone(), NodeState::Skipped);

    // Mark all outgoing edges as resolved (dead) for their targets
    for conn in graph.outgoing_connections(node_key) {
        let target = conn.to_node.clone();
        // Increment per-edge count (not per-source) so that multiple edges from
        // the same skipped source to the same target are each counted.
        *resolved_edges.entry(target.clone()).or_insert(0) += 1;

        let resolved = resolved_edges.get(&target).copied().unwrap_or(0);
        let required = required_count.get(&target).copied().unwrap_or(0);

        if resolved == required {
            if is_let_through(&target, graph, exec_state, activated_edges) {
                ready_queue.push_back(target);
            } else {
                propagate_skip(
                    target,
                    graph,
                    exec_state,
                    resolved_edges,
                    activated_edges,
                    required_count,
                    ready_queue,
                );
            }
        }
    }
}

// ── Node state helpers ──────────────────────────────────────────────────────

/// Check whether any budget limit has been exceeded.
///
/// Returns `Some(reason)` if a limit is exceeded, `None` otherwise.
fn check_budget(
    budget: &ExecutionBudget,
    started: &Instant,
    elapsed_before_turn: Duration,
    total_output_bytes: &AtomicU64,
) -> Option<String> {
    if let Some(max_dur) = budget.max_duration
        && elapsed_before_turn.saturating_add(started.elapsed()) > max_dur
    {
        return Some("execution budget exceeded: max_duration".into());
    }
    if let Some(max_bytes) = budget.max_output_bytes
        && total_output_bytes.load(Ordering::Relaxed) > max_bytes
    {
        return Some("execution budget exceeded: max_output_bytes".into());
    }
    None
}

/// Drain both the retry-pending min-heap and the ready_queue,
/// transitioning every parked / queued node to `Cancelled` and
/// clearing any `next_attempt_at`.
///
/// Called by all three frontier-loop teardown paths (Phase 2 cancel
/// short-circuit, `WakeReason::Cancel`, `WakeReason::WallClock`) per
/// T5 acceptance: cancel/terminate/budget breach must
/// not leave non-terminal nodes behind, otherwise the frontier integrity (CAS on version)
/// frontier-integrity guard fires `FrontierIntegrityViolation`
/// instead of the honest `Cancelled` / `TimedOut` final status.
///
/// Best-effort: transition errors are logged and ignored. The
/// outer `persist_final_state` covers the durable persist; failures
/// here only affect post-mortem log fidelity.
fn drain_pending_to_cancelled(
    retry_heap: &mut BinaryHeap<Reverse<(DateTime<Utc>, NodeKey)>>,
    wait_heap: &mut BinaryHeap<Reverse<(DateTime<Utc>, NodeKey)>>,
    ready_queue: &mut VecDeque<NodeKey>,
    exec_state: &mut ExecutionState,
    execution_id: ExecutionId,
) {
    while let Some(Reverse((_, parked))) = retry_heap.pop() {
        let cancelled = exec_state.transition_node(parked.clone(), NodeState::Cancelled);
        if let Some(ns) = exec_state.node_states.get_mut(&parked) {
            ns.next_attempt_at = None;
        }
        match cancelled {
            Ok(()) => tracing::debug!(
                target = "engine::retry",
                %execution_id,
                node_key = %parked,
                "WaitingRetry → Cancelled (cancel observed during backoff)"
            ),
            Err(e) => tracing::warn!(
                target = "engine::retry",
                %execution_id,
                node_key = %parked,
                error = %e,
                "WaitingRetry → Cancelled rejected during cancel drain"
            ),
        }
    }
    // Drain parked wait nodes — `Waiting → Cancelled` lets a cancelled
    // execution tear down nodes that were parked for an external
    // condition without observing a phantom `Completed` step.
    while let Some(Reverse((_, waiting))) = wait_heap.pop() {
        let cancelled = exec_state.transition_node(waiting.clone(), NodeState::Cancelled);
        if let Some(ns) = exec_state.node_states.get_mut(&waiting) {
            // Clear both timer fields together: a signal+timeout wait carries
            // `wait_wake = Some(..)` as well as `next_attempt_at`, and the
            // next_attempt_at/wait_wake invariant must hold even on a terminal
            // Cancelled node. `clear_wait_timer` is safe here — wait_heap nodes
            // are `Waiting` (not WaitingRetry), so `next_attempt_at` is a park
            // timer, not a retry timer.
            ns.clear_wait_timer();
        }
        match cancelled {
            Ok(()) => tracing::debug!(
                target = "engine::wait",
                %execution_id,
                node_key = %waiting,
                "Waiting → Cancelled (cancel observed while parked)"
            ),
            Err(e) => tracing::warn!(
                target = "engine::wait",
                %execution_id,
                node_key = %waiting,
                error = %e,
                "Waiting → Cancelled rejected during cancel drain"
            ),
        }
    }
    // Signal-driven waits (`next_attempt_at == None`) AND their blocked
    // downstream `Pending` nodes are intentionally NOT represented in the timer
    // heaps or the ready_queue, so the drains above never visit them. Scan
    // `node_states` for ANY remaining non-terminal node and cancel it —
    // otherwise a cancel observed while a signal wait is parked would leave the
    // wait node and/or its blocked downstream non-terminal under a `Cancelled`
    // execution (a state-machine leak). Nodes already cancelled above (heaps /
    // ready_queue) are terminal and skipped.
    let stranded_non_terminal: Vec<NodeKey> = exec_state
        .node_states
        .iter()
        .filter(|(_, ns)| !ns.state.is_terminal())
        .map(|(id, _)| id.clone())
        .collect();
    for node_key in stranded_non_terminal {
        let cancelled = exec_state.transition_node(node_key.clone(), NodeState::Cancelled);
        if let Some(ns) = exec_state.node_states.get_mut(&node_key) {
            ns.next_attempt_at = None;
        }
        match cancelled {
            Ok(()) => tracing::debug!(
                target = "engine::wait",
                %execution_id,
                %node_key,
                "stranded non-terminal node → Cancelled (cancel teardown; not on heap/queue)"
            ),
            Err(e) => tracing::warn!(
                target = "engine::wait",
                %execution_id,
                %node_key,
                error = %e,
                "stranded non-terminal node → Cancelled rejected during cancel drain"
            ),
        }
    }
    while let Some(queued) = ready_queue.pop_front() {
        // `Ready → Cancelled` is in the canonical transition table.
        // Pending nodes that landed here straight from the seed
        // (no Phase 0 promotion) also accept `Pending → Cancelled`.
        match exec_state.transition_node(queued.clone(), NodeState::Cancelled) {
            Ok(()) => tracing::debug!(
                target = "engine::retry",
                %execution_id,
                node_key = %queued,
                "ready_queue node cancelled before dispatch"
            ),
            Err(e) => tracing::warn!(
                target = "engine::retry",
                %execution_id,
                node_key = %queued,
                error = %e,
                "ready_queue node → Cancelled rejected before dispatch"
            ),
        }
    }
}

/// Mark a node as skipped in the execution state.
///
/// Uses the versioned transition API (issue #255) so CAS readers see
/// the parent version move.
fn mark_node_skipped(exec_state: &mut ExecutionState, node_key: NodeKey) {
    let _ = exec_state.transition_node(node_key, NodeState::Skipped);
}

/// Mark a node as completed in the execution state.
fn mark_node_completed(exec_state: &mut ExecutionState, node_key: NodeKey) {
    let _ = exec_state.transition_node(node_key, NodeState::Completed);
}

/// Decode a persisted node-result JSON blob into a typed [`ActionResult`].
///
/// Returns `None` (caller synthesizes a flat `Success`) on a decode
/// failure, logging the regression so a lost Branch/Route/MultiOutput
/// routing is visible rather than silent (issue #299). Shared by the
/// port and legacy idempotency-replay paths so both decode identically.
fn deserialize_stored_result(
    json: serde_json::Value,
    execution_id: ExecutionId,
    node_key: &NodeKey,
) -> Option<ActionResult<serde_json::Value>> {
    match serde_json::from_value::<ActionResult<serde_json::Value>>(json) {
        Ok(result) => Some(result),
        Err(e) => {
            // `e`'s own `Display` quotes the value it choked on, and the value
            // here is a persisted *action output* — provider data, not
            // framework text. Log the value-free summary instead so a
            // provider secret embedded in a stored result never reaches this
            // WARN line.
            tracing::warn!(
                %execution_id,
                %node_key,
                error = %nebula_error::decode::value_free_decode_summary(&e),
                "failed to deserialize persisted action result; \
                 falling back to synthesized Success"
            );
            None
        },
    }
}

/// Whether a parked [`NodeState::Waiting`] node is a **signal** wait — one a
/// `Resume` can satisfy, as opposed to a pure timer wait that only a timer can.
///
/// Two shapes:
/// - signal-only: `next_attempt_at == None`.
/// - signal + timeout: `wait_wake == Some(Timeout)`, with the deadline in
///   `next_attempt_at`.
///
/// A timer-driven completion wait (`Until` / `Duration`) carries
/// `wait_wake == Some(Completion)` with a `next_attempt_at` — that is NOT a
/// signal wait and a Resume must never re-arm it.
fn is_signal_wait(ns: &nebula_execution::state::NodeExecutionState) -> bool {
    ns.next_attempt_at.is_none() || ns.wait_wake == Some(WaitWake::Timeout)
}

/// Whether a parked node's persisted [`WaitSignal`] identity matches a Resume's
/// [`ResumeTarget`] — the KIND-AWARE targeting rule (ADR-0099 W-S3a).
///
/// A target matches ONLY a same-kind signal with an equal identity: a
/// `Webhook` target matches a `WaitSignal::Webhook` whose `callback_id` is
/// equal, and NEVER a `Question` or `Execution` wait. This is the structural
/// safety control that closes the kind-confusion confused-deputy bug — a
/// webhook Resume can never wake the node of a question, regardless of string
/// collisions.
///
/// A node with no persisted `wait_signal` (a legacy row, or a timer wait) never
/// matches a target — only an untargeted Resume (no `ResumeTarget`) arms it.
fn matches_resume_target(
    ns: &nebula_execution::state::NodeExecutionState,
    target: &ResumeTarget,
) -> bool {
    match (ns.wait_signal.as_ref(), target) {
        (
            Some(WaitSignal::Webhook { callback_id }),
            ResumeTarget::Webhook { callback_id: want },
        ) => callback_id == want,
        (Some(WaitSignal::Question { id }), ResumeTarget::Question { question_id: want }) => {
            want.parse::<QuestionId>().is_ok_and(|want| *id == want)
        },
        (
            Some(WaitSignal::Execution { execution_id }),
            ResumeTarget::Execution { execution_id: want },
        ) => {
            // Compare typed-to-typed: parse the target's opaque string form into
            // an `ExecutionId` (no allocation on the persisted side) and match by
            // value. A malformed target string simply never matches.
            want.parse::<ExecutionId>()
                .is_ok_and(|want_id| *execution_id == want_id)
        },
        // Any cross-kind pair, or a node with no persisted identity, never
        // matches a target — the kind-confusion safety rule.
        _ => false,
    }
}

/// Arm — for Phase-0b completion — every signal-`Waiting` node selected by
/// `resume_target`, returning the armed node keys (ADR-0099 W-S3a).
///
/// Shared by the two Resume arm sites — the `Paused` no-live-runner satisfy-CAS
/// (under the freshly-acquired lease) and the live-frontier `ResumeSignalled`
/// self-arm (under the loop's own lease). A node is selected when it is
/// `Waiting`, [`is_signal_wait`] (a signal-only OR signal+timeout wait, never a
/// timer-driven completion wait), AND matched by the target:
///
/// - `Some(target)` → KIND-AWARE match via [`matches_resume_target`]: arms only
///   the node whose persisted [`WaitSignal`] equals the target by kind +
///   identity. This is the structural close of the confused-deputy bugs (one
///   Resume satisfying a sibling wait; a webhook Resume answering a question).
/// - `None` → the legacy untargeted Resume: arms every signal-`Waiting` node
///   (preserves the W-S2b behavior), except one that waits for an answer: it
///   would find no answer and fail.
///
/// Mutates only the in-memory `exec_state` (via [`arm_wait_completion`], the
/// paired `next_attempt_at`/`wait_wake` write); the CALLER owns the lease and
/// the durable checkpoint that commits the arm, preserving the
/// own-the-lease-before-RMW invariant (#856). Does NOT bump the version — the
/// caller does (mirroring each existing site's single bump).
///
/// [`arm_wait_completion`]: nebula_execution::state::NodeExecutionState::arm_wait_completion
/// [`WaitSignal`]: nebula_execution::state::WaitSignal
fn arm_signal_waits_under_lease(
    exec_state: &mut ExecutionState,
    resume_target: Option<&ResumeTarget>,
    now: DateTime<Utc>,
) -> Vec<NodeKey> {
    let to_arm: Vec<NodeKey> = exec_state
        .node_states
        .iter()
        .filter(|(_, ns)| {
            ns.state == NodeState::Waiting
                && is_signal_wait(ns)
                && match resume_target {
                    Some(target) => matches_resume_target(ns, target),
                    None => !matches!(ns.wait_signal, Some(WaitSignal::Question { .. })),
                }
        })
        .map(|(id, _)| id.clone())
        .collect();
    for node_key in &to_arm {
        if let Some(ns) = exec_state.node_states.get_mut(node_key) {
            // Arm for COMPLETION: a satisfied signal wait wakes to complete the
            // node (`Waiting → Completed`), never to fail. The paired write
            // keeps the next_attempt_at/wait_wake invariant intact.
            ns.arm_wait_completion(now);
        }
    }
    to_arm
}

/// Mark a node as failed in the execution state, returning the durable
/// failure record built for it.
///
/// The error message is attached **only if** the node actually transitioned to
/// `Failed`. A rejected transition (the node was already terminal — e.g.
/// `Completed` — or the key is unknown) must NOT stamp a failure message onto a
/// node that did not fail; the rejection is surfaced via `WARN` rather than
/// silently dropped. Either way the envelope built from `err` is returned, so
/// a caller that also needs it (for `route_failure_edges`'s projection, or the
/// recorded `AttemptOutcome::Failure`) reuses this one build instead of
/// paying a second `Display` render and escape pass over the same message.
fn mark_node_failed(
    exec_state: &mut ExecutionState,
    node_key: NodeKey,
    err: &EngineError,
) -> ErrorEnvelope {
    mark_node_failed_as(exec_state, node_key, err, durable_error_envelope(err))
}

/// [`mark_node_failed`] with the failure record already built.
fn mark_node_failed_as(
    exec_state: &mut ExecutionState,
    node_key: NodeKey,
    err: &EngineError,
    envelope: ErrorEnvelope,
) -> ErrorEnvelope {
    if exec_state
        .transition_node(node_key.clone(), NodeState::Failed)
        .is_ok()
    {
        if let Some(ns) = exec_state.node_states.get_mut(&node_key) {
            ns.error_message = Some(envelope.clone());
        }
    } else {
        tracing::warn!(
            target = "engine",
            node_key = %node_key,
            error = %err,
            "mark_node_failed: transition to Failed rejected; error_message not written"
        );
    }
    envelope
}

/// Build the durable failure record for an engine error.
///
/// When the failure carries a typed [`ActionError`] — the bare
/// [`EngineError::Action`] variant, or one wrapped inside
/// [`EngineError::Runtime`]'s `RuntimeError::ActionError` — the record's code,
/// category, and retryability come from the *action's own* `Classify` impl
/// (via [`EngineError::as_action_error`]), never from `EngineError`'s.
/// `RuntimeError::ActionError`'s `#[classify(...)]` derive attribute is a
/// compile-time constant (`category = "external"`, `code =
/// "RUNTIME:ACTION_ERROR"`, `retryable = false`): it cannot see which
/// `ActionError` variant it wraps, so without this branch a `Retryable`
/// action would be persisted as `retryable: false`, a `Validation` failure as
/// category `external`, and the action's own code (`ACTION:FATAL`,
/// `ACTION:VALIDATION`, `ACTION:CREDENTIAL_REFRESH_FAILED`, …) would be
/// dropped in favor of the constant `RUNTIME:ACTION_ERROR`. `outcome::error_is_terminal`
/// already takes this same bypass for the retry decision, for the identical
/// reason. The derive has no delegation form — teaching `#[classify(...)]` to
/// forward to an inner `Classify` impl is the root fix, and is out of scope
/// here.
///
/// Otherwise, the record carries the engine's typed classification plus the
/// error's **top-level** `Display`. It deliberately does not walk `.source()`.
/// `EngineError::Action`'s chain descends into `ActionErrorSource`, which
/// forwards `Display` to whatever `dyn Error` the failed action supplied —
/// rendering that chain is exactly how provider text, and any secret the
/// provider chose to quote, reached `executions.state`, the journal, API
/// bodies, and every log line that re-read them. A cause the engine *can* name
/// survives as a typed code in `source_codes` instead of as prose. That is what
/// a credential slot or a resource failed the action with ([`failure_cause()`]),
/// and its text joins the message only where no provider could have written it.
///
/// Bounding and control-character escaping are [`ErrorEnvelope`]'s job, so a
/// message that arrives here oversized or containing a newline cannot forge a
/// log record or grow the durable row without limit.
///
/// **Known residual channels, recorded rather than silently widened in scope.**
/// `PlanningFailed` interpolates the underlying error at
/// several construction sites — `timer_scan`'s `list_due_timers` and
/// `DependencyGraph::from_definition` — so it carries
/// storage and workflow text, not only a timer-scan message. Its messages are
/// therefore bounded and escaped but *not* provenance-verified. Closing that
/// needs the construction sites to carry provenance, which is a separate change.
/// The frontier constructs `TaskPanicked` with engine-authored text, never a
/// formatted `JoinError` or its foreign panic payload.
fn durable_error_envelope(error: &EngineError) -> ErrorEnvelope {
    durable_error_envelope_for(error, None)
}

/// [`durable_error_envelope`] for a node whose stored resources resolved to
/// `rows`.
fn durable_error_envelope_for(error: &EngineError, rows: Option<&SlotRows>) -> ErrorEnvelope {
    // `source_codes` names what a credential slot or a resource failed the action with, and
    // nothing else. `EngineError::Action` and
    // `EngineError::Execution` do delegate `Classify::code` straight to their
    // inner error's code, so echoing it as a source would duplicate the
    // record's own code and tell a reader nothing. The remaining typed causes
    // (`StorageError`, the revision and projection bridges) do not implement
    // `Classify`, so the engine has no code to name them with — and it does
    // not invent one. A cause the engine cannot name stays out of the record;
    // the durable reader gets the outer code and nothing fabricated.
    //
    // Walking `.source()` to collect every code is not the fix it looks like: `Classify` is not
    // a supertrait of `Error`, so once a cause is behind `&dyn Error` its code is only reachable
    // by downcasting to a concrete type, one arm per type. That list would have to be kept in
    // step with every error type in the workspace by hand. A credential slot fails an action with
    // one type and a resource with one of two, whatever the credential or the resource is.
    let (code, category, retryable) = match error.as_action_error() {
        // See the fn-level doc: `RuntimeError::ActionError`'s derived
        // classification is a constant that shadows the wrapped action's
        // real identity, so the action's own `Classify` impl wins here.
        Some(action_err) => (
            nebula_error::Classify::code(action_err),
            nebula_error::Classify::category(action_err),
            nebula_error::Classify::is_retryable(action_err),
        ),
        None => (
            nebula_error::Classify::code(error),
            nebula_error::Classify::category(error),
            nebula_error::Classify::is_retryable(error),
        ),
    };
    let envelope = ErrorEnvelope::new(code, category, retryable);
    match error
        .as_action_error()
        .and_then(|error| failure_cause(error, rows))
    {
        Some(cause) => envelope
            .with_redacted_message(match cause.text {
                Some(text) => format!("{error}: {text}"),
                None => error.to_string(),
            })
            .with_source_codes([cause.code]),
        None => envelope.with_redacted_message(error.to_string()),
    }
}

/// Failure record for a setup condition the frontier recognised itself.
///
/// The message is engine-authored by construction — a graph, plan, or recorded
/// bundle precondition the engine checked before dispatching, never an action's
/// output — so there is no source chain to strip. The caller names the code
/// from the engine's existing vocabulary, which is what keeps a post-mortem
/// reader able to tell *which* precondition refused the node even though the
/// text is now bounded.
fn setup_refusal(code: nebula_error::ErrorCode, message: impl AsRef<str>) -> ErrorEnvelope {
    ErrorEnvelope::new(code, nebula_error::ErrorCategory::Internal, false)
        .with_redacted_message(message)
}

/// Mint a single-use resume token for a signal-park and return the minted row
/// plus the plaintext bearer `SecretString`.
///
/// ## Security invariants
///
/// - The 32-byte raw secret is generated with `rand::rng().fill_bytes` (OS
///   CSPRNG).  It is never copied into a `String` or `Vec<u8>` outside of
///   the stack frame.
/// - The **plaintext bearer** is `BASE64_STANDARD.encode(raw)` wrapped
///   directly into `SecretString::new` — no intermediate `String` binding.
///   `SecretString` zeroizes the heap allocation on drop.
/// - The **hash stored at rest** is SHA-256(raw bytes).  The preimage is the
///   32 raw bytes, NOT the base64 encoding, so the stored hash reveals nothing
///   about the bearer.
/// - The `SecretString` is returned to the caller and dropped there; it is
///   NEVER logged, traced, or formatted.
///
/// ## Idempotency
///
/// Backends insert with `ON CONFLICT(execution_id, node_key) DO NOTHING`.
/// A crash-and-redelivery that re-parks the same node sees the conflict and
/// skips the insert; the existing live token is preserved.
fn mint_park_token(
    scope: &Scope,
    execution_id: ExecutionId,
    node_key: &NodeKey,
    wait_kind: ResumeTokenWaitKind,
    callback_label: String,
    wake_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<(ResumeTokenRow, SecretString), EngineError> {
    // Wrap the raw preimage in `Zeroizing` so it is wiped on drop — the
    // 32 raw bytes are the actual secret (the base64 bearer is derived from
    // them), so they must not linger on the stack after this function returns.
    let mut raw = Zeroizing::new([0u8; 32]);
    rand::rng().fill_bytes(raw.as_mut());

    // Hash BEFORE encoding — preimage is 32 raw bytes, hash reveals nothing
    // about the base64 bearer.
    let hash_bytes = Sha256::digest(raw.as_ref());
    let token_hash = TokenHash::try_from_bytes(hash_bytes.to_vec()).map_err(|e| {
        EngineError::CheckpointFailed {
            node_key: node_key.clone(),
            reason: format!("SHA-256 output length mismatch: {e}"),
        }
    })?;

    // Plaintext bearer: base64-encoded raw bytes, wrapped directly into
    // SecretString — no intermediate String allocation stays alive.
    let plaintext_bearer = SecretString::new(BASE64_STANDARD.encode(raw.as_ref()).into());

    // Mirror the wait's timeout deadline so W-S3d can reject a token
    // presented after the node's own timeout fired.
    let expires_at = wake_at.map(|dt| dt.to_rfc3339());

    let row = ResumeTokenRow::new(
        token_hash,
        scope.clone(),
        execution_id.to_string(),
        node_key.to_string(),
        wait_kind,
        callback_label,
        now.to_rfc3339(),
        expires_at,
    );

    Ok((row, plaintext_bearer))
}

/// Outcome of the final-status decision at the end of a frontier loop.
///
/// Combines the chosen [`ExecutionStatus`] with optional integrity-violation
/// detail so the caller can emit a diagnostic
/// [`ExecutionEvent::FrontierIntegrityViolation`] before the usual
/// [`ExecutionEvent::ExecutionFinished`]. Keeping the decision pure (no
/// event emission inside the function) lets us unit-test it without
/// a live `WorkflowEngine`.
///
/// `termination_reason` carries the engine's explanation of *why* the
/// execution reached its final status (operational honesty).
/// `None` means the engine has nothing to add — historically this was
/// always the case; the field is `Option` for backwards-compatible
/// destructuring while consumers are wired in T4.
#[derive(Debug)]
struct FinalStatusDecision {
    status: ExecutionStatus,
    /// Engine-attributed reason for the final status. Wired into
    /// [`ExecutionResult::termination_reason`] and
    /// [`ExecutionEvent::ExecutionFinished`] in T4.
    termination_reason: Option<ExecutionTerminationReason>,
    /// `Some(nodes)` when the frontier exited without `failed_node` or
    /// cancellation but not all nodes reached a terminal state — see
    /// `docs/PRODUCT_CANON.md`.
    integrity_violation: Option<Vec<(NodeKey, NodeState)>>,
}

/// RAII guard for an acquired execution lease with a running heartbeat.
///
/// Lifecycle:
/// - constructed by [`WorkflowEngine::acquire_and_heartbeat_lease`]
/// - held for the duration of the frontier loop (heartbeat task renews every
///   [`WorkflowEngine::lease_heartbeat_interval`])
/// - explicitly shut down via [`LeaseGuard::shutdown`] after the final state is persisted
///
/// If the guard is dropped without `shutdown`, the heartbeat task
/// aborts and no explicit `release_lease` is sent — the lease expires
/// naturally after its TTL. `shutdown` is the preferred path because
/// it frees the lease immediately, shortening redelivery latency for
/// legitimate successor runs.
struct LeaseGuard {
    /// Which storage backend owns this lease (legacy repo vs spec-16
    /// port). Carries the fencing token on the port path.
    backend: crate::store_seam::LeaseBackend,
    execution_id: ExecutionId,
    /// Holder string for diagnostics (the legacy backend also uses it
    /// for renew/release internally).
    holder: String,
    handle: Option<tokio::task::JoinHandle<()>>,
    /// Signalled by `shutdown` to stop the heartbeat loop cleanly.
    shutdown: CancellationToken,
    /// Tripped by the heartbeat loop when renew returns `Ok(false)` or
    /// errors — the caller uses this to refuse final-state persistence.
    heartbeat_lost: CancellationToken,
    /// Signalled once the turn is listed as a live run: the heartbeat then
    /// looks for a cancel recorded before that.
    registered: Arc<tokio::sync::Notify>,
}

impl LeaseGuard {
    /// Whether the heartbeat loop lost the lease while the frontier ran.
    ///
    /// True means another runner acquired the lease (or a storage error
    /// made the current runner unsafe to continue). Per ADR 0008 the
    /// caller must not persist further state — the new holder now owns
    /// the execution's canonical state.
    fn heartbeat_lost(&self) -> bool {
        self.heartbeat_lost.is_cancelled()
    }

    /// The fencing token this runner holds, or `None` on the legacy
    /// lease path. Threaded into every committed transition batch so the
    /// store rejects a write from a superseded holder.
    fn fencing_token(&self) -> Option<nebula_storage_port::FencingToken> {
        self.backend.fencing_token()
    }

    /// Stop the heartbeat loop and release the lease. Returns whether this
    /// call released it.
    ///
    /// Best-effort: release failures (storage unavailable, holder
    /// already reassigned) are logged but do not surface as engine
    /// errors — a TTL-driven natural expiry is the ultimate fallback.
    async fn shutdown(mut self) -> bool {
        self.shutdown.cancel();
        if let Some(handle) = self.handle.take() {
            // Wait for the heartbeat loop to notice and exit cleanly.
            let _ = handle.await;
        }
        if self.heartbeat_lost.is_cancelled() {
            // We never owned the lease at shutdown time — do not send
            // a release that might wipe a new holder's record. The
            // natural TTL takes care of eventual reacquisition.
            tracing::debug!(
                execution_id = %self.execution_id,
                holder = %self.holder,
                "lease heartbeat lost; skipping explicit release (TTL will expire)"
            );
            return false;
        }
        match self.backend.release(self.execution_id).await {
            Ok(true) => {
                tracing::debug!(
                    execution_id = %self.execution_id,
                    holder = %self.holder,
                    "execution lease released"
                );
                true
            },
            Ok(false) => {
                // Lease not owned at release time — could be a race
                // where TTL expired just before. Not actionable.
                tracing::debug!(
                    execution_id = %self.execution_id,
                    holder = %self.holder,
                    "release_lease returned false; lease was not owned at release time"
                );
                false
            },
            Err(e) => {
                tracing::warn!(
                    execution_id = %self.execution_id,
                    holder = %self.holder,
                    error = %e,
                    "release_lease failed; TTL will eventually expire the lease"
                );
                false
            },
        }
    }
}

/// Trip `frontier_cancel` when a cancel was recorded for this execution.
///
/// Every `Cancel` is recorded on the execution row before the worker that
/// drained it looks for a live run (see `dispatch_cancel`), and one drained
/// where this turn is not listed reaches it only through that record. The
/// heartbeat reads it once the turn is listed and after every renewal. The
/// token is the same one the local cancel path trips, so the frontier tears
/// down exactly as for a local cancel. A failed read is logged and retried on
/// the next beat: it says nothing about lease ownership.
async fn observe_recorded_cancel(
    backend: &crate::store_seam::LeaseBackend,
    execution_id: ExecutionId,
    frontier_cancel: &CancellationToken,
) {
    if frontier_cancel.is_cancelled() {
        return;
    }
    match backend.cancel_requested(execution_id).await {
        Ok(true) => {
            tracing::info!(
                %execution_id,
                "execution cancel was recorded by another worker; cancelling this runner's frontier"
            );
            frontier_cancel.cancel();
        },
        Ok(false) => {},
        Err(error) => {
            tracing::warn!(
                %execution_id,
                %error,
                "could not read the recorded cancel request; retrying on the next heartbeat"
            );
        },
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        // If shutdown was not called, abort the heartbeat task so it
        // doesn't outlive the engine handle. The lease itself expires
        // via TTL.
        self.shutdown.cancel();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Decide how a finished frontier ended ([`determine_final_status`]) and move
/// `exec_state` there, so the row the caller persists and the result it
/// reports agree. A cancel can come after the frontier last looked for one, so
/// the nodes that still wait are cancelled here.
///
/// The state machine refuses no decision a frontier can reach. If it ever
/// does, the row would keep a status the result contradicts, so that is
/// logged as an error.
fn settle_final_status(
    failed_node: &Option<(NodeKey, String)>,
    cancel_token: &CancellationToken,
    exec_state: &mut ExecutionState,
) -> FinalStatusDecision {
    let decision = determine_final_status(failed_node, cancel_token, exec_state);
    if decision.status == ExecutionStatus::Cancelled
        && let Err(error) = exec_state.cancel_nonterminal_nodes()
    {
        tracing::error!(
            target = "engine::final_status",
            execution_id = %exec_state.execution_id,
            %error,
            "the state machine refused to cancel the nodes of a cancelled execution"
        );
    }
    if let Err(error) = move_to_final_status(exec_state, decision.status) {
        tracing::error!(
            target = "engine::final_status",
            execution_id = %exec_state.execution_id,
            status = %exec_state.status,
            decided = %decision.status,
            %error,
            "the state machine refused the decided final status"
        );
    }
    decision
}

/// Move `exec_state` to `status`, through `Cancelling` where the state machine
/// requires it.
///
/// Neither a `Running` nor a `Paused` execution reaches `Cancelled` in one
/// step (see `nebula_execution::transition`). A turn can end cancelled from
/// both: a node that parks the last of the work commits `Paused` in its own
/// checkpoint, and a cancel can still trip the token before the frontier
/// exits. `Created` goes straight to `Cancelled`: a pre-start cancel must not
/// fabricate a `Running` phase it never had.
fn move_to_final_status(
    exec_state: &mut ExecutionState,
    status: ExecutionStatus,
) -> Result<(), nebula_execution::ExecutionError> {
    if exec_state.status == status {
        return Ok(());
    }
    if status == ExecutionStatus::Cancelled
        && matches!(
            exec_state.status,
            ExecutionStatus::Running | ExecutionStatus::Paused
        )
    {
        exec_state.transition_status(ExecutionStatus::Cancelling)?;
    }
    exec_state.transition_status(status)
}

/// Determine the final execution status with explanatory
/// `termination_reason` (ROADMAP §M0.3).
///
/// # Priority ladder (top wins)
///
/// 1. **`exec_state.terminated_by`** is set — a node returned `ActionResult::Terminate`. This is
///    **authoritative** even if a sibling failed during cancel-driven tear-down (sibling failure
///    after a deliberate stop is collateral noise; the user's explicit signal wins).
///    - `ExplicitStop` → `(Completed, Some(ExplicitStop))`
///    - `ExplicitFail` → `(Failed,    Some(ExplicitFail))`
///    - any other variant (future-proofing for the `nebula_action::TerminationReason`
///      `#[non_exhaustive]` map fallback in [`map_termination_reason`]) → `(Failed,
///      Some(SystemError))`.
/// 2. **`failed_node` is set** with no explicit termination → a node failed at runtime. `(Failed,
///    None)` — engine has nothing to add beyond the failure itself; the failure detail is on the
///    node's `error_message` and the surfacing layer (T4) reports the underlying error.
/// 3. **`cancel_token` cancelled** with no explicit termination → external cancellation (API,
///    admin, engine shutdown). `(Cancelled, Some(Cancelled))`.
/// 4. **Frontier integrity violation** — the loop drained without `failed_node` or cancel but some
///    nodes are non-terminal (frontier integrity (CAS on version)). `(Failed, Some(SystemError))` plus the
///    integrity_violation payload so the caller can emit a diagnostic
///    [`ExecutionEvent::FrontierIntegrityViolation`].
/// 5. **Natural completion** — every node terminal. `(Completed, Some(NaturalCompletion))`.
///
/// `(Failed, None)` from path 2 is intentional and load-bearing: a
/// system-driven failure already carries the error context elsewhere,
/// and the surfacing layer must distinguish "engine ran into an error"
/// (None) from "engine attributes the failure to a system-level
/// invariant breach" (`Some(SystemError)`).
fn determine_final_status(
    failed_node: &Option<(NodeKey, String)>,
    cancel_token: &CancellationToken,
    exec_state: &ExecutionState,
) -> FinalStatusDecision {
    // Priority 1 — explicit termination wins over everything else.
    if let Some((_, reason)) = exec_state.terminated_by.as_ref() {
        let (status, termination_reason) = match reason {
            ExecutionTerminationReason::ExplicitStop { .. } => {
                (ExecutionStatus::Completed, reason.clone())
            },
            ExecutionTerminationReason::ExplicitFail { .. } => {
                (ExecutionStatus::Failed, reason.clone())
            },
            other => {
                // `map_termination_reason` falls back to SystemError
                // for unknown future `nebula_action::TerminationReason`
                // variants. Surface as Failed so callers don't silently
                // promote it to Completed.
                tracing::warn!(
                    execution_id = %exec_state.execution_id,
                    ?other,
                    "terminated_by carried an unexpected variant; treating as Failed"
                );
                (
                    ExecutionStatus::Failed,
                    ExecutionTerminationReason::SystemError,
                )
            },
        };
        tracing::debug!(
            target = "engine::final_status",
            execution_id = %exec_state.execution_id,
            ?status,
            ?termination_reason,
            "final_status_decided (priority 1: explicit termination)"
        );
        return FinalStatusDecision {
            status,
            termination_reason: Some(termination_reason),
            integrity_violation: None,
        };
    }

    // Priority 2 — system-driven failure (no explicit signal).
    if failed_node.is_some() {
        tracing::debug!(
            target = "engine::final_status",
            execution_id = %exec_state.execution_id,
            "final_status_decided (priority 2: failed_node)"
        );
        return FinalStatusDecision {
            status: ExecutionStatus::Failed,
            termination_reason: None,
            integrity_violation: None,
        };
    }

    // Priority 3 — external cancellation (no explicit signal).
    if cancel_token.is_cancelled() {
        tracing::debug!(
            target = "engine::final_status",
            execution_id = %exec_state.execution_id,
            "final_status_decided (priority 3: external cancel)"
        );
        return FinalStatusDecision {
            status: ExecutionStatus::Cancelled,
            termination_reason: Some(ExecutionTerminationReason::Cancelled),
            integrity_violation: None,
        };
    }

    // Priority 4a — the execution waits, and no node is in flight.
    //
    // Two ways lead here. The frontier ended the turn on purpose because
    // nothing is due for long enough (`with_wait_release`): it set `Paused`
    // before it left, and the earliest timer goes to the stored row, so the
    // next turn starts from there. Or the frontier drained with signal-driven
    // waits left, which the rest of this comment is about.
    //
    // A signal-driven wait has `next_attempt_at == None`; the node holds no
    // worker and will not be driven by the timer arm. The frontier exits
    // naturally (all heaps empty, join-set empty) with these nodes still
    // non-terminal — which the old Priority-4 arm would falsely report as a
    // `FrontierIntegrityViolation`. The correct status is `Paused`: the
    // execution is durably suspended awaiting an external signal, not broken.
    //
    // Guards that must all hold:
    //   1. `!non_terminal_signal_waits.is_empty()` — an all-terminal run
    //      must still fall through to Priority-5 `Completed`, never `Paused`.
    //   2. No non-terminal node is `Running` or `Ready` — those states
    //      indicate a genuine frontier bug, not a benign park:
    //        - `Running`: the frontier exited while a worker was still live.
    //        - `Ready`: the node was activated and queued for dispatch but the
    //          frontier exited without spawning it — runnable work was
    //          stranded. (A node merely *blocked behind* a signal wait stays
    //          `Pending`: its wait predecessor is non-terminal, so it is never
    //          activated/enqueued and never reaches `Ready`.)
    //   3. No node holds a timer (`WaitingRetry`, or `Waiting` with
    //      `next_attempt_at`), unless the turn ended for that timer. A drained
    //      frontier has no timers left, so such a node lost its heap entry —
    //      an anomaly that must surface as a `FrontierIntegrityViolation`,
    //      not be masked as `Paused`.
    //      Only genuinely-blocked `Pending` nodes are expected alongside a
    //      signal wait (they activate once the wait is satisfied via
    //      `dispatch_resume`).
    {
        let non_terminal_signal_waits: Vec<NodeKey> = exec_state
            .node_states
            .iter()
            .filter(|(_, ns)| !ns.state.is_terminal())
            .filter(|(_, ns)| ns.state == NodeState::Waiting && ns.next_attempt_at.is_none())
            .map(|(id, _)| id.clone())
            .collect();
        let has_node_in_flight = exec_state.node_states.values().any(|ns| {
            matches!(ns.state, NodeState::Running | NodeState::Ready)
                || (ns.state == NodeState::WaitingRetry && ns.next_attempt_at.is_none())
        });
        let holds_timer = listing::node_timers(exec_state).next().is_some();
        let waits = if holds_timer {
            exec_state.status == ExecutionStatus::Paused
        } else {
            !non_terminal_signal_waits.is_empty()
        };
        if waits && !has_node_in_flight {
            tracing::info!(
                target = "engine::final_status",
                execution_id = %exec_state.execution_id,
                signal_wait_count = non_terminal_signal_waits.len(),
                holds_timer,
                "final_status_decided (priority 4a: nothing in flight — execution \
                 paused until a signal or its next timer)"
            );
            return FinalStatusDecision {
                status: ExecutionStatus::Paused,
                termination_reason: None,
                integrity_violation: None,
            };
        }
    }

    // Priority 4 — frontier integrity violation (frontier integrity (CAS on version)).
    if !exec_state.all_nodes_terminal() {
        let non_terminal: Vec<(NodeKey, NodeState)> = exec_state
            .node_states
            .iter()
            .filter(|(_, ns)| !ns.state.is_terminal())
            .map(|(id, ns)| (id.clone(), ns.state))
            .collect();
        tracing::error!(
            execution_id = %exec_state.execution_id,
            non_terminal_count = non_terminal.len(),
            ?non_terminal,
            "frontier integrity violation: loop exited with non-terminal nodes; \
             marking execution as Failed to satisfy PRODUCT_CANON §11.1"
        );
        return FinalStatusDecision {
            status: ExecutionStatus::Failed,
            termination_reason: Some(ExecutionTerminationReason::SystemError),
            integrity_violation: Some(non_terminal),
        };
    }

    // Priority 5 — natural completion.
    tracing::debug!(
        target = "engine::final_status",
        execution_id = %exec_state.execution_id,
        "final_status_decided (priority 5: natural completion)"
    );
    FinalStatusDecision {
        status: ExecutionStatus::Completed,
        termination_reason: Some(ExecutionTerminationReason::NaturalCompletion),
        integrity_violation: None,
    }
}

/// Placeholder `NodeKey` used in final-state persistence errors.
///
/// Final-state writes are **execution-scoped**, not node-scoped, but
/// [`EngineError::CheckpointFailed`] takes a `NodeKey`. Rather than
/// extend the error shape for one use-site, a stable sentinel lets
/// operators distinguish "no node — final write" from a real node
/// failure in logs.
fn final_state_node_key() -> NodeKey {
    NodeKey::new("final_execution_state").expect("sentinel node key is always valid")
}

/// W-S3e — best-effort cleanup of un-consumed resume tokens after an execution
/// reaches a terminal state.
///
/// Called POST-commit from the engine's terminal sinks (the consolidated final
/// state persist and the no-live-runner cancel-of-parked cleanup). The revoke is
/// deliberately NOT atomic with the terminal transition: mint-on-park rides the
/// `TransitionBatch` so state and token can't diverge on a crash, but the
/// terminal-side cleanup is a separate call. A crash in the window leaves only
/// un-reachable dead token rows, backstopped by the `resume_tokens`
/// `ON DELETE CASCADE` FK and the no-op of a resume targeting a terminal
/// execution (see the `nebula_storage_port::store::resume_token` module docs).
///
/// Because the execution is already durably terminal, a revoke failure must
/// never propagate — it is logged at `warn!` (error + `execution_id` only, no
/// token or hash material) and swallowed. A successful revoke logs the count at
/// `debug!` so the cleanup path is observable.
async fn revoke_resume_tokens_best_effort(
    stores: &crate::store_seam::ExecutionStores,
    scope: &Scope,
    execution_id: &str,
) {
    match stores
        .resume_tokens
        .revoke_on_terminal(scope, execution_id)
        .await
    {
        Ok(tokens_revoked) => {
            tracing::debug!(
                target = "engine::wait",
                execution_id,
                tokens_revoked,
                "revoke_on_terminal: purged un-consumed resume tokens on terminal transition"
            );
        },
        Err(error) => {
            tracing::warn!(
                target = "engine::wait",
                execution_id,
                %error,
                "revoke_on_terminal: best-effort resume-token cleanup failed; the execution is \
                 already terminal — the FK ON DELETE CASCADE backstop will reclaim the dead rows"
            );
        },
    }
}

/// Extract the `status` field from a persisted execution-state JSON
/// snapshot in a best-effort, lossy way.
///
/// Used by CAS-conflict reporting (issue #333) to attach the
/// observer-visible external status to the typed [`EngineError::CasConflict`]
/// payload. Never panics: unknown shapes render as `"unknown"`.
fn parse_observed_status(state_json: &serde_json::Value) -> String {
    state_json
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_owned()
}

/// Parse a persisted execution-state JSON snapshot back into the
/// typed [`ExecutionStatus`] enum.
///
/// Returns `None` when the snapshot is missing the `status` key or
/// carries a value the engine does not recognise. Used by the final
/// checkpoint reconciliation path (issue #333) to decide whether an
/// externally-driven state is already terminal — in which case the
/// engine honors it instead of overwriting.
fn parse_observed_execution_status(state_json: &serde_json::Value) -> Option<ExecutionStatus> {
    state_json
        .get("status")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
}

// ── Input resolution ────────────────────────────────────────────────────────

/// Resolve node input, partitioning by `to_port` into flow input and support inputs.
///
/// Connections with `to_port = None` feed the main flow input (same as before).
/// Connections with `to_port = Some(port_name)` are collected into a per-port
/// map of values, delivered to the action via `ActionContext::support_inputs`.
fn resolve_node_input_with_support(
    node_key: NodeKey,
    graph: &DependencyGraph,
    outputs: &DashMap<NodeKey, serde_json::Value>,
    workflow_input: &serde_json::Value,
    activated_edges: &ActivatedEdges,
) -> (serde_json::Value, HashMap<PortKey, Vec<serde_json::Value>>) {
    let activated = activated_edges.get(&node_key).cloned().unwrap_or_default();

    // Partition incoming connections by to_port
    let incoming = graph.incoming_connections(node_key);
    let mut flow_predecessors: Vec<NodeKey> = Vec::new();
    let mut support_inputs: HashMap<PortKey, Vec<serde_json::Value>> = HashMap::new();

    for conn in &incoming {
        let source = conn.from_node.clone();
        if !activated.contains(&(source.clone(), conn.effective_from_port().clone())) {
            continue;
        }
        match &conn.to_port {
            None => {
                if !flow_predecessors.contains(&source) {
                    flow_predecessors.push(source);
                }
            },
            Some(port_name) => {
                if let Some(output) = outputs.get(&source) {
                    support_inputs
                        .entry(port_name.clone())
                        .or_default()
                        .push(output.value().clone());
                }
            },
        }
    }

    // Resolve main flow input from flow predecessors
    let flow_input = if flow_predecessors.is_empty() {
        // No flow predecessors — use workflow-level input (entry node) or Null
        if activated.is_empty() {
            workflow_input.clone()
        } else {
            serde_json::Value::Null
        }
    } else if flow_predecessors.len() == 1 {
        outputs
            .get(&flow_predecessors[0])
            .map_or(serde_json::Value::Null, |v| v.value().clone())
    } else {
        let mut merged = serde_json::Map::new();
        for pred_id in &flow_predecessors {
            if let Some(output) = outputs.get(pred_id) {
                merged.insert(pred_id.to_string(), output.value().clone());
            }
        }
        serde_json::Value::Object(merged)
    };

    (flow_input, support_inputs)
}

/// Map an `ActionResult::Terminate` reason from the action layer into
/// the engine's `ExecutionTerminationReason` (ROADMAP §M0.3).
///
/// Pure conversion; the caller carries the result into
/// [`ExecutionState::set_terminated_by`]. The `by_node` field is
/// duplicated on both the outer tuple in `terminated_by` and the inner
/// reason variant so that downstream consumers (audit log, event bus)
/// can carry the reason on its own without losing provenance.
///
/// `nebula_action::TerminationReason` is `#[non_exhaustive]`. Future
/// variants land as `SystemError` here — never silently `Cancelled` or
/// `NaturalCompletion`, both of which would lose audit fidelity.
/// Adding a new variant upstream surfaces here as a `tracing::error!`
/// invariant breach so the gap is visible before any persisted state
/// rolls forward.
fn map_termination_reason(
    by_node: NodeKey,
    reason: &nebula_action::TerminationReason,
) -> ExecutionTerminationReason {
    match reason {
        nebula_action::TerminationReason::Success { note } => {
            ExecutionTerminationReason::ExplicitStop {
                by_node,
                note: note.clone(),
            }
        },
        nebula_action::TerminationReason::Failure { code, message } => {
            ExecutionTerminationReason::ExplicitFail {
                by_node,
                code: code.as_str().into(),
                message: message.clone(),
            }
        },
        other => {
            tracing::error!(
                target = "engine::frontier",
                ?other,
                "unknown TerminationReason variant — treating as SystemError; \
                 add explicit mapping in map_termination_reason"
            );
            ExecutionTerminationReason::SystemError
        },
    }
}

fn primary_output(
    result: &ActionResult<serde_json::Value>,
) -> Option<&nebula_action::ActionOutput<serde_json::Value>> {
    match result {
        ActionResult::Success { output }
        | ActionResult::Continue { output, .. }
        | ActionResult::Break { output, .. }
        | ActionResult::Branch { output, .. } => Some(output),
        ActionResult::Skip { output, .. } => output.as_ref(),
        ActionResult::Route { data, .. } => Some(data),
        ActionResult::MultiOutput { main_output, .. } => main_output.as_ref(),
        ActionResult::Wait { partial_output, .. } => partial_output.as_ref(),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
