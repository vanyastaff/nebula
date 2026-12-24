//! Acquisition surface of [`CredentialService`] — the `resolve` /
//! `continue_resolve` interactive-acquisition flow.
//!
//! Split out of `facade.rs` (behaviour-preserving code motion — no logic
//! change) so the CRUD facade stays focused. Kept in the `service` module
//! so it reads the same `pub(crate)` [`CredentialService`] internals
//! (`ensure_local_source`, `owner_context`, `persist_resolved`).

use std::time::Duration;

use serde_json::Value;

use super::acquisition_intent::AcquisitionIntent;
use super::head::CredentialHead;
use super::ops::{AcquisitionCompletionEvidence, ResolvedState, StoredState};
use crate::contract::registry::RegisteredCredential;
use crate::resolve::UserInput;
use crate::{
    AccountName, AllowedHosts, CredentialContext, CredentialDisplay, CredentialId,
    CredentialMaterialTransition, CredentialReplacement, LAST_VALIDATED_AT_METADATA_KEY,
    PendingToken, StoredCredentialHead, TestResult,
};
use nebula_storage_port::{CredentialPersistenceError, CredentialReplacementFence};

use super::error::CredentialServiceError;
use super::facade::{Acquisition, CredentialService};
use crate::TenantScope;
use crate::state_envelope::Extras;

/// How long a finished login waits for the name of its account.
const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(5);

/// Ask the provider whose account a login ended in, if the type has a check.
///
/// The login is complete by now, and the name is only for people. So the
/// question gets little time, and no answer to it fails the login.
async fn ask_account(
    registered: &RegisteredCredential,
    resolved: &ResolvedState,
    ctx: &CredentialContext,
) -> Option<AccountName> {
    let test = registered.test().ok()?;
    let data = resolved.data.payload(&Extras::default());
    let state = StoredState {
        data: &data,
        kind: &resolved.state_kind,
        version: resolved.state_version,
    };
    match tokio::time::timeout(ACCOUNT_TIMEOUT, test(state, ctx)).await {
        Ok(Ok(TestResult::Success { account })) => account,
        Ok(Ok(TestResult::Failed { .. }) | Err(_)) | Err(_) => {
            tracing::warn!(
                credential.key = %registered.definition.base().key(),
                "the provider did not say whose account the credential is"
            );
            None
        },
    }
}

impl CredentialService {
    /// Acquire a credential of `credential_key` from `props`, persisting
    /// it on synchronous completion or surfacing an interaction token for
    /// interactive flows.
    ///
    /// Validation is the canonical credential pipeline (the `$expr`
    /// refusal point, credential secrecy). A `Complete` resolution is persisted
    /// through the same path as [`create`](Self::create) and returned as
    /// [`Acquisition::Complete`]; a `Pending` kickoff returns
    /// [`Acquisition::Pending`] with the opaque token + UI instruction.
    ///
    /// # Errors
    ///
    /// - [`CredentialServiceError::TypeUnknown`] — key not registered.
    /// - [`CredentialServiceError::ValidationFailed`] — schema / typed-deserialize / resolve.
    /// - [`CredentialServiceError::SessionRequired`] — the resolution
    ///   went `Pending` (interactive kickoff) but `scope` carries no
    ///   session, so the issued token could never be redeemed.
    /// - [`CredentialServiceError::AcquisitionFinalizationRequired`] — resolution completed but
    ///   the following durable create definitely failed. The erased type does
    ///   not prove an initial completion was local, so replay is conservatively refused.
    /// - [`CredentialServiceError::OutcomeUnknown`] — the durable create acknowledgement was lost.
    pub(crate) async fn resolve(
        &self,
        scope: &TenantScope,
        credential_key: &str,
        props: Value,
    ) -> Result<Acquisition, CredentialServiceError> {
        let registered = self.registered(credential_key)?;
        let intent = AcquisitionIntent::create_for_key(credential_key);
        let ctx = self.owner_context(scope);
        let outcome = registered
            .acquire(props, &ctx, &self.pending, intent.clone())
            .await?;
        self.finish_acquire(scope, registered, &ctx, outcome, &intent, None)
            .await
    }

    /// Begin authorization again for one existing owner-bound aggregate.
    #[tracing::instrument(name = "credential.reauthorize", skip_all, fields(credential.id = %credential_id))]
    pub(crate) async fn reauthorize(
        &self,
        scope: &TenantScope,
        credential_id: CredentialId,
        props: Value,
    ) -> Result<Acquisition, CredentialServiceError> {
        let existing = self.load_owned_head(scope, credential_id).await?;
        self.ensure_operation_open(&scope.selector(credential_id))
            .await?;
        let key = existing.credential_key();
        let registered = self.registered(key)?;
        // Material that needs no user is replaced with an update.
        registered.interactive()?;
        let hosts = self.hosts(scope, &credential_id.to_string()).await?.hosts;
        let intent = AcquisitionIntent::ReauthorizeExisting {
            credential_id: credential_id.to_string(),
            observed_version: existing.version().get() as u64,
            observed_material_epoch: existing.material_epoch().get() as u64,
            credential_key: key.to_owned(),
        };
        let ctx = self.owner_context(scope);
        let outcome = registered
            .acquire(props, &ctx, &self.pending, intent.clone())
            .await?;
        self.finish_acquire(scope, registered, &ctx, outcome, &intent, hosts)
            .await
    }

    /// Continue an acquisition according to its authenticated durable intent.
    /// Reauthorization validates the original aggregate fence before provider work.
    ///
    /// # Errors
    ///
    /// - [`CredentialServiceError::TypeUnknown`] — key not registered.
    /// - [`CredentialServiceError::SessionRequired`] — `scope` carries no
    ///   session; the pending-store binding makes a continuation
    ///   structurally impossible without one.
    /// - [`CredentialServiceError::CapabilityUnsupported`] — type is not `Interactive`.
    /// - [`CredentialServiceError::ValidationFailed`] — continuation failed.
    /// - [`CredentialServiceError::AcquisitionFinalizationRequired`] — provider continuation
    ///   completed but the following durable create/replacement definitely failed.
    /// - [`CredentialServiceError::OutcomeUnknown`] — durable finalization acknowledgement was lost.
    pub(crate) async fn continue_resolve(
        &self,
        scope: &TenantScope,
        credential_key: &str,
        pending_token: &str,
        user_input: UserInput,
    ) -> Result<Acquisition, CredentialServiceError> {
        let registered = self.registered(credential_key)?;
        // A continuation is structurally dead without a Plane-A
        // authentication binding: the
        // engine's `execute_continue` requires `ctx.session_id()` and the
        // `PendingStateStore` binds the pending on
        // `(kind, owner, session, token)`. Surface that explicitly here
        // rather than letting it collapse into a misleading
        // `ValidationFailed` deep inside the executor.
        if scope.authentication_binding().is_none() {
            return Err(CredentialServiceError::SessionRequired {
                capability: "continue",
            });
        }
        let token = PendingToken::parse(pending_token).ok_or_else(|| {
            CredentialServiceError::validation("/pending_token", "credential.pending_token_invalid")
        })?;
        let interactive = registered.interactive()?;
        let ctx = self.owner_context(scope);
        let started = (interactive.started)(&token, &ctx, &self.pending).await?;
        let intent = started.intent;
        let hosts = match self
            .validate_acquisition_intent(scope, credential_key, &intent)
            .await?
        {
            Some(existing) => {
                let id = existing.credential_id().to_string();
                self.hosts(scope, &id).await?.hosts
            },
            None => None,
        };
        let mut outcome = (interactive.resume)(
            &token,
            &user_input,
            &ctx,
            &self.pending,
            intent.expectation(),
        )
        .await?;
        if let super::ops::AcquireOutcome::Complete(resolved) = &mut outcome {
            resolved.properties = started.properties;
        }
        self.finish_acquire(scope, registered, &ctx, outcome, &intent, hosts)
            .await
    }

    /// Map an [`AcquireOutcome`](super::ops::AcquireOutcome) into the public [`Acquisition`]:
    /// `Complete` is persisted (shared create path); `Pending`/`Retry`
    /// surface the token + interaction without persisting.
    ///
    /// `hosts` is the list of the credential that logs in again. It is read
    /// before the provider is asked, so that a login is not lost to a list that
    /// cannot be read. The fence of the intent refuses the write if the list
    /// has changed since.
    async fn finish_acquire(
        &self,
        scope: &TenantScope,
        registered: &RegisteredCredential,
        ctx: &CredentialContext,
        outcome: super::ops::AcquireOutcome,
        intent: &AcquisitionIntent,
        hosts: Option<AllowedHosts>,
    ) -> Result<Acquisition, CredentialServiceError> {
        let credential_key = registered.definition.base().key().as_str();
        match outcome {
            super::ops::AcquireOutcome::Complete(mut resolved) => {
                if resolved.account.is_none() {
                    resolved.account = ask_account(registered, &resolved, ctx).await;
                }
                let evidence = resolved.completion_evidence;
                if matches!(intent, AcquisitionIntent::ReauthorizeExisting { .. }) {
                    let head = self
                        .replace_reauthorized(scope, credential_key, intent, resolved, hosts)
                        .await
                        .map_err(|error| map_acquisition_finalization_error(evidence, error))?;
                    return Ok(Acquisition::Complete { head });
                }
                let id = CredentialId::new();
                // Acquisition carries no caller-supplied display metadata
                // (the interactive/resolve flow names nothing); a later
                // `update` can attach it.
                let head = self
                    .persist_resolved(
                        scope,
                        credential_key,
                        id,
                        resolved,
                        CredentialDisplay::default(),
                    )
                    .await
                    .map_err(|error| {
                        map_acquisition_finalization_error(
                            evidence,
                            Self::map_store_err_for(&id.to_string(), error),
                        )
                    })?;
                self.observer.on_resolve(&id);
                tracing::info!(
                    credential.key = credential_key,
                    credential.id = %id,
                    "credential acquired"
                );
                Ok(Acquisition::Complete { head })
            },
            super::ops::AcquireOutcome::Pending { token, interaction } => {
                // The interaction can only be completed through
                // `continue_resolve`, which the engine binds on
                // `(kind, owner, session, token)`. Without a session on
                // the scope the issued token is unusable, so refuse the
                // kickoff explicitly instead of handing back a token that
                // can never be redeemed.
                if scope.authentication_binding().is_none() {
                    return Err(CredentialServiceError::SessionRequired {
                        capability: "resolve",
                    });
                }
                Ok(Acquisition::Pending {
                    token: token.as_str().to_owned(),
                    interaction,
                })
            },
            super::ops::AcquireOutcome::Retry { after } => Ok(Acquisition::Retry { after }),
        }
    }

    async fn validate_acquisition_intent(
        &self,
        scope: &TenantScope,
        key: &str,
        intent: &AcquisitionIntent,
    ) -> Result<Option<StoredCredentialHead>, CredentialServiceError> {
        match intent {
            AcquisitionIntent::Create { credential_key } if credential_key == key => Ok(None),
            AcquisitionIntent::ReauthorizeExisting { credential_id, .. } => {
                let credential_id = CredentialId::parse(credential_id).map_err(|_| {
                    CredentialServiceError::NotFound {
                        id: credential_id.clone(),
                    }
                })?;
                let existing = self.load_owned_head(scope, credential_id).await?;
                self.ensure_operation_open(&scope.selector(credential_id))
                    .await?;
                validate_reauthorization_fence(key, intent, &existing)?;
                Ok(Some(existing))
            },
            _ => Err(CredentialServiceError::validation(
                "/pending_token",
                "credential.acquisition_intent_mismatch",
            )),
        }
    }

    async fn replace_reauthorized(
        &self,
        scope: &TenantScope,
        key: &str,
        intent: &AcquisitionIntent,
        resolved: ResolvedState,
        hosts: Option<AllowedHosts>,
    ) -> Result<CredentialHead, CredentialServiceError> {
        let existing = self
            .validate_acquisition_intent(scope, key, intent)
            .await?
            .ok_or_else(|| {
                CredentialServiceError::validation(
                    "/pending_token",
                    "credential.acquisition_intent_mismatch",
                )
            })?;
        let id = existing.credential_id();
        let display = Self::display_from_metadata(existing.metadata());
        let mut metadata = existing.metadata().clone();
        let now = chrono::Utc::now();
        metadata.insert(
            LAST_VALIDATED_AT_METADATA_KEY.to_owned(),
            Value::String(now.to_rfc3339()),
        );
        Self::set_account(&mut metadata, resolved.account.as_ref());
        let extras = Extras {
            hosts,
            properties: resolved.properties,
        };
        let replacement = CredentialReplacement::new(
            existing.version(),
            display.display_name.clone(),
            false,
            metadata,
            CredentialMaterialTransition::advance(crate::MaterialUpdate::Replace(
                crate::CredentialMaterial::new(
                    resolved.data.payload(&extras).into(),
                    resolved.state_kind,
                    resolved.state_version,
                    resolved.expires_at,
                ),
            )),
        )
        .with_fence(CredentialReplacementFence::new(
            existing.material_epoch(),
            key.to_owned(),
        ));
        let commit = self
            .store
            .replace(&scope.selector(id), replacement)
            .await
            .map_err(|error| Self::map_store_err_for(&id.to_string(), error))?;
        let credential_key = key.parse().map_err(|_| {
            CredentialServiceError::validation("/credential_key", "credential.key_invalid")
        })?;
        self.observer
            .on_material_replaced(scope, &id, &credential_key);
        tracing::info!(credential.id = %id, "credential reauthorized");
        Ok(CredentialHead {
            id: id.to_string(),
            credential_key: key.to_owned(),
            version: commit.version().get() as u64,
            created_at: commit.created_at(),
            updated_at: commit.updated_at(),
            expires_at: resolved.expires_at,
            last_validated_at: Some(now),
            lifecycle: crate::CredentialLifecycleState::Ready,
            reauth_required: false,
            display,
            account: resolved.account,
        })
    }

    async fn load_owned_head(
        &self,
        scope: &TenantScope,
        credential_id: CredentialId,
    ) -> Result<StoredCredentialHead, CredentialServiceError> {
        self.store
            .get_head(&scope.selector(credential_id))
            .await
            .map_err(|error| match error {
                CredentialPersistenceError::NotFound => CredentialServiceError::NotFound {
                    id: credential_id.to_string(),
                },
                error => Self::map_store_err_for(&credential_id.to_string(), error),
            })
    }
}

pub(super) fn map_acquisition_finalization_error(
    evidence: AcquisitionCompletionEvidence,
    error: CredentialServiceError,
) -> CredentialServiceError {
    if matches!(error, CredentialServiceError::OutcomeUnknown) {
        return CredentialServiceError::OutcomeUnknown;
    }
    tracing::warn!(
        acquisition.completion_evidence = evidence.as_str(),
        "credential acquisition completed but durable finalization failed"
    );
    CredentialServiceError::AcquisitionFinalizationRequired
}

fn validate_reauthorization_fence(
    key: &str,
    intent: &AcquisitionIntent,
    existing: &StoredCredentialHead,
) -> Result<(), CredentialServiceError> {
    let AcquisitionIntent::ReauthorizeExisting {
        credential_id,
        observed_version,
        observed_material_epoch,
        credential_key,
    } = intent
    else {
        return Err(CredentialServiceError::validation(
            "/pending_token",
            "credential.acquisition_intent_mismatch",
        ));
    };
    if credential_key != key
        || credential_id != &existing.credential_id().to_string()
        || existing.credential_key() != key
        || *observed_version != existing.version().get() as u64
        || *observed_material_epoch != existing.material_epoch().get() as u64
    {
        tracing::warn!("credential reauthorization rejected stale aggregate fence");
        return Err(CredentialServiceError::VersionConflict {
            id: existing.credential_id().to_string(),
            expected: *observed_version,
            actual: existing.version().get() as u64,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CredentialError, CredentialRegistry, SecretString, SecretToken, StaticResolveResult,
        TestFailureCode,
    };
    use nebula_storage_port::{CredentialMaterialEpoch, CredentialVersion};

    /// What its provider says about a token stands in the token.
    struct Asked;

    #[nebula_credential::credential(key = "asked", name = "Asked")]
    impl Asked {
        type Config = Value;
        type Scheme = SecretToken;
        type State = SecretToken;

        fn project(state: &SecretToken) -> SecretToken {
            state.clone()
        }

        async fn resolve(
            properties: &Value,
            _ctx: &CredentialContext,
        ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
            let token = properties["token"].as_str().unwrap_or_default();
            Ok(StaticResolveResult::Complete(SecretToken::new(
                SecretString::new(token),
            )))
        }

        async fn test(
            scheme: &SecretToken,
            _ctx: &CredentialContext,
        ) -> Result<TestResult, CredentialError> {
            match scheme.token().expose_secret() {
                "silent" => std::future::pending().await,
                "broken" => Err(CredentialError::AcquisitionTransportUnavailable),
                "refused" => Ok(TestResult::Failed {
                    code: TestFailureCode::AuthenticationRejected,
                }),
                account => Ok(TestResult::Success {
                    account: AccountName::new(account),
                }),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_that_names_no_account_does_not_hold_the_login() {
        let mut registry = CredentialRegistry::new();
        registry.register(&Asked).expect("the fixture is admitted");
        let registered = registry.get("asked").expect("it is registered");
        let ctx = CredentialContext::for_owner("owner");
        let started = tokio::time::Instant::now();
        for (token, expected) in [
            ("octocat", Some("octocat")),
            ("refused", None),
            ("broken", None),
            ("silent", None),
        ] {
            let resolved = registered
                .resolve(serde_json::json!({ "token": token }), &ctx)
                .await
                .expect("the login itself is complete");
            let account = ask_account(registered, &resolved, &ctx).await;
            assert_eq!(account.map(String::from).as_deref(), expected, "{token}");
        }
        assert_eq!(started.elapsed(), ACCOUNT_TIMEOUT);
    }

    fn row(id: CredentialId, key: &str, version: u64, epoch: u64) -> StoredCredentialHead {
        let now = chrono::Utc::now();
        StoredCredentialHead::new(
            id,
            Some("Original display".to_owned()),
            key.to_owned(),
            "token".to_owned(),
            1,
            CredentialVersion::try_from(version).expect("version"),
            CredentialMaterialEpoch::try_from(epoch).expect("epoch"),
            now,
            now,
            None,
            true,
            serde_json::Map::new(),
        )
        .expect("head fixture")
    }

    #[test]
    fn reauthorization_fence_rejects_each_stale_or_substituted_axis() {
        let id = CredentialId::new();
        let intent = AcquisitionIntent::ReauthorizeExisting {
            credential_id: id.to_string(),
            observed_version: 4,
            observed_material_epoch: 2,
            credential_key: "oauth2".to_owned(),
        };
        assert!(
            validate_reauthorization_fence("oauth2", &intent, &row(id, "oauth2", 4, 2)).is_ok()
        );
        for stored in [
            row(id, "oauth2", 5, 2),
            row(id, "oauth2", 4, 3),
            row(id, "different", 4, 2),
            row(CredentialId::new(), "oauth2", 4, 2),
        ] {
            assert!(matches!(
                validate_reauthorization_fence("oauth2", &intent, &stored),
                Err(CredentialServiceError::VersionConflict { .. })
            ));
        }
        assert!(matches!(
            validate_reauthorization_fence("different", &intent, &row(id, "oauth2", 4, 2)),
            Err(CredentialServiceError::VersionConflict { .. })
        ));
        assert!(matches!(
            validate_reauthorization_fence(
                "oauth2",
                &AcquisitionIntent::create_for_key("oauth2"),
                &row(id, "oauth2", 4, 2)
            ),
            Err(CredentialServiceError::ValidationFailed { .. })
        ));
    }

    #[test]
    fn consumed_interactive_reauthorization_failure_requires_reconciliation() {
        let mapped = map_acquisition_finalization_error(
            AcquisitionCompletionEvidence::InteractiveContinuationComplete,
            CredentialServiceError::VersionConflict {
                id: "cred-1".to_owned(),
                expected: 1,
                actual: 2,
            },
        );
        assert!(matches!(
            mapped,
            CredentialServiceError::AcquisitionFinalizationRequired
        ));
    }

    #[test]
    fn initial_acquisition_without_local_proof_is_retry_unsafe() {
        let mapped = map_acquisition_finalization_error(
            AcquisitionCompletionEvidence::ProviderBoundaryUnproven,
            CredentialServiceError::PersistenceUnavailable,
        );
        assert!(matches!(
            mapped,
            CredentialServiceError::AcquisitionFinalizationRequired
        ));
    }

    #[test]
    fn acquisition_lost_acknowledgement_remains_outcome_unknown() {
        for evidence in [
            AcquisitionCompletionEvidence::ProviderBoundaryUnproven,
            AcquisitionCompletionEvidence::InteractiveContinuationComplete,
        ] {
            assert!(matches!(
                map_acquisition_finalization_error(
                    evidence,
                    CredentialServiceError::OutcomeUnknown
                ),
                CredentialServiceError::OutcomeUnknown
            ));
        }
    }
}
