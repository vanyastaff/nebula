//! First-party credential authority and API gateway composition.
//!
//! This module is the trust bridge between Plane-A authentication and the
//! credential bounded context. API handlers submit only API-owned intent; this
//! adapter maps middleware-authenticated claims into credential actor claims,
//! and the credential controller asks the injected tenant authority exactly
//! once before deriving an owner partition or touching persistence.

use std::{collections::BTreeMap, fmt, num::NonZeroU64, sync::Arc};

use async_trait::async_trait;
use nebula_api::{
    error::ApiError,
    middleware::auth::{AuthenticatedPrincipal, AuthenticatedPrincipalKind},
    ports::credential_command::{
        CredentialCommandGateway, CredentialGatewayAcquisition, CredentialGatewayCommand,
        CredentialGatewayError, CredentialGatewayLifecycleState, CredentialGatewayRecord,
        CredentialGatewayRefreshRetry, CredentialGatewayResult, CredentialGatewayTestFailure,
        CredentialGatewayTestResult, CredentialGatewayValidationIssue,
        CredentialGatewayValidationReport,
    },
    ports::credential_schema::{CredentialValidationCode, CredentialValidationLocation},
    state::{MembershipStore, WorkspaceResolver},
};
use nebula_core::{
    CredentialId, CredentialKey, OrgId, Principal as CorePrincipal, ServiceAccountId,
    TenantContext, UserId, WorkflowId, WorkspaceGrant, WorkspaceId, effective_workspace_role,
};
use nebula_credential::{
    Acquisition, AuthorizationDecision, CredentialActor, CredentialAuthenticationBinding,
    CredentialAuthorizationError, CredentialCommand, CredentialCommandResult, CredentialController,
    CredentialControllerError, CredentialDisplay, CredentialDisplayPatch, CredentialOperation,
    CredentialServiceError, CredentialTenantAuthority, InteractionRequest, TestFailureCode,
    UserInput,
};
use nebula_storage_port::Scope;
use nebula_tenancy::{BindingScopeResolver, Principal as TenantPrincipal, ScopeResolver as _};

use nebula_api::domain::credential::dto::{AcquisitionInteraction, FormPostField};

/// First-party tenant authority for credential management commands.
///
/// Plane-A middleware has already authenticated the actor. This authority
/// independently reads the same membership source as HTTP RBAC, applies the
/// operation's credential permission, validates every identifier as a typed
/// Nebula ID, and requires the tenancy resolver to reproduce the exact scope.
/// An unwired or failed policy source returns unavailable. A valid snapshot
/// without organization membership, plus system/workflow actors, is denied.
pub(crate) struct ServerCredentialAuthority {
    resolver: BindingScopeResolver,
    membership_store: Option<Arc<dyn MembershipStore>>,
    workspace_resolver: Option<Arc<dyn WorkspaceResolver>>,
}

impl ServerCredentialAuthority {
    /// Bind tenant authorization to the same membership source used by HTTP
    /// RBAC. An absent source is retained only so unprovisioned composition
    /// can fail with `Unavailable`; it never grants access.
    pub(crate) fn new(
        membership_store: Option<Arc<dyn MembershipStore>>,
        workspace_resolver: Option<Arc<dyn WorkspaceResolver>>,
    ) -> Self {
        Self {
            resolver: BindingScopeResolver,
            membership_store,
            workspace_resolver,
        }
    }
}

impl fmt::Debug for ServerCredentialAuthority {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ServerCredentialAuthority")
            .field("membership_store_wired", &self.membership_store.is_some())
            .field(
                "workspace_resolver_wired",
                &self.workspace_resolver.is_some(),
            )
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl CredentialTenantAuthority for ServerCredentialAuthority {
    async fn decide(
        &self,
        actor: &CredentialActor,
        scope: &Scope,
        operation: CredentialOperation,
    ) -> Result<AuthorizationDecision, CredentialAuthorizationError> {
        let org_id =
            OrgId::parse(&scope.org_id).map_err(|_| CredentialAuthorizationError::InvalidScope)?;
        let workspace_id = WorkspaceId::parse(&scope.workspace_id)
            .map_err(|_| CredentialAuthorizationError::InvalidScope)?;

        let workspace_resolver = self
            .workspace_resolver
            .as_ref()
            .ok_or(CredentialAuthorizationError::Unavailable)?;
        match workspace_resolver.resolve_by_id(org_id, workspace_id).await {
            Ok(resolved) if resolved == workspace_id => {},
            Ok(_) | Err(ApiError::NotFound(_)) => return Ok(AuthorizationDecision::Deny),
            Err(_) => return Err(CredentialAuthorizationError::Unavailable),
        }

        let core_actor = match actor {
            CredentialActor::User(subject) => CorePrincipal::User(*subject),
            CredentialActor::ServiceAccount(subject) => CorePrincipal::ServiceAccount(*subject),
            CredentialActor::Workflow(_) => return Ok(AuthorizationDecision::Deny),
            _ => return Ok(AuthorizationDecision::Deny),
        };

        let membership_store = self
            .membership_store
            .as_ref()
            .ok_or(CredentialAuthorizationError::Unavailable)?;
        let membership = membership_store
            .get_tenant_membership(org_id, Some(workspace_id), &core_actor)
            .await
            .map_err(|_| {
                tracing::warn!(
                    ?operation,
                    stage = "tenant_membership",
                    "credential authority lookup failed"
                );
                CredentialAuthorizationError::Unavailable
            })?;
        if membership.org_role.is_none() {
            return Ok(AuthorizationDecision::Deny);
        }
        let workspace_role =
            effective_workspace_role(membership.org_role, membership.workspace_role)
                .map(|role| WorkspaceGrant::new(workspace_id, role));
        let tenant = TenantContext {
            org_id,
            workspace_id: Some(workspace_id),
            principal: core_actor.clone(),
            org_role: membership.org_role,
            workspace_role,
        };
        // The mapping is total in `nebula-credential`, the crate that owns the
        // operation enum: an unmapped operation is a compile error there rather
        // than a denial here that is indistinguishable from a real policy
        // denial.
        if tenant.require(operation.rbac_permission()).is_err() {
            return Ok(AuthorizationDecision::Deny);
        }

        let binding = TenantPrincipal::workspace(core_actor, org_id, workspace_id);
        let resolved = self
            .resolver
            .resolve(&binding)
            .map_err(|_| CredentialAuthorizationError::Denied)?;
        if resolved != *scope {
            tracing::warn!(?operation, "credential tenant binding mismatch");
            return Ok(AuthorizationDecision::Deny);
        }
        Ok(AuthorizationDecision::Allow)
    }
}

/// First-party adapter from the API-owned command port to the
/// credential-owned authority/controller.
pub(crate) struct ServerCredentialGateway {
    controller: Arc<CredentialController>,
}

impl ServerCredentialGateway {
    /// Bind a controller for the process lifetime.
    pub(crate) fn new(controller: Arc<CredentialController>) -> Self {
        Self { controller }
    }

    fn actor(
        principal: &AuthenticatedPrincipal,
    ) -> Result<CredentialActor, CredentialGatewayError> {
        match principal.kind() {
            AuthenticatedPrincipalKind::User => UserId::parse(principal.subject())
                .map(CredentialActor::user)
                .map_err(|_| CredentialGatewayError::Forbidden),
            AuthenticatedPrincipalKind::ServiceAccount => {
                ServiceAccountId::parse(principal.subject())
                    .map(CredentialActor::service_account)
                    .map_err(|_| CredentialGatewayError::Forbidden)
            },
            AuthenticatedPrincipalKind::Workflow => WorkflowId::parse(principal.subject())
                .map(CredentialActor::workflow)
                .map_err(|_| CredentialGatewayError::Forbidden),
            AuthenticatedPrincipalKind::System => Err(CredentialGatewayError::Forbidden),
            _ => Err(CredentialGatewayError::Forbidden),
        }
    }

    fn credential_id(value: &str) -> Result<CredentialId, CredentialGatewayError> {
        CredentialId::parse(value).map_err(|_| CredentialGatewayError::NotFound)
    }

    fn credential_key(value: &str) -> Result<CredentialKey, CredentialGatewayError> {
        CredentialKey::new(value).map_err(|_| CredentialGatewayError::ValidationFailed {
            report: CredentialGatewayValidationReport::single(
                CredentialValidationLocation::CredentialKey,
                CredentialValidationCode::InvalidKey,
            ),
        })
    }

    fn command(
        principal: &AuthenticatedPrincipal,
        command: CredentialGatewayCommand,
    ) -> Result<CredentialCommand, CredentialGatewayError> {
        let authentication_binding =
            CredentialAuthenticationBinding::parse(principal.authentication_binding())
                .map_err(|_| CredentialGatewayError::Internal)?;
        let command = match command {
            CredentialGatewayCommand::Create(request) => CredentialCommand::Create {
                credential_key: Self::credential_key(&request.credential_key)?,
                properties: request.data,
                display: CredentialDisplay {
                    display_name: Some(request.name),
                    description: request.description,
                    tags: request.tags.unwrap_or_default().into_iter().collect(),
                },
            },
            CredentialGatewayCommand::Get { credential_id } => CredentialCommand::Get {
                credential_id: Self::credential_id(&credential_id)?,
            },
            CredentialGatewayCommand::List => CredentialCommand::List,
            CredentialGatewayCommand::Update {
                credential_id,
                request,
            } => CredentialCommand::Update {
                credential_id: Self::credential_id(&credential_id)?,
                properties: request.data,
                expected_version: request.version,
                display: CredentialDisplayPatch {
                    display_name: request.name,
                    description: request.description,
                    tags: request
                        .tags
                        .map(|tags| tags.into_iter().collect::<BTreeMap<_, _>>()),
                },
            },
            CredentialGatewayCommand::Delete { credential_id } => CredentialCommand::Delete {
                credential_id: Self::credential_id(&credential_id)?,
            },
            CredentialGatewayCommand::Test { credential_id } => CredentialCommand::Test {
                credential_id: Self::credential_id(&credential_id)?,
            },
            CredentialGatewayCommand::Refresh { credential_id } => CredentialCommand::Refresh {
                credential_id: Self::credential_id(&credential_id)?,
            },
            CredentialGatewayCommand::Revoke { credential_id } => CredentialCommand::Revoke {
                credential_id: Self::credential_id(&credential_id)?,
            },
            CredentialGatewayCommand::Resolve(request) => CredentialCommand::Resolve {
                credential_key: Self::credential_key(&request.credential_key)?,
                properties: request.data,
                authentication_binding,
            },
            CredentialGatewayCommand::Reauthorize {
                credential_id,
                request,
            } => CredentialCommand::Reauthorize {
                credential_id: Self::credential_id(&credential_id)?,
                properties: request.data,
                authentication_binding,
            },
            CredentialGatewayCommand::ContinueResolve(request) => {
                let user_input: UserInput =
                    serde_json::from_value(request.user_input).map_err(|_| {
                        CredentialGatewayError::ValidationFailed {
                            report: CredentialGatewayValidationReport::single(
                                CredentialValidationLocation::UserInput,
                                CredentialValidationCode::UserInputInvalid,
                            ),
                        }
                    })?;
                CredentialCommand::ContinueResolve {
                    credential_key: Self::credential_key(&request.credential_key)?,
                    pending_token: request.pending_token,
                    user_input,
                    authentication_binding,
                }
            },
            CredentialGatewayCommand::Reconcile {
                credential_id,
                incident,
                decision,
                evidence,
            } => CredentialCommand::Reconcile {
                credential_id: Self::credential_id(&credential_id)?,
                incident,
                decision,
                evidence,
            },
            CredentialGatewayCommand::GetHosts { credential_id } => CredentialCommand::GetHosts {
                credential_id: Self::credential_id(&credential_id)?,
            },
            CredentialGatewayCommand::LimitHosts {
                credential_id,
                hosts,
                version,
            } => CredentialCommand::LimitHosts {
                credential_id: Self::credential_id(&credential_id)?,
                hosts,
                expected_version: version,
            },
            CredentialGatewayCommand::SetHosts {
                credential_id,
                hosts,
                version,
            } => CredentialCommand::SetHosts {
                credential_id: Self::credential_id(&credential_id)?,
                hosts,
                expected_version: version,
            },
            _ => return Err(CredentialGatewayError::Internal),
        };
        Ok(command)
    }

    fn result(
        result: CredentialCommandResult,
    ) -> Result<CredentialGatewayResult, CredentialGatewayError> {
        let result = match result {
            CredentialCommandResult::Head(head) => CredentialGatewayResult::Record(map_head(head)),
            CredentialCommandResult::Heads(heads) => {
                CredentialGatewayResult::Records(heads.into_iter().map(map_head).collect())
            },
            CredentialCommandResult::Deleted => CredentialGatewayResult::Deleted,
            CredentialCommandResult::Tested(result) => {
                CredentialGatewayResult::Tested(map_test_result(result))
            },
            CredentialCommandResult::Refreshed(report) => CredentialGatewayResult::Refreshed {
                record: map_head(report.head),
                refreshed: report.refreshed,
            },
            CredentialCommandResult::Revoked => CredentialGatewayResult::Revoked,
            CredentialCommandResult::Acquisition(acquisition) => {
                CredentialGatewayResult::Acquisition(map_acquisition(acquisition)?)
            },
            CredentialCommandResult::Reconciled(adjudication) => {
                CredentialGatewayResult::Reconciled {
                    decision: adjudication.decision,
                    changed: adjudication.changed,
                    evidence_digest: adjudication.evidence_digest,
                }
            },
            CredentialCommandResult::Hosts(hosts) => CredentialGatewayResult::Hosts {
                hosts: hosts.hosts,
                version: hosts.version,
            },
            _ => return Err(CredentialGatewayError::Internal),
        };
        Ok(result)
    }
}

impl fmt::Debug for ServerCredentialGateway {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ServerCredentialGateway")
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl CredentialCommandGateway for ServerCredentialGateway {
    async fn execute(
        &self,
        principal: &AuthenticatedPrincipal,
        scope: &Scope,
        command: CredentialGatewayCommand,
    ) -> Result<CredentialGatewayResult, CredentialGatewayError> {
        let actor = Self::actor(principal)?;
        let command = Self::command(principal, command)?;
        let result = self
            .controller
            .execute(&actor, scope, command)
            .await
            .map_err(map_controller_error)?;
        Self::result(result)
    }
}

fn map_head(head: nebula_credential::CredentialHead) -> CredentialGatewayRecord {
    CredentialGatewayRecord {
        id: head.id,
        credential_key: head.credential_key,
        version: head.version,
        created_at: head.created_at,
        updated_at: head.updated_at,
        expires_at: head.expires_at,
        lifecycle: match head.lifecycle {
            nebula_credential::CredentialLifecycleState::Ready => {
                CredentialGatewayLifecycleState::Ready
            },
            nebula_credential::CredentialLifecycleState::RefreshDeferred { retry_at } => {
                CredentialGatewayLifecycleState::RefreshDeferred { retry_at }
            },
            nebula_credential::CredentialLifecycleState::RefreshBlocked => {
                CredentialGatewayLifecycleState::RefreshBlocked
            },
            nebula_credential::CredentialLifecycleState::ReauthRequired => {
                CredentialGatewayLifecycleState::ReauthRequired
            },
            nebula_credential::CredentialLifecycleState::OperationInFlight { operation } => {
                CredentialGatewayLifecycleState::OperationInFlight {
                    operation: match operation {
                        nebula_credential::CredentialLifecycleOperation::Refresh => {
                            nebula_storage_port::CredentialOperationKind::Refresh
                        },
                        nebula_credential::CredentialLifecycleOperation::Revoke => {
                            nebula_storage_port::CredentialOperationKind::Revoke
                        },
                    },
                }
            },
            nebula_credential::CredentialLifecycleState::ReconciliationRequired {
                operation,
                incident,
            } => CredentialGatewayLifecycleState::ReconciliationRequired {
                incident,
                operation: operation.map_or(
                    nebula_storage_port::CredentialOperationKind::LegacyUnclassified,
                    |operation| match operation {
                        nebula_credential::CredentialLifecycleOperation::Refresh => {
                            nebula_storage_port::CredentialOperationKind::Refresh
                        },
                        nebula_credential::CredentialLifecycleOperation::Revoke => {
                            nebula_storage_port::CredentialOperationKind::Revoke
                        },
                    },
                ),
            },
        },
        display_name: head.display.display_name,
        description: head.display.description,
        tags: head.display.tags,
        account: head.account,
    }
}

fn map_test_result(result: nebula_credential::TestResult) -> CredentialGatewayTestResult {
    match result {
        nebula_credential::TestResult::Success { account } => {
            CredentialGatewayTestResult::Success { account }
        },
        nebula_credential::TestResult::Failed { code } => {
            CredentialGatewayTestResult::Failed(match code {
                TestFailureCode::AuthenticationRejected => {
                    CredentialGatewayTestFailure::AuthenticationRejected
                },
                TestFailureCode::PermissionDenied => CredentialGatewayTestFailure::PermissionDenied,
                TestFailureCode::AccountRestricted => {
                    CredentialGatewayTestFailure::AccountRestricted
                },
                TestFailureCode::InvalidConfiguration => {
                    CredentialGatewayTestFailure::InvalidConfiguration
                },
                TestFailureCode::Other => CredentialGatewayTestFailure::Other,
                _ => CredentialGatewayTestFailure::Other,
            })
        },
        _ => CredentialGatewayTestResult::Failed(CredentialGatewayTestFailure::Other),
    }
}

fn map_acquisition(
    acquisition: Acquisition,
) -> Result<CredentialGatewayAcquisition, CredentialGatewayError> {
    match acquisition {
        Acquisition::Complete { head } => Ok(CredentialGatewayAcquisition::Complete {
            credential_id: head.id,
        }),
        Acquisition::Pending { token, interaction } => Ok(CredentialGatewayAcquisition::Pending {
            pending_token: token,
            interaction: map_interaction(interaction)?,
        }),
        Acquisition::Retry { after } => Ok(CredentialGatewayAcquisition::Retry {
            retry_after_secs: after.as_secs(),
        }),
        _ => Err(CredentialGatewayError::Internal),
    }
}

fn map_interaction(
    interaction: InteractionRequest,
) -> Result<AcquisitionInteraction, CredentialGatewayError> {
    match interaction {
        InteractionRequest::Redirect { url } => Ok(AcquisitionInteraction::Redirect { url }),
        InteractionRequest::FormPost { url, fields } => Ok(AcquisitionInteraction::FormPost {
            url,
            fields: fields
                .into_iter()
                .map(|(name, value)| FormPostField { name, value })
                .collect(),
        }),
        InteractionRequest::DisplayInfo {
            title,
            message,
            data,
            expires_in,
        } => Ok(AcquisitionInteraction::DisplayInfo {
            title,
            message,
            data: serde_json::to_value(data).map_err(|_| CredentialGatewayError::Internal)?,
            expires_in,
        }),
        _ => Err(CredentialGatewayError::Internal),
    }
}

/// Map the controller's taxonomy onto the gateway's.
///
/// The adjudication arm delegates to `nebula-api`'s credential command port,
/// which owns the `From<RefreshClaimAdjudicationError>` impl: one copy of that
/// classification, shared with the API testkit, instead of two that had to stay
/// in step by hand.
fn map_controller_error(error: CredentialControllerError) -> CredentialGatewayError {
    match error {
        CredentialControllerError::Authorization(error) => match error {
            CredentialAuthorizationError::Denied | CredentialAuthorizationError::InvalidScope => {
                CredentialGatewayError::Forbidden
            },
            CredentialAuthorizationError::Unavailable => CredentialGatewayError::Unavailable,
            // Forced, not exhaustive: `CredentialAuthorizationError` is
            // `#[non_exhaustive]`, so a variant added in the credential crate
            // arrives here as `Internal` with no compile error anywhere. It
            // fails closed, and no backstop in this crate can do better — the
            // classification of a variant belongs to the crate that defines it.
            _ => CredentialGatewayError::Internal,
        },
        CredentialControllerError::Service(error) => map_service_error(error),
        CredentialControllerError::Adjudication(error) => error.into(),
        // Forced for the same reason as the wildcard above: nothing in this
        // crate can be made to fail on a new cross-crate variant.
        _ => CredentialGatewayError::Internal,
    }
}

fn map_refresh_not_applied(advice: nebula_credential::RetryAdvice) -> CredentialGatewayError {
    // A future retry mode remains fail-closed until the HTTP contract gives it
    // an explicit representation.
    let retry = if let nebula_credential::RetryAdvice::After(delay) = advice {
        NonZeroU64::new(delay.get().as_secs())
            .map_or(CredentialGatewayRefreshRetry::Never, |seconds| {
                CredentialGatewayRefreshRetry::After { seconds }
            })
    } else {
        CredentialGatewayRefreshRetry::Never
    };
    CredentialGatewayError::RefreshNotApplied { retry }
}

fn map_service_error(error: CredentialServiceError) -> CredentialGatewayError {
    match error {
        CredentialServiceError::NotFound { .. } => CredentialGatewayError::NotFound,
        CredentialServiceError::VersionConflict {
            expected, actual, ..
        } => CredentialGatewayError::VersionConflict { expected, actual },
        CredentialServiceError::IdAlreadyExists => CredentialGatewayError::IdAlreadyExists,
        CredentialServiceError::NameAlreadyExists => CredentialGatewayError::NameAlreadyExists,
        CredentialServiceError::VersionExhausted => CredentialGatewayError::VersionExhausted,
        CredentialServiceError::ValidationFailed { report } => {
            CredentialGatewayError::ValidationFailed {
                report: CredentialGatewayValidationReport::new(
                    CredentialGatewayValidationIssue::new(
                        CredentialValidationLocation::Data,
                        CredentialValidationCode::from_untrusted(report.primary().code()),
                    ),
                    report
                        .issues()
                        .skip(1)
                        .map(|issue| {
                            CredentialGatewayValidationIssue::new(
                                CredentialValidationLocation::Data,
                                CredentialValidationCode::from_untrusted(issue.code()),
                            )
                        })
                        .collect(),
                ),
            }
        },
        CredentialServiceError::StateEnvelopeRefused(_) => {
            CredentialGatewayError::StateEnvelopeRefused
        },
        CredentialServiceError::OperationBlocked { operation } => {
            CredentialGatewayError::OperationBlocked { operation }
        },
        CredentialServiceError::HostsWidened => CredentialGatewayError::HostsWidened,
        CredentialServiceError::TypeUnknown { key } => CredentialGatewayError::TypeUnknown { key },
        CredentialServiceError::CapabilityUnsupported { capability, key } => {
            CredentialGatewayError::CapabilityUnsupported { capability, key }
        },
        CredentialServiceError::PendingExpired => CredentialGatewayError::PendingExpired,
        CredentialServiceError::ReauthRequired { .. } => CredentialGatewayError::ReauthRequired,
        CredentialServiceError::RefreshNotApplied(context) => {
            map_refresh_not_applied(context.retry())
        },
        CredentialServiceError::RefreshUnconfirmed { retry_after } => {
            CredentialGatewayError::RefreshUnconfirmed {
                retry_after_secs: NonZeroU64::new(retry_after.as_secs()).unwrap_or(NonZeroU64::MIN),
            }
        },
        CredentialServiceError::TransientProvider(_)
        | CredentialServiceError::Provider(_)
        | CredentialServiceError::PersistenceUnavailable => CredentialGatewayError::Unavailable,
        CredentialServiceError::OutcomeUnknown => CredentialGatewayError::OutcomeUnknown,
        CredentialServiceError::AcquisitionFinalizationRequired => {
            CredentialGatewayError::AcquisitionReconciliationRequired
        },
        CredentialServiceError::RefreshPostProviderPersistence
        | CredentialServiceError::RefreshRetryGateFinalization
        | CredentialServiceError::ReauthDecisionFinalization
        | CredentialServiceError::RefreshReconciliationRequired => {
            CredentialGatewayError::RefreshReconciliationRequired
        },
        CredentialServiceError::RevokePostProviderPersistence => {
            CredentialGatewayError::RevokeReconciliationRequired
        },
        CredentialServiceError::Store
        | CredentialServiceError::SessionRequired { .. }
        | CredentialServiceError::Internal(_)
        | CredentialServiceError::Cancelled
        | CredentialServiceError::ScopeViolation { .. } => CredentialGatewayError::Internal,
        _ => CredentialGatewayError::Internal,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use nebula_api::{
        domain::credential::dto::CreateCredentialRequest,
        domain::org::InMemoryMembershipStore,
        error::ApiError,
        state::{
            AddMemberOutcome, OrgMember, RemoveMemberOutcome, TenantMembershipSnapshot,
            WorkspaceMember,
        },
    };
    use nebula_core::{OrgRole, WorkspaceRole};
    use nebula_credential::CredentialService;
    use nebula_storage::credential::EnvKeyProvider;
    use nebula_storage_port::{
        CredentialOwner, CredentialSelector,
        store::{
            CredentialOperationDecision, CredentialOperationKind, RefreshAdjudication,
            RefreshClaimAdjudicationError, RefreshClaimAdjudicator, RefreshOutcomeDecision,
        },
    };
    use sha2::{Digest, Sha256};

    use super::*;

    const TEST_KEY_B64: &str = "QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI=";

    /// The first-party credential type the reconciliation fixture creates.
    const API_KEY_TYPE: &str = "api_key";

    /// The `api_key` credential's only property. Not a secret: a fixture value
    /// that never leaves the in-memory store.
    const TEST_API_KEY_VALUE: &str = "runtime-reconciliation-api-key";

    #[test]
    fn production_gateway_distinguishes_unknown_refresh_and_revoke_outcomes() {
        assert_eq!(
            map_service_error(CredentialServiceError::OutcomeUnknown),
            CredentialGatewayError::OutcomeUnknown
        );
        for error in [
            CredentialServiceError::RefreshPostProviderPersistence,
            CredentialServiceError::RefreshRetryGateFinalization,
            CredentialServiceError::ReauthDecisionFinalization,
            CredentialServiceError::RefreshReconciliationRequired,
        ] {
            assert_eq!(
                map_service_error(error),
                CredentialGatewayError::RefreshReconciliationRequired,
            );
        }
        assert_eq!(
            map_service_error(CredentialServiceError::RevokePostProviderPersistence),
            CredentialGatewayError::RevokeReconciliationRequired,
        );
        assert_eq!(
            map_service_error(CredentialServiceError::NameAlreadyExists),
            CredentialGatewayError::NameAlreadyExists
        );
        assert_eq!(
            map_service_error(CredentialServiceError::VersionExhausted),
            CredentialGatewayError::VersionExhausted
        );
    }

    #[test]
    fn production_controller_preserves_acquisition_finalization_requirement() {
        assert_eq!(
            map_controller_error(CredentialControllerError::Service(
                CredentialServiceError::AcquisitionFinalizationRequired,
            )),
            CredentialGatewayError::AcquisitionReconciliationRequired,
        );
    }

    #[test]
    fn production_controller_preserves_state_envelope_refusal() {
        assert_eq!(
            map_controller_error(CredentialControllerError::Service(
                CredentialServiceError::StateEnvelopeRefused(
                    nebula_credential::StateEnvelopeError::UnknownSchemaVersion {
                        stored_version: 2,
                        supported_version: 1,
                    },
                ),
            )),
            CredentialGatewayError::StateEnvelopeRefused,
        );
    }

    #[test]
    fn production_gateway_preserves_refresh_retry_advice() {
        let delay = nebula_credential::RetryDelay::new(std::time::Duration::from_secs(17))
            .expect("non-zero test retry delay");

        assert_eq!(
            map_refresh_not_applied(nebula_credential::RetryAdvice::Never),
            CredentialGatewayError::RefreshNotApplied {
                retry: CredentialGatewayRefreshRetry::Never,
            }
        );
        assert_eq!(
            map_refresh_not_applied(nebula_credential::RetryAdvice::After(delay)),
            CredentialGatewayError::RefreshNotApplied {
                retry: CredentialGatewayRefreshRetry::After {
                    seconds: NonZeroU64::new(17).expect("test delay is non-zero"),
                },
            }
        );
    }

    #[test]
    fn production_gateway_tells_when_an_unconfirmed_refresh_is_repeated() {
        let error = CredentialServiceError::RefreshUnconfirmed {
            retry_after: nebula_credential::RetryDelay::from_seconds(60)
                .expect("a minute is a valid delay"),
        };
        assert_eq!(
            map_controller_error(CredentialControllerError::Service(error)),
            CredentialGatewayError::RefreshUnconfirmed {
                retry_after_secs: NonZeroU64::new(60).expect("test delay is non-zero"),
            }
        );
    }

    #[derive(Debug)]
    struct CountingAuthority {
        calls: Arc<AtomicUsize>,
        decision: AuthorizationDecision,
    }

    #[derive(Debug, Default)]
    struct RecordingDenyAuthority {
        operations: Mutex<Vec<CredentialOperation>>,
    }

    #[async_trait]
    impl CredentialTenantAuthority for RecordingDenyAuthority {
        async fn decide(
            &self,
            _actor: &CredentialActor,
            _scope: &Scope,
            operation: CredentialOperation,
        ) -> Result<AuthorizationDecision, CredentialAuthorizationError> {
            self.operations
                .lock()
                .expect("test operation lock")
                .push(operation);
            Ok(AuthorizationDecision::Deny)
        }
    }

    #[derive(Debug)]
    struct RecordingMembershipStore {
        snapshot: TenantMembershipSnapshot,
        fail_snapshot: bool,
        snapshot_calls: AtomicUsize,
        point_calls: AtomicUsize,
        principal: Mutex<Option<CorePrincipal>>,
    }

    #[derive(Debug)]
    struct ExactWorkspaceResolver {
        org_id: OrgId,
        workspace_id: WorkspaceId,
        calls: AtomicUsize,
    }

    impl ExactWorkspaceResolver {
        fn new(org_id: OrgId, workspace_id: WorkspaceId) -> Arc<Self> {
            Arc::new(Self {
                org_id,
                workspace_id,
                calls: AtomicUsize::new(0),
            })
        }
    }

    fn workspace_resolver(
        org_id: OrgId,
        workspace_id: WorkspaceId,
    ) -> Option<Arc<dyn WorkspaceResolver>> {
        Some(ExactWorkspaceResolver::new(org_id, workspace_id))
    }

    #[async_trait]
    impl WorkspaceResolver for ExactWorkspaceResolver {
        async fn resolve_by_slug(
            &self,
            _org_id: OrgId,
            _slug: &str,
        ) -> Result<WorkspaceId, ApiError> {
            Err(ApiError::NotFound("workspace not found".to_owned()))
        }

        async fn resolve_by_id(
            &self,
            org_id: OrgId,
            workspace_id: WorkspaceId,
        ) -> Result<WorkspaceId, ApiError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if org_id == self.org_id && workspace_id == self.workspace_id {
                Ok(workspace_id)
            } else {
                Err(ApiError::NotFound("workspace not found".to_owned()))
            }
        }
    }

    impl RecordingMembershipStore {
        fn new(org_role: Option<OrgRole>, workspace_role: Option<WorkspaceRole>) -> Self {
            Self {
                snapshot: TenantMembershipSnapshot {
                    org_role,
                    workspace_role,
                },
                fail_snapshot: false,
                snapshot_calls: AtomicUsize::new(0),
                point_calls: AtomicUsize::new(0),
                principal: Mutex::new(None),
            }
        }

        fn failing() -> Self {
            Self {
                fail_snapshot: true,
                ..Self::new(
                    Some(OrgRole::OrgMember),
                    Some(WorkspaceRole::WorkspaceEditor),
                )
            }
        }
    }

    #[async_trait]
    impl MembershipStore for RecordingMembershipStore {
        async fn get_tenant_membership(
            &self,
            _org_id: OrgId,
            _workspace_id: Option<WorkspaceId>,
            principal: &CorePrincipal,
        ) -> Result<TenantMembershipSnapshot, ApiError> {
            self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
            *self.principal.lock().expect("test principal lock") = Some(principal.clone());
            if self.fail_snapshot {
                Err(ApiError::ServiceUnavailable(
                    "test membership unavailable".to_owned(),
                ))
            } else {
                Ok(self.snapshot)
            }
        }

        async fn get_org_role(
            &self,
            _org_id: OrgId,
            _principal: &CorePrincipal,
        ) -> Result<Option<OrgRole>, ApiError> {
            self.point_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.snapshot.org_role)
        }

        async fn list_members(&self, _org_id: OrgId) -> Result<Vec<OrgMember>, ApiError> {
            Ok(Vec::new())
        }

        async fn list_workspace_members(
            &self,
            _org_id: OrgId,
            _workspace_id: WorkspaceId,
        ) -> Result<Vec<WorkspaceMember>, ApiError> {
            Ok(Vec::new())
        }

        async fn upsert_workspace_member(
            &self,
            _org_id: OrgId,
            _workspace_id: WorkspaceId,
            _principal: &CorePrincipal,
            _role: WorkspaceRole,
        ) -> Result<(), ApiError> {
            Ok(())
        }

        async fn remove_workspace_member(
            &self,
            _org_id: OrgId,
            _workspace_id: WorkspaceId,
            _principal: &CorePrincipal,
        ) -> Result<bool, ApiError> {
            Ok(false)
        }

        async fn add_member_guarded(
            &self,
            _org_id: OrgId,
            _principal: &CorePrincipal,
            _role: OrgRole,
        ) -> Result<AddMemberOutcome, ApiError> {
            Ok(AddMemberOutcome::Added)
        }

        async fn remove_member_guarded(
            &self,
            _org_id: OrgId,
            _principal: &CorePrincipal,
        ) -> Result<RemoveMemberOutcome, ApiError> {
            Ok(RemoveMemberOutcome::NotFound)
        }

        async fn list_orgs_for_principal(
            &self,
            _principal: &CorePrincipal,
        ) -> Result<Vec<(OrgId, OrgRole)>, ApiError> {
            Ok(Vec::new())
        }
    }

    #[async_trait]
    impl CredentialTenantAuthority for CountingAuthority {
        async fn decide(
            &self,
            _actor: &CredentialActor,
            _scope: &Scope,
            _operation: CredentialOperation,
        ) -> Result<AuthorizationDecision, CredentialAuthorizationError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.decision)
        }
    }

    async fn service() -> Arc<CredentialService> {
        let key =
            Arc::new(EnvKeyProvider::from_base64(TEST_KEY_B64).expect("valid fixed test key"));
        crate::credential_composition::compose_memory_service(key)
            .await
            .expect("test credential service composes")
    }

    fn actor() -> CredentialActor {
        CredentialActor::user(UserId::new())
    }

    /// Controller with the reconciliation seam stubbed out.
    ///
    /// These tests exercise the authority and gateway mappings, not
    /// adjudication, so no claim store is wired. The stand-in refuses, which is
    /// the only honest default: accepting would clear a fail-closed poison
    /// state on the strength of a test double.
    fn test_controller(
        service: Arc<CredentialService>,
        authority: Arc<dyn CredentialTenantAuthority>,
    ) -> Arc<CredentialController> {
        Arc::new(CredentialController::new(
            service,
            authority,
            Arc::new(RefusingAdjudicator),
            None,
        ))
    }

    /// Records what the controller asked it to adjudicate and reports a change.
    #[derive(Debug, Default)]
    struct RecordingAdjudicator {
        calls: Mutex<Vec<(CredentialSelector, CredentialOperationDecision, String)>>,
    }

    #[async_trait]
    impl RefreshClaimAdjudicator for RecordingAdjudicator {
        async fn adjudicate(
            &self,
            selector: &CredentialSelector,
            _incident: nebula_storage_port::CredentialIncidentRef,
            decision: CredentialOperationDecision,
            evidence: &str,
        ) -> Result<RefreshAdjudication, RefreshClaimAdjudicationError> {
            self.calls.lock().expect("test adjudication lock").push((
                selector.clone(),
                decision,
                evidence.to_owned(),
            ));
            Ok(RefreshAdjudication::new(
                decision,
                true,
                // The digest the production adapters would have recorded for
                // this evidence, so the gateway-forwarding assertion pins a
                // real identity rather than a placeholder.
                Sha256::digest(evidence.as_bytes()).into(),
            ))
        }
    }

    /// Refuses every adjudication with `NotPoisoned`.
    #[derive(Debug)]
    struct RefusingAdjudicator;

    #[async_trait]
    impl RefreshClaimAdjudicator for RefusingAdjudicator {
        async fn adjudicate(
            &self,
            _selector: &CredentialSelector,
            _incident: nebula_storage_port::CredentialIncidentRef,
            _decision: CredentialOperationDecision,
            _evidence: &str,
        ) -> Result<RefreshAdjudication, RefreshClaimAdjudicationError> {
            Err(RefreshClaimAdjudicationError::NotPoisoned)
        }
    }

    /// Fails its adjudication with one exact port error, once.
    ///
    /// One-shot rather than reusable because `RefreshClaimAdjudicationError`
    /// carries no `Clone`, and a caller that wants a second failure builds a
    /// second fixture. That matches how the production seam is exercised: one
    /// reconcile, one adjudicator answer.
    #[derive(Debug)]
    struct OneShotFailingAdjudicator {
        failure: Mutex<Option<RefreshClaimAdjudicationError>>,
    }

    impl OneShotFailingAdjudicator {
        fn new(failure: RefreshClaimAdjudicationError) -> Self {
            Self {
                failure: Mutex::new(Some(failure)),
            }
        }
    }

    #[async_trait]
    impl RefreshClaimAdjudicator for OneShotFailingAdjudicator {
        async fn adjudicate(
            &self,
            _selector: &CredentialSelector,
            _incident: nebula_storage_port::CredentialIncidentRef,
            _decision: CredentialOperationDecision,
            _evidence: &str,
        ) -> Result<RefreshAdjudication, RefreshClaimAdjudicationError> {
            Err(self
                .failure
                .lock()
                .expect("test adjudication lock")
                .take()
                .expect("the adjudicator fails once per fixture"))
        }
    }

    #[tokio::test]
    async fn production_gateway_translates_and_returns_a_reconciliation() {
        // Covers three wildcard-free paths at once: the command translation arm
        // (without it the reconcile is swallowed as `Internal`), the result arm
        // (without it a *successful* reconciliation becomes `Internal`), and the
        // controller's adjudicator dispatch.
        let recorded = Arc::new(RecordingAdjudicator::default());
        let authority: Arc<dyn CredentialTenantAuthority> = Arc::new(CountingAuthority {
            calls: Arc::new(AtomicUsize::new(0)),
            decision: AuthorizationDecision::Allow,
        });
        let gateway = ServerCredentialGateway::new(Arc::new(CredentialController::new(
            service().await,
            authority,
            recorded.clone(),
            None,
        )));
        let principal = AuthenticatedPrincipal::for_test_user(UserId::new().to_string());
        let scope = Scope::new(WorkspaceId::new().to_string(), OrgId::new().to_string());

        // Create through the same gateway so the selector presented to the
        // adjudicator is backed by the production owner partition.
        let created = gateway
            .execute(
                &principal,
                &scope,
                CredentialGatewayCommand::Create(CreateCredentialRequest {
                    credential_key: API_KEY_TYPE.to_owned(),
                    name: "runtime reconciliation fixture".to_owned(),
                    description: None,
                    data: serde_json::json!({ "api_key": TEST_API_KEY_VALUE }),
                    tags: None,
                }),
            )
            .await
            .expect("the first-party api_key type must be creatable");
        let CredentialGatewayResult::Record(record) = created else {
            panic!("create must answer with the created record, got {created:?}");
        };
        let credential_id =
            CredentialId::parse(&record.id).expect("the gateway returns a parseable credential id");

        let result = gateway
            .execute(
                &principal,
                &scope,
                CredentialGatewayCommand::Reconcile {
                    credential_id: credential_id.to_string(),
                    incident: nebula_storage_port::CredentialIncidentRef::from_uuid(
                        uuid::Uuid::nil(),
                    ),
                    decision: CredentialOperationDecision::Refresh(
                        RefreshOutcomeDecision::ProviderApplied,
                    ),
                    evidence: "provider support ticket 4417".to_owned(),
                },
            )
            .await
            .expect("reconcile reaches the adjudicator");

        let expected_digest: [u8; 32] = Sha256::digest(b"provider support ticket 4417").into();
        assert!(
            matches!(
                result,
                CredentialGatewayResult::Reconciled {
                    decision: CredentialOperationDecision::Refresh(RefreshOutcomeDecision::ProviderApplied),
                    changed: true,
                    evidence_digest,
                } if evidence_digest == expected_digest
            ),
            "expected a successful reconciliation forwarding the recorded digest, got {result:?}"
        );
        assert_eq!(
            recorded
                .calls
                .lock()
                .expect("test adjudication lock")
                .as_slice(),
            &[(
                CredentialSelector::new(CredentialOwner::from_scope(&scope), credential_id),
                CredentialOperationDecision::Refresh(RefreshOutcomeDecision::ProviderApplied),
                "provider support ticket 4417".to_owned(),
            )]
        );
    }

    /// A failing adjudicator reaches the gateway as its own error, not as
    /// `Internal`.
    ///
    /// The mapping has two halves and this drives both. The controller's `?` on
    /// the adjudication must surface the port error as
    /// `CredentialControllerError::Adjudication`, and `map_controller_error`
    /// must reach its `Adjudication` arm with it rather than the wildcard that
    /// answers `Internal`. Only the second half is trivially true, because it is
    /// the `From` impl; the hop before it is real logic, and a wildcard that
    /// collapsed "nothing to reconcile" into "internal failure" would satisfy
    /// any test asserting only "not a success". Driving the failure through the
    /// production adapter is what puts that hop inside the assertion.
    #[tokio::test]
    async fn production_gateway_keeps_each_adjudication_failure_distinct() {
        let principal = AuthenticatedPrincipal::for_test_user(UserId::new().to_string());
        let scope = Scope::new(WorkspaceId::new().to_string(), OrgId::new().to_string());

        for (port_error, expected) in [
            (
                RefreshClaimAdjudicationError::NotPoisoned,
                CredentialGatewayError::ReconciliationNotRequired,
            ),
            (
                RefreshClaimAdjudicationError::EvidenceConflict {
                    recorded_digest: [0x5eu8; 32],
                    recorded_decision: CredentialOperationDecision::Refresh(
                        RefreshOutcomeDecision::ProviderApplied,
                    ),
                },
                CredentialGatewayError::ReconciliationConflict {
                    recorded_digest: [0x5eu8; 32],
                    recorded_decision: CredentialOperationDecision::Refresh(
                        RefreshOutcomeDecision::ProviderApplied,
                    ),
                },
            ),
            (
                RefreshClaimAdjudicationError::InvalidEvidence,
                CredentialGatewayError::ReconciliationEvidenceInvalid,
            ),
            (
                RefreshClaimAdjudicationError::Storage,
                CredentialGatewayError::Unavailable,
            ),
            (
                RefreshClaimAdjudicationError::AcknowledgementUnknown,
                CredentialGatewayError::OutcomeUnknown,
            ),
            (
                RefreshClaimAdjudicationError::OperationMismatch {
                    recorded_operation: CredentialOperationKind::Revoke,
                },
                CredentialGatewayError::OperationBlocked {
                    operation: CredentialOperationKind::Revoke,
                },
            ),
        ] {
            let rendered = format!("{port_error:?}");
            let gateway = ServerCredentialGateway::new(Arc::new(CredentialController::new(
                service().await,
                Arc::new(CountingAuthority {
                    calls: Arc::new(AtomicUsize::new(0)),
                    decision: AuthorizationDecision::Allow,
                }),
                Arc::new(OneShotFailingAdjudicator::new(port_error)),
                None,
            )));

            // The credential must exist under the very scope it is reconciled
            // in: the controller's reconcile arm resolves it through the
            // owner-scoped physical read before the adjudicator is reached, so an
            // id that names no aggregate is refused as `NotFound` and never gets
            // this far. Creating it through the same gateway keeps the fixture honest
            // — nothing here writes a credential the production path could not
            // have written.
            let created = gateway
                .execute(
                    &principal,
                    &scope,
                    CredentialGatewayCommand::Create(CreateCredentialRequest {
                        credential_key: API_KEY_TYPE.to_owned(),
                        name: format!("failing adjudication fixture {rendered}"),
                        description: None,
                        data: serde_json::json!({ "api_key": TEST_API_KEY_VALUE }),
                        tags: None,
                    }),
                )
                .await
                .expect("the first-party api_key type must be creatable");
            let CredentialGatewayResult::Record(record) = created else {
                panic!("create must answer with the created record, got {created:?}");
            };
            let credential_id = CredentialId::parse(&record.id)
                .expect("the gateway returns a parseable credential id");

            let gateway_error = gateway
                .execute(
                    &principal,
                    &scope,
                    CredentialGatewayCommand::Reconcile {
                        credential_id: credential_id.to_string(),
                        incident: nebula_storage_port::CredentialIncidentRef::from_uuid(
                            uuid::Uuid::nil(),
                        ),
                        decision: CredentialOperationDecision::Refresh(
                            RefreshOutcomeDecision::ProviderApplied,
                        ),
                        evidence: "provider support ticket 4417".to_owned(),
                    },
                )
                .await
                .expect_err("a failing adjudicator must not answer with a result");

            assert_eq!(
                gateway_error, expected,
                "wrong gateway error for {rendered}"
            );
        }
    }

    #[tokio::test]
    async fn controller_obtains_exactly_one_decision_for_an_allowed_command() {
        let calls = Arc::new(AtomicUsize::new(0));
        let authority: Arc<dyn CredentialTenantAuthority> = Arc::new(CountingAuthority {
            calls: Arc::clone(&calls),
            decision: AuthorizationDecision::Allow,
        });
        let controller = test_controller(service().await, authority);

        let result = controller
            .execute(
                &actor(),
                &Scope::new("workspace", "org"),
                CredentialCommand::List,
            )
            .await
            .expect("allowed list executes");

        assert!(matches!(result, CredentialCommandResult::Heads(rows) if rows.is_empty()));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn production_gateway_propagates_authenticated_list_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let authority: Arc<dyn CredentialTenantAuthority> = Arc::new(CountingAuthority {
            calls: Arc::clone(&calls),
            decision: AuthorizationDecision::Allow,
        });
        let gateway = ServerCredentialGateway::new(test_controller(service().await, authority));
        let subject = UserId::new();
        let principal = AuthenticatedPrincipal::for_test_user(subject.to_string());

        let result = gateway
            .execute(
                &principal,
                &Scope::new(WorkspaceId::new().to_string(), OrgId::new().to_string()),
                CredentialGatewayCommand::List,
            )
            .await
            .expect("gateway list executes");

        assert!(matches!(result, CredentialGatewayResult::Records(rows) if rows.is_empty()));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn production_gateway_preserves_actor_and_opaque_interactive_binding() {
        let subject = UserId::new();
        let principal = AuthenticatedPrincipal::for_test_user(subject.to_string());
        let expected_binding =
            CredentialAuthenticationBinding::parse(principal.authentication_binding())
                .expect("middleware test principal emits a valid binding");

        let actor = ServerCredentialGateway::actor(&principal).expect("user actor maps");
        assert_eq!(actor, CredentialActor::User(subject));

        let resolve = ServerCredentialGateway::command(
            &principal,
            CredentialGatewayCommand::Resolve(
                nebula_api::domain::credential::dto::ResolveCredentialRequest {
                    credential_key: "oauth2".to_owned(),
                    data: serde_json::json!({}),
                },
            ),
        )
        .expect("resolve maps");
        assert!(matches!(
            resolve,
            CredentialCommand::Resolve {
                authentication_binding,
                ..
            } if authentication_binding == expected_binding
        ));

        let continue_resolve = ServerCredentialGateway::command(
            &principal,
            CredentialGatewayCommand::ContinueResolve(
                nebula_api::domain::credential::dto::ContinueResolveRequest {
                    credential_key: "oauth2".to_owned(),
                    pending_token: "opaque-token".to_owned(),
                    user_input: serde_json::json!("Poll"),
                },
            ),
        )
        .expect("continue maps");
        assert!(matches!(
            continue_resolve,
            CredentialCommand::ContinueResolve {
                authentication_binding,
                ..
            } if authentication_binding == expected_binding
        ));
        assert_ne!(principal.authentication_binding(), principal.subject());
        let credential_id = CredentialId::new();
        let reauthorize = ServerCredentialGateway::command(
            &principal,
            CredentialGatewayCommand::Reauthorize {
                credential_id: credential_id.to_string(),
                request: nebula_api::domain::credential::dto::ReauthorizeCredentialRequest {
                    data: serde_json::json!({"secret":"replacement"}),
                },
            },
        )
        .expect("reauthorize maps");
        assert!(
            matches!(reauthorize, CredentialCommand::Reauthorize { credential_id: actual, authentication_binding, properties }
            if actual == credential_id && authentication_binding == expected_binding && properties == serde_json::json!({"secret":"replacement"}))
        );
    }

    #[test]
    fn production_gateway_rejects_malformed_command_ids_at_adapter_boundary() {
        let principal = AuthenticatedPrincipal::for_test_user(UserId::new().to_string());

        for command in [
            CredentialGatewayCommand::Get {
                credential_id: "not-a-credential-id".to_owned(),
            },
            CredentialGatewayCommand::Refresh {
                credential_id: "not-a-credential-id".to_owned(),
            },
            CredentialGatewayCommand::Revoke {
                credential_id: "not-a-credential-id".to_owned(),
            },
        ] {
            assert_eq!(
                ServerCredentialGateway::command(&principal, command)
                    .expect_err("malformed credential id must not reach the controller"),
                CredentialGatewayError::NotFound
            );
        }
    }

    #[test]
    fn production_gateway_rejects_malformed_credential_key_at_adapter_boundary() {
        let principal = AuthenticatedPrincipal::for_test_user(UserId::new().to_string());
        let error = ServerCredentialGateway::command(
            &principal,
            CredentialGatewayCommand::Resolve(
                nebula_api::domain::credential::dto::ResolveCredentialRequest {
                    credential_key: "Not Normalized".to_owned(),
                    data: serde_json::json!({}),
                },
            ),
        )
        .expect_err("malformed credential key must not reach the controller");

        let CredentialGatewayError::ValidationFailed { report } = error else {
            panic!("malformed credential key must be a validation failure");
        };
        let issue = report
            .issues()
            .next()
            .expect("validation report is structurally non-empty");
        assert_eq!(issue.path(), "/credential_key");
        assert_eq!(issue.code(), "invalid_key");
    }

    #[tokio::test]
    async fn denied_command_stops_before_service_dispatch() {
        let calls = Arc::new(AtomicUsize::new(0));
        let authority: Arc<dyn CredentialTenantAuthority> = Arc::new(CountingAuthority {
            calls: Arc::clone(&calls),
            decision: AuthorizationDecision::Deny,
        });
        let controller = test_controller(service().await, authority);

        let error = controller
            .execute(
                &actor(),
                &Scope::new("workspace", "org"),
                CredentialCommand::Get {
                    credential_id: CredentialId::new(),
                },
            )
            .await
            .expect_err("denied command never reaches the not-found service path");

        assert!(matches!(
            error,
            CredentialControllerError::Authorization(CredentialAuthorizationError::Denied)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn every_command_gets_one_exact_decision_before_any_effect() {
        let binding = CredentialAuthenticationBinding::parse("A".repeat(43))
            .expect("fixed test authentication binding");
        let credential_id = CredentialId::new();
        let commands = vec![
            CredentialCommand::Create {
                credential_key: CredentialKey::new("api_key").expect("valid test credential key"),
                properties: serde_json::json!({ "api_key": "secret" }),
                display: CredentialDisplay::default(),
            },
            CredentialCommand::Get { credential_id },
            CredentialCommand::List,
            CredentialCommand::Update {
                credential_id,
                properties: None,
                expected_version: None,
                display: CredentialDisplayPatch::default(),
            },
            CredentialCommand::Delete { credential_id },
            CredentialCommand::Test { credential_id },
            CredentialCommand::Refresh { credential_id },
            CredentialCommand::Revoke { credential_id },
            CredentialCommand::Resolve {
                credential_key: CredentialKey::new("oauth2").expect("valid test credential key"),
                properties: serde_json::json!({}),
                authentication_binding: binding.clone(),
            },
            CredentialCommand::ContinueResolve {
                credential_key: CredentialKey::new("oauth2").expect("valid test credential key"),
                pending_token: "opaque".to_owned(),
                user_input: UserInput::Poll,
                authentication_binding: binding.clone(),
            },
            CredentialCommand::Reauthorize {
                credential_id,
                properties: serde_json::json!({}),
                authentication_binding: binding,
            },
            CredentialCommand::Reconcile {
                credential_id,
                incident: nebula_storage_port::CredentialIncidentRef::from_uuid(uuid::Uuid::nil()),
                decision: CredentialOperationDecision::Refresh(
                    RefreshOutcomeDecision::ProviderApplied,
                ),
                evidence: "provider support ticket 4417".to_owned(),
            },
        ];
        let expected = [
            CredentialOperation::Create,
            CredentialOperation::Get,
            CredentialOperation::List,
            CredentialOperation::Update,
            CredentialOperation::Delete,
            CredentialOperation::Test,
            CredentialOperation::Refresh,
            CredentialOperation::Revoke,
            CredentialOperation::Resolve,
            CredentialOperation::ContinueResolve,
            CredentialOperation::Reauthorize,
            CredentialOperation::Reconcile,
        ];
        let credential_service = service().await;
        let authority = Arc::new(RecordingDenyAuthority::default());
        let controller = test_controller(Arc::clone(&credential_service), authority.clone());
        let scope = Scope::new("workspace", "org");
        for command in commands {
            let error = controller
                .execute(&actor(), &scope, command)
                .await
                .expect_err("denying authority stops every command");
            assert!(matches!(
                error,
                CredentialControllerError::Authorization(CredentialAuthorizationError::Denied)
            ));
        }
        assert_eq!(
            authority
                .operations
                .lock()
                .expect("test operation lock")
                .as_slice(),
            expected
        );

        let allow_calls = Arc::new(AtomicUsize::new(0));
        let allow: Arc<dyn CredentialTenantAuthority> = Arc::new(CountingAuthority {
            calls: Arc::clone(&allow_calls),
            decision: AuthorizationDecision::Allow,
        });
        let verifier = test_controller(credential_service, allow);
        let result = verifier
            .execute(&actor(), &scope, CredentialCommand::List)
            .await
            .expect("allowed verification list");
        assert!(matches!(result, CredentialCommandResult::Heads(rows) if rows.is_empty()));
        assert_eq!(allow_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn first_party_authority_validates_typed_binding_and_denies_workflows() {
        let org_id = OrgId::new();
        let workspace_id = WorkspaceId::new();
        let user_id = UserId::new();
        let membership: Arc<dyn MembershipStore> = Arc::new(InMemoryMembershipStore::seeded(
            org_id,
            CorePrincipal::User(user_id),
            OrgRole::OrgOwner,
        ));
        let authority = ServerCredentialAuthority::new(
            Some(membership),
            workspace_resolver(org_id, workspace_id),
        );
        let scope = Scope::new(workspace_id.to_string(), org_id.to_string());
        let user = CredentialActor::user(user_id);
        assert_eq!(
            authority
                .decide(&user, &scope, CredentialOperation::Get)
                .await
                .expect("typed binding decision"),
            AuthorizationDecision::Allow
        );

        let workflow = CredentialActor::workflow(WorkflowId::new());
        assert_eq!(
            authority
                .decide(&workflow, &scope, CredentialOperation::Get)
                .await
                .expect("workflow decision"),
            AuthorizationDecision::Deny
        );
    }

    #[tokio::test]
    async fn first_party_authority_fails_closed_without_membership_state() {
        let org_id = OrgId::new();
        let workspace_id = WorkspaceId::new();
        let authority =
            ServerCredentialAuthority::new(None, workspace_resolver(org_id, workspace_id));
        let scope = Scope::new(workspace_id.to_string(), org_id.to_string());
        let user = CredentialActor::user(UserId::new());

        assert_eq!(
            authority
                .decide(&user, &scope, CredentialOperation::Get)
                .await
                .expect_err("missing membership authority must not grant access"),
            CredentialAuthorizationError::Unavailable
        );
    }

    #[tokio::test]
    async fn first_party_authority_denies_non_members() {
        let org_id = OrgId::new();
        let workspace_id = WorkspaceId::new();
        let owner_id = UserId::new();
        let membership: Arc<dyn MembershipStore> = Arc::new(InMemoryMembershipStore::seeded(
            org_id,
            CorePrincipal::User(owner_id),
            OrgRole::OrgOwner,
        ));
        let authority = ServerCredentialAuthority::new(
            Some(membership),
            workspace_resolver(org_id, workspace_id),
        );
        let outsider = CredentialActor::user(UserId::new());

        assert_eq!(
            authority
                .decide(
                    &outsider,
                    &Scope::new(workspace_id.to_string(), org_id.to_string()),
                    CredentialOperation::Get,
                )
                .await
                .expect("membership denial is a decision"),
            AuthorizationDecision::Deny
        );
    }

    #[tokio::test]
    async fn first_party_authority_denies_phantom_workspace_before_membership_read() {
        let org_id = OrgId::new();
        let real_workspace = WorkspaceId::new();
        let phantom_workspace = WorkspaceId::new();
        let membership = Arc::new(RecordingMembershipStore::new(Some(OrgRole::OrgOwner), None));
        let workspace = ExactWorkspaceResolver::new(org_id, real_workspace);
        let authority =
            ServerCredentialAuthority::new(Some(membership.clone()), Some(workspace.clone()));
        let user = CredentialActor::user(UserId::new());

        assert_eq!(
            authority
                .decide(
                    &user,
                    &Scope::new(phantom_workspace.to_string(), org_id.to_string()),
                    CredentialOperation::Create,
                )
                .await
                .expect("unknown workspace is a denial"),
            AuthorizationDecision::Deny
        );
        assert_eq!(workspace.calls.load(Ordering::SeqCst), 1);
        assert_eq!(membership.snapshot_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn first_party_authority_enforces_role_operation_matrix_from_one_snapshot() {
        let org_id = OrgId::new();
        let workspace_id = WorkspaceId::new();
        let scope = Scope::new(workspace_id.to_string(), org_id.to_string());
        let user = CredentialActor::user(UserId::new());
        let operations = [
            CredentialOperation::Create,
            CredentialOperation::Get,
            CredentialOperation::List,
            CredentialOperation::Update,
            CredentialOperation::Delete,
            CredentialOperation::Test,
            CredentialOperation::Refresh,
            CredentialOperation::Revoke,
            CredentialOperation::Resolve,
            CredentialOperation::ContinueResolve,
            CredentialOperation::Reauthorize,
            CredentialOperation::Reconcile,
        ];

        let viewer = Arc::new(RecordingMembershipStore::new(
            Some(OrgRole::OrgMember),
            Some(WorkspaceRole::WorkspaceViewer),
        ));
        let viewer_authority = ServerCredentialAuthority::new(
            Some(viewer.clone()),
            workspace_resolver(org_id, workspace_id),
        );
        for operation in operations {
            let expected = if matches!(
                operation,
                CredentialOperation::Get | CredentialOperation::List
            ) {
                AuthorizationDecision::Allow
            } else {
                AuthorizationDecision::Deny
            };
            assert_eq!(
                viewer_authority
                    .decide(&user, &scope, operation)
                    .await
                    .expect("viewer decision"),
                expected,
                "unexpected viewer decision for {operation:?}"
            );
        }
        assert_eq!(
            viewer.snapshot_calls.load(Ordering::SeqCst),
            operations.len()
        );
        assert_eq!(viewer.point_calls.load(Ordering::SeqCst), 0);

        let editor = Arc::new(RecordingMembershipStore::new(
            Some(OrgRole::OrgMember),
            Some(WorkspaceRole::WorkspaceEditor),
        ));
        let editor_authority = ServerCredentialAuthority::new(
            Some(editor.clone()),
            workspace_resolver(org_id, workspace_id),
        );
        // The tier is pinned exactly rather than left as "an editor is
        // denied": a `Deny` here is also what an org-only requirement, a tier
        // above admin, or a wrong permission would produce, so the loop below
        // cannot tell a dropped step from a raised one.
        assert_eq!(
            CredentialOperation::Reconcile
                .rbac_permission()
                .required_workspace_role(),
            Some(WorkspaceRole::WorkspaceAdmin),
            "reconcile must require exactly the workspace-admin tier"
        );
        for operation in operations {
            // `Reconcile` is the one operation a write role cannot perform: it
            // clears a fail-closed poison state and answers for a provider side
            // effect the platform could not observe, so it requires the
            // workspace-admin tier — asserted exactly above. A `CredentialWrite`
            // guard here would hand the privileged seam to every writer.
            let expected = if matches!(operation, CredentialOperation::Reconcile) {
                AuthorizationDecision::Deny
            } else {
                AuthorizationDecision::Allow
            };
            assert_eq!(
                editor_authority
                    .decide(&user, &scope, operation)
                    .await
                    .expect("editor decision"),
                expected,
                "unexpected editor decision for {operation:?}"
            );
        }
        assert_eq!(
            editor.snapshot_calls.load(Ordering::SeqCst),
            operations.len()
        );
        assert_eq!(editor.point_calls.load(Ordering::SeqCst), 0);

        let admin = Arc::new(RecordingMembershipStore::new(
            Some(OrgRole::OrgMember),
            Some(WorkspaceRole::WorkspaceAdmin),
        ));
        let admin_authority = ServerCredentialAuthority::new(
            Some(admin.clone()),
            workspace_resolver(org_id, workspace_id),
        );
        for operation in operations {
            assert_eq!(
                admin_authority
                    .decide(&user, &scope, operation)
                    .await
                    .expect("admin decision"),
                AuthorizationDecision::Allow,
                "admin must be allowed for {operation:?}"
            );
        }
        assert_eq!(
            admin.snapshot_calls.load(Ordering::SeqCst),
            operations.len()
        );
        assert_eq!(admin.point_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn first_party_authority_distinguishes_denial_unavailability_and_invalid_claims() {
        let org_id = OrgId::new();
        let workspace_id = WorkspaceId::new();
        let scope = Scope::new(workspace_id.to_string(), org_id.to_string());
        let user = CredentialActor::user(UserId::new());

        let non_member = Arc::new(RecordingMembershipStore::new(
            None,
            Some(WorkspaceRole::WorkspaceEditor),
        ));
        let authority = ServerCredentialAuthority::new(
            Some(non_member.clone()),
            workspace_resolver(org_id, workspace_id),
        );
        assert_eq!(
            authority
                .decide(&user, &scope, CredentialOperation::Get)
                .await
                .expect("valid no-membership snapshot is a denial"),
            AuthorizationDecision::Deny
        );
        assert_eq!(non_member.snapshot_calls.load(Ordering::SeqCst), 1);

        let failing = Arc::new(RecordingMembershipStore::failing());
        let authority = ServerCredentialAuthority::new(
            Some(failing.clone()),
            workspace_resolver(org_id, workspace_id),
        );
        assert_eq!(
            authority
                .decide(&user, &scope, CredentialOperation::Get)
                .await
                .expect_err("membership read failure is unavailable"),
            CredentialAuthorizationError::Unavailable
        );
        assert_eq!(failing.snapshot_calls.load(Ordering::SeqCst), 1);

        let unread = Arc::new(RecordingMembershipStore::new(
            Some(OrgRole::OrgMember),
            Some(WorkspaceRole::WorkspaceEditor),
        ));
        let authority = ServerCredentialAuthority::new(
            Some(unread.clone()),
            workspace_resolver(org_id, workspace_id),
        );
        let malformed_principal = AuthenticatedPrincipal::for_test_user("not-a-typed-user");
        assert_eq!(
            ServerCredentialGateway::actor(&malformed_principal)
                .expect_err("malformed actor is rejected at the adapter boundary"),
            CredentialGatewayError::Forbidden
        );
        assert_eq!(unread.snapshot_calls.load(Ordering::SeqCst), 0);

        assert_eq!(
            authority
                .decide(
                    &user,
                    &Scope::new("invalid-workspace", org_id.to_string()),
                    CredentialOperation::Get,
                )
                .await
                .expect_err("malformed scope is rejected"),
            CredentialAuthorizationError::InvalidScope
        );
        assert_eq!(unread.snapshot_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn first_party_authority_uses_typed_service_account_membership() {
        let service_account_id = ServiceAccountId::new();
        let store = Arc::new(RecordingMembershipStore::new(
            Some(OrgRole::OrgMember),
            Some(WorkspaceRole::WorkspaceViewer),
        ));
        let org_id = OrgId::new();
        let workspace_id = WorkspaceId::new();
        let authority = ServerCredentialAuthority::new(
            Some(store.clone()),
            workspace_resolver(org_id, workspace_id),
        );
        let actor = CredentialActor::service_account(service_account_id);
        let scope = Scope::new(workspace_id.to_string(), org_id.to_string());

        assert_eq!(
            authority
                .decide(&actor, &scope, CredentialOperation::Get)
                .await
                .expect("service-account decision"),
            AuthorizationDecision::Allow
        );
        assert_eq!(store.snapshot_calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.point_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            store
                .principal
                .lock()
                .expect("test principal lock")
                .as_ref(),
            Some(&CorePrincipal::ServiceAccount(service_account_id))
        );
    }
}
