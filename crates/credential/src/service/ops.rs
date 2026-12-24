//! What a registered credential type can do, as a table of function pointers.
//!
//! `#[credential]` writes one [`DeclaresCredentialOperations`] impl per type.
//! It lists the operations through [`CredentialOperations`], whose methods are
//! bounded by the capability sub-traits, so a type cannot declare an operation
//! it does not implement. [`CredentialRegistry`](crate::CredentialRegistry)
//! keeps the erased table next to the admitted definition of the type: a key
//! that is in the catalog can run, and a capability is reported exactly when
//! its operation is there.

use std::any::Any;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;

use nebula_core::auth::{AuthPattern, AuthScheme, RefreshStrategyKind, SchemeFamily};
use nebula_schema::{ValidSchema, ValidationError, ValidationReport};

use crate::contract::registry::RegisteredCredential;
use crate::pending_store::PendingStateStore;
use crate::resolve::{InteractionRequest, RefreshPolicy, TestResult, UserInput};
use crate::runtime::executor::{execute_begin_as, execute_continue_with_expectation};
use crate::runtime::{ResolveResponse, dispatch_revoke, dispatch_test, execute_resolve};
use crate::state_envelope::{
    EncodedState, StateEnvelopeError, decode_state_payload, encode_state_payload,
    rewrap_state_payload,
};
use crate::{
    AccountName, Capabilities, Credential, CredentialContext, CredentialState, ErasedPendingStore,
    Interactive, PendingToken, ReauthReason, RefreshAttempt, RefreshNotAppliedContext, Refreshable,
    Revocable, StateWireFingerprint, Testable,
    contract::{RefreshReauthPhase, RefreshReportKind},
};

use super::acquisition_intent::{
    AcquisitionExpectation, AcquisitionIntent, AcquisitionPending, StartedAcquisition,
};
use super::error::{CredentialServiceError, CredentialValidationIssue, CredentialValidationReport};
use super::properties::OpenProperties;

#[cfg(test)]
#[path = "ops_tests.rs"]
mod tests;

// ── What a type declares ───────────────────────────────────────────

/// Names the operations of a credential type. Written by `#[credential]`.
///
/// There is no default: an impl written by hand has to list its operations
/// too. One it leaves out is reported as unsupported; one the type does not
/// implement does not compile.
#[diagnostic::on_unimplemented(
    message = "`{Self}` does not declare its credential operations",
    note = "write the `impl Credential` with `#[credential(key = \"...\")]`, which declares them"
)]
pub trait DeclaresCredentialOperations: Credential + Sized {
    /// The operations this type supports.
    fn operations() -> CredentialOperations<Self>;
}

/// The operations of one credential type, collected method by method.
#[must_use]
pub struct CredentialOperations<C> {
    table: ErasedOperations,
    credential: PhantomData<fn() -> C>,
}

impl<C: Credential> CredentialOperations<C> {
    /// What every credential type can do: acquire state from its form, and
    /// project the state into the scheme a consumer receives.
    pub fn new() -> Self {
        Self {
            table: ErasedOperations {
                resolve: resolve::<C>,
                project: project::<C>,
                rewrap: rewrap::<C>,
                interactive: None,
                refresh: None,
                revoke: None,
                test: None,
            },
            credential: PhantomData,
        }
    }

    /// Acquisition may need the user: a redirect, a code, a poll.
    pub fn interactive(mut self) -> Self
    where
        C: Interactive,
    {
        self.table.interactive = Some(InteractiveOperations {
            begin: begin::<C>,
            resume: resume::<C>,
            started: started::<C>,
        });
        self
    }

    /// Stored material can be renewed, under the timing policy of the type.
    pub fn refreshable(mut self) -> Self
    where
        C: Refreshable,
    {
        self.table.refresh = Some(RefreshOperation {
            run: refresh::<C>,
            can_run: can_refresh::<C>,
            policy: C::REFRESH_POLICY,
            family_can_refresh: <C::Scheme as AuthScheme>::Family::supports_active_refresh(),
            family_pattern: <C::Scheme as AuthScheme>::Family::pattern(),
            family_classes: <C::Scheme as AuthScheme>::Family::refresh_classes(),
        });
        self
    }

    /// Material can be revoked at the provider.
    pub fn revocable(mut self) -> Self
    where
        C: Revocable,
    {
        self.table.revoke = Some(revoke::<C>);
        self
    }

    /// Material can be probed at the provider.
    pub fn testable(mut self) -> Self
    where
        C: Testable,
    {
        self.table.test = Some(test::<C>);
        self
    }

    pub(crate) fn erase(self) -> ErasedOperations {
        self.table
    }
}

impl<C: Credential> Default for CredentialOperations<C> {
    fn default() -> Self {
        Self::new()
    }
}

// ── The erased table ───────────────────────────────────────────────

type OperationFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

type ResolveFn = for<'a> fn(
    &'a ValidSchema,
    serde_json::Value,
    &'a CredentialContext,
) -> OperationFuture<'a, Result<AcquireOutcome, CredentialServiceError>>;

type BeginFn = for<'a> fn(
    &'a ValidSchema,
    serde_json::Value,
    &'a CredentialContext,
    &'a ErasedPendingStore,
    AcquisitionIntent,
) -> OperationFuture<'a, Result<AcquireOutcome, CredentialServiceError>>;

type ResumeFn = for<'a> fn(
    &'a PendingToken,
    &'a UserInput,
    &'a CredentialContext,
    &'a ErasedPendingStore,
    AcquisitionExpectation,
) -> OperationFuture<'a, Result<AcquireOutcome, CredentialServiceError>>;

type StartedFn =
    for<'a> fn(
        &'a PendingToken,
        &'a CredentialContext,
        &'a ErasedPendingStore,
    ) -> OperationFuture<'a, Result<StartedAcquisition, CredentialServiceError>>;

/// The erased guard never leaves this crate as it is: every caller seals it in
/// an opaque [`ErasedCredentialGuard`](crate::ErasedCredentialGuard).
type ProjectFn = fn(StoredState<'_>) -> Result<Box<dyn Any + Send + Sync>, CredentialServiceError>;

/// The stored state as it is, ready to be stored with other extras.
type RewrapFn = fn(StoredState<'_>) -> Result<EncodedState, CredentialServiceError>;

type StoredStateFn<T> =
    for<'a> fn(StoredState<'a>, &'a CredentialContext) -> OperationFuture<'a, T>;

/// Stored state with the row columns its envelope is checked against.
#[derive(Clone, Copy)]
pub(crate) struct StoredState<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) kind: &'a str,
    pub(crate) version: u32,
}

impl<'a> From<&'a crate::StoredLiveCredential> for StoredState<'a> {
    fn from(stored: &'a crate::StoredLiveCredential) -> Self {
        Self {
            data: stored.data(),
            kind: stored.state_kind(),
            version: stored.state_version(),
        }
    }
}

/// [`CredentialOperations`] without the type they came from.
#[derive(Clone, Copy)]
pub struct ErasedOperations {
    resolve: ResolveFn,
    pub(crate) project: ProjectFn,
    pub(crate) rewrap: RewrapFn,
    interactive: Option<InteractiveOperations>,
    pub(crate) refresh: Option<RefreshOperation>,
    revoke: Option<StoredStateFn<Result<(), CredentialServiceError>>>,
    test: Option<StoredStateFn<Result<TestResult, CredentialServiceError>>>,
}

impl ErasedOperations {
    pub(crate) fn capabilities(&self) -> Capabilities {
        let mut capabilities = Capabilities::empty();
        capabilities.set(Capabilities::INTERACTIVE, self.interactive.is_some());
        capabilities.set(Capabilities::REFRESHABLE, self.refresh.is_some());
        capabilities.set(Capabilities::REVOCABLE, self.revoke.is_some());
        capabilities.set(Capabilities::TESTABLE, self.test.is_some());
        capabilities
    }
}

#[derive(Clone, Copy)]
pub(crate) struct InteractiveOperations {
    begin: BeginFn,
    pub(crate) resume: ResumeFn,
    /// Reads what the acquisition behind a token was started for.
    pub(crate) started: StartedFn,
}

/// How to renew material, with the facts of the type that admission checks and
/// the retry gate and the scheduler use.
#[derive(Clone, Copy)]
pub(crate) struct RefreshOperation {
    pub(crate) run: StoredStateFn<RefreshExecutionResult>,
    /// Whether the stored state holds what `run` needs.
    pub(crate) can_run: fn(StoredState<'_>) -> Result<bool, CredentialServiceError>,
    pub(crate) policy: RefreshPolicy,
    pub(crate) family_can_refresh: bool,
    pub(crate) family_pattern: AuthPattern,
    pub(crate) family_classes: &'static [RefreshStrategyKind],
}

impl RegisteredCredential {
    /// Acquire state in one step, the way create and update do. A type that
    /// needs the user for it is refused.
    pub(crate) async fn resolve(
        &self,
        props: serde_json::Value,
        ctx: &CredentialContext,
    ) -> Result<ResolvedState, CredentialServiceError> {
        let schema = self.definition.base().schema();
        match (self.operations.resolve)(schema, props, ctx).await? {
            AcquireOutcome::Complete(state) => Ok(state),
            AcquireOutcome::Pending { .. } | AcquireOutcome::Retry { .. } => Err(
                CredentialServiceError::validation("", "credential.interactive_required"),
            ),
        }
    }

    /// Start an acquisition that may stop to wait for the user or a poll.
    pub(crate) async fn acquire(
        &self,
        props: serde_json::Value,
        ctx: &CredentialContext,
        pending: &ErasedPendingStore,
        intent: AcquisitionIntent,
    ) -> Result<AcquireOutcome, CredentialServiceError> {
        let schema = self.definition.base().schema();
        match self.operations.interactive {
            Some(interactive) => (interactive.begin)(schema, props, ctx, pending, intent).await,
            None => (self.operations.resolve)(schema, props, ctx).await,
        }
    }

    pub(crate) fn interactive(&self) -> Result<InteractiveOperations, CredentialServiceError> {
        self.supported("interactive", self.operations.interactive)
    }

    pub(crate) fn refresh(&self) -> Result<RefreshOperation, CredentialServiceError> {
        self.supported("refresh", self.operations.refresh)
    }

    pub(crate) fn revoke(
        &self,
    ) -> Result<StoredStateFn<Result<(), CredentialServiceError>>, CredentialServiceError> {
        self.supported("revoke", self.operations.revoke)
    }

    pub(crate) fn test(
        &self,
    ) -> Result<StoredStateFn<Result<TestResult, CredentialServiceError>>, CredentialServiceError>
    {
        self.supported("test", self.operations.test)
    }

    fn supported<T>(
        &self,
        capability: &str,
        operation: Option<T>,
    ) -> Result<T, CredentialServiceError> {
        operation.ok_or_else(|| CredentialServiceError::CapabilityUnsupported {
            capability: capability.to_owned(),
            key: self.definition.base().key().to_string(),
        })
    }
}

// ── What an operation returns ──────────────────────────────────────

/// Serialized credential state produced by a credential type, ready to
/// persist via the layered store (the `EncryptionLayer` ciphers `data`).
pub(crate) struct ResolvedState {
    /// Serialized `C::State` bytes. Plaintext in-process (the store's
    /// `EncryptionLayer` ciphers it at rest); wiped on drop per credential
    /// secrecy.
    pub(crate) data: EncodedState,
    /// `<C::State as CredentialState>::KIND`.
    pub(crate) state_kind: String,
    /// `<C::State as CredentialState>::VERSION`.
    pub(crate) state_version: u32,
    /// `C::State::expires_at()` at resolve time, if any.
    pub(crate) expires_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Whose account it is, if the provider said so.
    pub(crate) account: Option<AccountName>,
    /// The open part of what it was made from, for its edit form.
    pub(crate) properties: Option<OpenProperties>,
    /// Evidence governing whether a failed durable write may be replayed.
    pub(crate) completion_evidence: AcquisitionCompletionEvidence,
}

/// Evidence available when an acquisition reports a complete credential.
///
/// The erased [`Credential`] contract does not currently prove that an
/// initial `resolve`/`begin` completion was purely local. Such completions are
/// therefore conservatively retry-unsafe if the following durable write
/// definitely fails. An interactive continuation is stronger evidence: the
/// pending authority has been consumed and provider work has completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AcquisitionCompletionEvidence {
    /// Initial resolution completed, but the erased contract carries no proof
    /// that it stayed on the local side of the provider boundary.
    ProviderBoundaryUnproven,
    /// An interactive continuation completed after its pending authority was
    /// consumed or authoritatively observed for polling.
    InteractiveContinuationComplete,
}

impl AcquisitionCompletionEvidence {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ProviderBoundaryUnproven => "provider_boundary_unproven",
            Self::InteractiveContinuationComplete => "interactive_continuation_complete",
        }
    }
}

/// Outcome of an acquisition attempt before the service decides whether
/// to persist (`Complete`) or surface an interaction (`Pending`). This is
/// the raw [`ResolveResponse`] shape projected to secret-free pieces: the
/// `Complete` arm carries serialized state for the service's persistence decision,
/// the `Pending` arm carries only the opaque token + the UI instruction.
pub(crate) enum AcquireOutcome {
    /// Credential resolved synchronously — `state` is ready to persist
    /// through creation or fenced reauthorization replacement.
    Complete(ResolvedState),
    /// Interactive acquisition kicked off — the caller surfaces the
    /// token + interaction and resumes via the continue path.
    Pending {
        /// Opaque pending-store handle (stringified for transport).
        token: PendingToken,
        /// What the UI must show / do next.
        interaction: InteractionRequest,
    },
    /// Framework asked to poll again after `after`.
    Retry {
        /// Delay before the next continuation poll.
        after: std::time::Duration,
    },
}

/// Result of one erased refresh implementation.
///
/// Framework-only phases remain explicit here so the coordinator can release
/// L2 only for proof-bearing no-effect outcomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshCommitPhase {
    ProviderConfirmed,
    LocalOnly,
}

pub(crate) enum RefreshExecutionResult {
    /// This caller refreshed; the service CAS-persists this freshly
    /// serialized state.
    Rewrote {
        /// Freshly serialized post-refresh `C::State` bytes.
        data: EncodedState,
        /// The version axis the service must stamp on the row's
        /// `state_version` column: `<C::State as CredentialState>::VERSION`,
        /// the same value the envelope's `interface_version` carries. The
        /// service-side rewrite is type-erased, so the erased operation is the
        /// only place that knows it — stamping the stored (possibly legacy)
        /// axis there would leave the row disagreeing with its own envelope.
        state_version: u32,
        /// `<C::State as CredentialState>::expires_at()` read off the
        /// *refreshed* state. A refresh that rotated the token typically
        /// produces a new expiry; the service must persist this, not the
        /// stale pre-refresh `expires_at` (otherwise a refreshed
        /// credential keeps its old — possibly already-elapsed — expiry).
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
        /// Side-effect phase that controls durable-finalization safety.
        phase: RefreshCommitPhase,
    },
    /// The implementation requested a durable reauthentication transition.
    ReauthRequired {
        reason: ReauthReason,
        phase: RefreshReauthPhase,
    },
    /// Linear evidence proved the provider transition was not applied.
    NotApplied(Box<RefreshNotAppliedContext>),
    /// Provider dispatch may have changed state.
    OutcomeUnknown,
    /// Provider work completed, but local state serialization failed.
    PostProviderPersistence,
    /// Providerless refresh state could not be serialized.
    LocalFinalizationFailed,
    /// State decoding failed before the implementation received its attempt.
    PreparationFailed(CredentialServiceError),
}

// ── One function per operation ─────────────────────────────────────

fn resolve<'a, C: Credential>(
    schema: &'a ValidSchema,
    props: serde_json::Value,
    ctx: &'a CredentialContext,
) -> OperationFuture<'a, Result<AcquireOutcome, CredentialServiceError>> {
    Box::pin(async move {
        let (properties, open) = prepare_properties::<C>(schema, props)?;
        let response = execute_resolve::<C>(&properties, ctx)
            .await
            .map_err(executor_error_to_service_error)?;
        map_resolve_response::<C>(
            response,
            open,
            AcquisitionCompletionEvidence::ProviderBoundaryUnproven,
        )
    })
}

fn begin<'a, C: Interactive>(
    schema: &'a ValidSchema,
    props: serde_json::Value,
    ctx: &'a CredentialContext,
    pending: &'a ErasedPendingStore,
    intent: AcquisitionIntent,
) -> OperationFuture<'a, Result<AcquireOutcome, CredentialServiceError>> {
    Box::pin(async move {
        let (properties, open) = prepare_properties::<C>(schema, props)?;
        let started = StartedAcquisition {
            intent,
            properties: open.clone(),
        };
        let response = execute_begin_as::<C, _>(&properties, ctx, pending, started)
            .await
            .map_err(executor_error_to_service_error)?;
        map_resolve_response::<C>(
            response,
            open,
            AcquisitionCompletionEvidence::ProviderBoundaryUnproven,
        )
    })
}

fn resume<'a, C: Interactive>(
    token: &'a PendingToken,
    input: &'a UserInput,
    ctx: &'a CredentialContext,
    pending: &'a ErasedPendingStore,
    expected: AcquisitionExpectation,
) -> OperationFuture<'a, Result<AcquireOutcome, CredentialServiceError>> {
    Box::pin(async move {
        let response =
            execute_continue_with_expectation::<C, _>(token, input, ctx, pending, expected)
                .await
                .map_err(executor_error_to_service_error)?;
        map_resolve_response::<C>(
            response,
            // The caller has them from `started`.
            None,
            AcquisitionCompletionEvidence::InteractiveContinuationComplete,
        )
    })
}

fn started<'a, C: Interactive>(
    token: &'a PendingToken,
    ctx: &'a CredentialContext,
    pending: &'a ErasedPendingStore,
) -> OperationFuture<'a, Result<StartedAcquisition, CredentialServiceError>> {
    Box::pin(async move {
        let session = ctx
            .session_id()
            .ok_or(CredentialServiceError::SessionRequired {
                capability: "continue",
            })?;
        let stored: AcquisitionPending<C::Pending> = pending
            .get_bound(C::KEY, token, ctx.owner_id(), session)
            .await
            .map_err(|error| {
                executor_error_to_service_error(crate::runtime::ExecutorError::PendingStore(error))
            })?;
        Ok(stored.started(C::KEY))
    })
}

fn project<C: Credential>(
    stored: StoredState<'_>,
) -> Result<Box<dyn Any + Send + Sync>, CredentialServiceError> {
    if stored.kind != <C::State as CredentialState>::KIND {
        return Err(CredentialServiceError::InvalidSlotState);
    }
    // The row's `state_version` is deliberately NOT compared against
    // `C::State::VERSION` here: the envelope choke point is the single
    // place that version-checks, so an unsupported stored shape surfaces
    // as the distinct `StateEnvelopeRefused` instead of collapsing to
    // `InvalidSlotState` before the choke point can classify it.
    let state: C::State =
        decode_state_payload::<C::State>(stored.data, stored.kind, stored.version)
            .map_err(map_state_envelope_error_invalid_slot)?
            .into_state()
            .map_err(|_| CredentialServiceError::InvalidSlotState)?;
    Ok(Box::new(crate::CredentialGuard::new(C::project(&state))))
}

fn rewrap<C: Credential>(stored: StoredState<'_>) -> Result<EncodedState, CredentialServiceError> {
    rewrap_state_payload::<C::State>(stored.data, stored.kind, stored.version)
        .map_err(map_state_envelope_error_internal)
}

fn test<'a, C: Testable>(
    stored: StoredState<'a>,
    ctx: &'a CredentialContext,
) -> OperationFuture<'a, Result<TestResult, CredentialServiceError>> {
    Box::pin(async move {
        let state: C::State = deserialize_state(stored)?;
        let scheme = C::project(&state);
        dispatch_test::<C>(&scheme, ctx).await.map_err(|error| {
            CredentialServiceError::Provider(format!("credential test failed: {error}"))
        })
    })
}

fn can_refresh<C: Refreshable>(stored: StoredState<'_>) -> Result<bool, CredentialServiceError> {
    let state: C::State = deserialize_state(stored)?;
    Ok(state.can_refresh())
}

/// Bridges to the type's own refresh. The caller already owns the durable claim
/// and re-persists the `Rewrote` bytes under compare-and-swap.
fn refresh<'a, C: Refreshable>(
    stored: StoredState<'a>,
    ctx: &'a CredentialContext,
) -> OperationFuture<'a, RefreshExecutionResult> {
    Box::pin(async move {
        let mut state: C::State = match deserialize_state(stored) {
            Ok(state) => state,
            Err(error) => return RefreshExecutionResult::PreparationFailed(error),
        };
        let report = <C as Refreshable>::refresh(
            &mut state,
            RefreshAttempt::new(ctx, C::REFRESH_EXECUTION_MODE),
        )
        .await
        .into_kind();
        match report {
            RefreshReportKind::ProviderRefreshed => {
                rewrite(&state, RefreshCommitPhase::ProviderConfirmed)
            },
            RefreshReportKind::LocallyRefreshed => rewrite(&state, RefreshCommitPhase::LocalOnly),
            RefreshReportKind::ReauthRequired { reason, phase } => {
                RefreshExecutionResult::ReauthRequired { reason, phase }
            },
            RefreshReportKind::NotApplied(context) => RefreshExecutionResult::NotApplied(context),
            RefreshReportKind::OutcomeUnknown => RefreshExecutionResult::OutcomeUnknown,
        }
    })
}

/// Encode refreshed state for the write-back.
///
/// The expiry is read off the *refreshed* state: a token rotation typically
/// sets a new one, and persisting the old would leave a fresh credential with
/// an elapsed expiry.
fn rewrite<S: CredentialState + StateWireFingerprint>(
    state: &S,
    phase: RefreshCommitPhase,
) -> RefreshExecutionResult {
    let expires_at = state.expires_at();
    // Cleartext envelope serialization for the encrypted-at-rest store.
    let Ok(data) = crate::serde_secret::expose_for_serialization(|| encode_state_payload(state))
    else {
        tracing::warn!(
            refresh.commit_phase = ?phase,
            "credential refresh succeeded but state serialization failed"
        );
        return match phase {
            RefreshCommitPhase::ProviderConfirmed => {
                RefreshExecutionResult::PostProviderPersistence
            },
            RefreshCommitPhase::LocalOnly => RefreshExecutionResult::LocalFinalizationFailed,
        };
    };
    RefreshExecutionResult::Rewrote {
        data,
        state_version: S::VERSION,
        expires_at,
        phase,
    }
}

/// `Revocable::revoke` may change the state it is given, for example clear a
/// server-side handle. The change is dropped on purpose: the caller then writes
/// a tombstone over the row, which holds no state, so there is nothing to keep.
fn revoke<'a, C: Revocable>(
    stored: StoredState<'a>,
    ctx: &'a CredentialContext,
) -> OperationFuture<'a, Result<(), CredentialServiceError>> {
    Box::pin(async move {
        let mut state: C::State = deserialize_state(stored)?;
        dispatch_revoke::<C>(&mut state, ctx)
            .await
            .map_err(|error| match error {
                // The integration may know that provider work completed
                // and only local finalization failed.
                crate::CredentialError::PostProviderPersistence => {
                    CredentialServiceError::RevokePostProviderPersistence
                },
                // Once the erased revoke implementation is entered, any
                // other error is phase-ambiguous: the trait has no proof
                // that provider-side revocation did not occur.
                _ => CredentialServiceError::OutcomeUnknown,
            })
    })
}

// ── Decoding and classification ────────────────────────────────────

/// The typed properties, with their open part for the edit form.
#[tracing::instrument(name = "credential.properties.prepare", skip_all)]
fn prepare_properties<C>(
    schema: &ValidSchema,
    props: serde_json::Value,
) -> Result<(C::Config, Option<OpenProperties>), CredentialServiceError>
where
    C: Credential,
{
    let refused = |error| property_errors(schema, std::iter::once(&error));
    let report = |report: ValidationReport| property_errors(schema, report.errors());
    let open = OpenProperties::of(schema, &props);
    let values = schema.values_from_wire(props).map_err(refused)?;
    let prepared = schema.validate(values).map_err(report)?;
    let resolved = prepared.resolve_data().map_err(report)?;
    let properties = resolved.into_typed_exposing_secrets().map_err(refused)?;
    Ok((properties, open))
}

fn property_errors<'e>(
    schema: &ValidSchema,
    errors: impl Iterator<Item = &'e ValidationError>,
) -> CredentialServiceError {
    let mut issues = errors.map(|error| CredentialValidationIssue::property(schema, error));
    let Some(first) = issues.next() else {
        return CredentialServiceError::Internal(
            "schema validation returned an empty error report".to_owned(),
        );
    };
    CredentialServiceError::ValidationFailed {
        report: CredentialValidationReport::from_issues(first, issues.collect()),
    }
}

/// Map a canonical [`ResolveResponse`] into the secret-free
/// [`AcquireOutcome`]. Shared by `resolve`, `begin` and `continue_resolve`, so
/// all three surface `Pending`/`Retry` identically.
fn map_resolve_response<C>(
    response: ResolveResponse<C::State>,
    properties: Option<OpenProperties>,
    evidence: AcquisitionCompletionEvidence,
) -> Result<AcquireOutcome, CredentialServiceError>
where
    C: Credential,
{
    match response {
        ResolveResponse::Complete { state, account } => {
            serialize_state(&state, account, properties, evidence).map(AcquireOutcome::Complete)
        },
        ResolveResponse::Pending { token, interaction } => {
            Ok(AcquireOutcome::Pending { token, interaction })
        },
        ResolveResponse::Retry { after, .. } => Ok(AcquireOutcome::Retry { after }),
    }
}

/// Map a state-envelope choke-point failure for the service surfaces.
///
/// The envelope checks surface as the distinct
/// [`CredentialServiceError::StateEnvelopeRefused`] (never collapsed into
/// `Internal`/`InvalidSlotState` — the trap this choke point exists to close).
/// A corrupt legacy payload — neither an envelope nor valid legacy JSON —
/// keeps the surface's pre-envelope corrupt-row class: the envelope checks
/// are not implicated.
fn map_state_envelope_error(
    error: StateEnvelopeError,
    corrupt_legacy: CredentialServiceError,
) -> CredentialServiceError {
    match error {
        StateEnvelopeError::LegacyStateParseFailed => corrupt_legacy,
        error => CredentialServiceError::StateEnvelopeRefused(error),
    }
}

/// [`map_state_envelope_error`] with the slot-projection surface's corrupt-row
/// class (`InvalidSlotState`, as a failed projection has always mapped).
fn map_state_envelope_error_invalid_slot(error: StateEnvelopeError) -> CredentialServiceError {
    map_state_envelope_error(error, CredentialServiceError::InvalidSlotState)
}

/// [`map_state_envelope_error`] with the capability-operation surfaces'
/// corrupt-row class (`Internal`, as a failed state decode has always mapped).
fn map_state_envelope_error_internal(error: StateEnvelopeError) -> CredentialServiceError {
    map_state_envelope_error(
        error,
        CredentialServiceError::Internal("stored credential state is invalid".to_owned()),
    )
}

#[tracing::instrument(name = "credential.state.serialize", skip_all, fields(state_kind = S::KIND))]
fn serialize_state<S: CredentialState + StateWireFingerprint>(
    state: &S,
    account: Option<AccountName>,
    properties: Option<OpenProperties>,
    completion_evidence: AcquisitionCompletionEvidence,
) -> Result<ResolvedState, CredentialServiceError> {
    // Bytes cross directly into the owned encryption boundary. A provider's
    // serializer error can include secret data and must never be formatted.
    let data = crate::serde_secret::expose_for_serialization(|| encode_state_payload(state))
        .map_err(|_| {
            tracing::warn!("credential state serialization failed");
            match completion_evidence {
                AcquisitionCompletionEvidence::ProviderBoundaryUnproven
                | AcquisitionCompletionEvidence::InteractiveContinuationComplete => {
                    CredentialServiceError::AcquisitionFinalizationRequired
                },
            }
        })?;
    Ok(ResolvedState {
        data,
        state_kind: S::KIND.to_owned(),
        state_version: S::VERSION,
        expires_at: state.expires_at(),
        account,
        properties,
        completion_evidence,
    })
}

#[tracing::instrument(name = "credential.state.deserialize", skip_all, fields(state_kind = S::KIND))]
fn deserialize_state<S: CredentialState + StateWireFingerprint>(
    stored: StoredState<'_>,
) -> Result<S, CredentialServiceError> {
    // The single fail-closed decode choke point: unsupported version, axis
    // disagreement, kind tag, and schema fingerprint all refuse here (as
    // `StateEnvelopeRefused`); pre-envelope legacy rows decode directly.
    let body = decode_state_payload::<S>(stored.data, stored.kind, stored.version)
        .map_err(map_state_envelope_error_internal)?;
    body.into_state().map_err(|_| {
        tracing::warn!("stored credential state is invalid");
        CredentialServiceError::Internal("stored credential state is invalid".to_owned())
    })
}

/// Map a framework [`ExecutorError`](crate::runtime::ExecutorError) from an
/// `execute_resolve` / `execute_continue` call onto a `CredentialServiceError`,
/// preserving the fault class instead of flattening everything to
/// `ValidationFailed` (which the API renders as a client 400).
///
/// Only a polling timeout is replay-safe and transient. A timeout after
/// entering erased initial/provider work is `OutcomeUnknown`. Pending-store
/// failures before provider dispatch retain their ordinary classification;
/// after an exact provider result, an ambiguous backend acknowledgement is
/// `OutcomeUnknown` while a definite local refusal requires acquisition
/// reconciliation. An absent / expired / already-consumed token before
/// dispatch means "restart the interactive flow" (401), and only a genuine
/// input problem stays `validation` (400).
fn executor_error_to_service_error(e: crate::runtime::ExecutorError) -> CredentialServiceError {
    use crate::pending_store::PendingStoreError;
    use crate::runtime::ExecutorError;
    match e {
        ExecutorError::Timeout { timeout } => CredentialServiceError::TransientProvider(format!(
            "credential resolution timed out after {timeout:?}"
        )),
        ExecutorError::ProviderOutcomeUnknown => CredentialServiceError::OutcomeUnknown,
        ExecutorError::PendingStore(PendingStoreError::Backend(_)) => CredentialServiceError::Store,
        ExecutorError::PendingStore(PendingStoreError::ValidationFailed { .. }) => {
            CredentialServiceError::validation("", "credential.pending_invalid")
        },
        ExecutorError::PendingStore(
            PendingStoreError::NotFound
            | PendingStoreError::Expired
            | PendingStoreError::AlreadyConsumed,
        ) => CredentialServiceError::PendingExpired,
        ExecutorError::MissingSessionId => CredentialServiceError::SessionRequired {
            capability: "resolve",
        },
        ExecutorError::InvalidContinuationOutcome => {
            CredentialServiceError::AcquisitionFinalizationRequired
        },
        ExecutorError::PostProviderPendingFinalization(PendingStoreError::Backend(_)) => {
            CredentialServiceError::OutcomeUnknown
        },
        ExecutorError::PostProviderPendingFinalization(_) => {
            CredentialServiceError::AcquisitionFinalizationRequired
        },
        ExecutorError::Credential(ce) => credential_error_to_service_error(ce),
    }
}

/// Classify a [`CredentialError`](crate::CredentialError) surfaced by a
/// credential implementation into a `CredentialServiceError`, keeping its
/// transient / terminal / validation character rather than collapsing it to a
/// blanket `ValidationFailed`.
fn credential_error_to_service_error(e: crate::CredentialError) -> CredentialServiceError {
    use nebula_error::{Classify, ErrorCategory};
    match &e {
        crate::CredentialError::OutcomeUnknown => return CredentialServiceError::OutcomeUnknown,
        crate::CredentialError::PostProviderPersistence => {
            return CredentialServiceError::AcquisitionFinalizationRequired;
        },
        // A code names what the user has to change, so the answer is theirs to
        // act on and not a provider that will be better later.
        crate::CredentialError::Provider(context) => {
            if let Some(code) = context.code() {
                return CredentialServiceError::validation("", code);
            }
        },
        _ => {},
    }
    if e.is_retryable() {
        return CredentialServiceError::TransientProvider(e.to_string());
    }
    match e.category() {
        ErrorCategory::Validation | ErrorCategory::NotFound => {
            CredentialServiceError::validation("", "credential.invalid")
        },
        ErrorCategory::External => CredentialServiceError::Provider(e.to_string()),
        _ => CredentialServiceError::Internal(e.to_string()),
    }
}
