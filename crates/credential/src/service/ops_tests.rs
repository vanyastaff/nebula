use std::{
    assert_matches,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nebula_schema::{HasSchema, Property, Schema, Transformer, field_key};
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::*;
use crate::{
    AnyCredential, Component, CredentialError, CredentialRegistry, DisplayData,
    DynPendingStateStore, InteractionRequest, Metadata, NoPendingState, PendingStoreError,
    ResolveResult, SecretString, SecretToken, StaticResolveResult, UserInput,
    error::{ProviderErrorContext, ProviderErrorKind, SecretFreeMessage},
    state_envelope::Extras,
};

/// `credential` as the only type of a registry, which is how a service runs it.
fn registered(credential: &dyn AnyCredential) -> CredentialRegistry {
    let mut registry = CredentialRegistry::new();
    registry
        .register(credential)
        .expect("the fixture is admitted");
    registry
}

fn only(registry: &CredentialRegistry) -> &RegisteredCredential {
    let key = registry.iter_keys().next().expect("one type is registered");
    registry.get(key).expect("a listed key is registered")
}

type PendingFuture<'a, T> = OperationFuture<'a, Result<T, PendingStoreError>>;

struct UnusedPendingStore;

impl DynPendingStateStore for UnusedPendingStore {
    fn put_serialized<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: Zeroizing<Vec<u8>>,
        _: Duration,
    ) -> PendingFuture<'a, PendingToken> {
        panic!("static credential resolution must not write pending state");
    }

    fn get_serialized<'a>(&'a self, _: &'a PendingToken) -> PendingFuture<'a, Zeroizing<Vec<u8>>> {
        panic!("static credential resolution must not read pending state");
    }

    fn get_bound_serialized<'a>(
        &'a self,
        _: &'a str,
        _: &'a PendingToken,
        _: &'a str,
        _: &'a str,
    ) -> PendingFuture<'a, Zeroizing<Vec<u8>>> {
        panic!("static credential resolution must not read pending state");
    }

    fn consume_serialized<'a>(
        &'a self,
        _: &'a str,
        _: &'a PendingToken,
        _: &'a str,
        _: &'a str,
    ) -> PendingFuture<'a, Zeroizing<Vec<u8>>> {
        panic!("static credential resolution must not consume pending state");
    }

    fn delete<'a>(&'a self, _: &'a PendingToken) -> PendingFuture<'a, ()> {
        panic!("static credential resolution must not delete pending state");
    }
}

fn unused_pending_store() -> ErasedPendingStore {
    ErasedPendingStore::new(Arc::new(UnusedPendingStore))
}

#[derive(Debug, Deserialize)]
struct NormalizedProperties {
    token: SecretString,
}

impl HasSchema for NormalizedProperties {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        Schema::builder()
            .property(
                Property::secret(field_key!("token"))
                    .required()
                    .read_alias("old_token")?
                    .with_transformer(Transformer::Replace {
                        from: "a".into(),
                        to: "aa".into(),
                    }),
            )
            .build()
    }
}

struct NormalizedCredential;

#[nebula_credential::credential(key = "normalized_test")]
impl NormalizedCredential {
    type Config = NormalizedProperties;
    type Scheme = SecretToken;
    type State = SecretToken;

    fn metadata() -> Metadata {
        Metadata::new(
            crate::metadata_name!("Normalized"),
            "Normalized credential fixture",
        )
    }

    fn project(state: &Self::State) -> Self::Scheme {
        state.clone()
    }

    async fn resolve(
        properties: &NormalizedProperties,
        _: &CredentialContext,
    ) -> Result<StaticResolveResult<Self::State>, CredentialError> {
        Ok(StaticResolveResult::Complete(SecretToken::new(
            properties.token.clone(),
        )))
    }
}

struct HangingCredential;

#[nebula_credential::credential(key = "hanging_provider_test")]
impl HangingCredential {
    type Config = NormalizedProperties;
    type Scheme = SecretToken;
    type State = SecretToken;
    type Pending = NoPendingState;

    fn metadata() -> Metadata {
        Metadata::new(
            crate::metadata_name!("Hanging provider"),
            "Provider timeout classification fixture",
        )
    }

    fn project(state: &Self::State) -> Self::Scheme {
        state.clone()
    }

    async fn resolve(
        _: &Self::Config,
        _: &CredentialContext,
    ) -> Result<StaticResolveResult<Self::State>, CredentialError> {
        std::future::pending().await
    }

    async fn begin(
        _: &Self::Config,
        _: &CredentialContext,
    ) -> Result<ResolveResult<Self::State, Self::Pending>, CredentialError> {
        std::future::pending().await
    }

    async fn continue_resolve(
        _: &Self::Pending,
        _: &UserInput,
        _: &CredentialContext,
    ) -> Result<ResolveResult<Self::State, Self::Pending>, CredentialError> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn registered_ops_pass_the_once_normalized_secret_to_the_provider() {
    let registry = registered(&NormalizedCredential);
    let state = only(&registry)
        .resolve(
            json!({"old_token": "a"}),
            &CredentialContext::for_owner("owner"),
        )
        .await
        .unwrap();
    let decoded: SecretToken = {
        // The resolve path produces the envelope-wrapped payload; decode
        // through the choke point with the row axes it reports.
        let payload = state.data.payload(&Extras::default());
        let body =
            decode_state_payload::<SecretToken>(&payload, &state.state_kind, state.state_version)
                .unwrap();
        body.into_state().unwrap()
    };
    assert_eq!(decoded.token().expose_secret(), "aa");
    assert_eq!(state.state_kind, SecretToken::KIND);
    assert_eq!(state.state_version, SecretToken::VERSION);
}

#[tokio::test]
async fn initial_acquisition_carries_conservative_provider_boundary_evidence() {
    let registry = registered(&NormalizedCredential);
    let outcome = only(&registry)
        .acquire(
            json!({"token": "value"}),
            &CredentialContext::for_owner("owner"),
            &unused_pending_store(),
            AcquisitionIntent::create_for_key(NormalizedCredential::KEY),
        )
        .await
        .expect("fixture acquisition completes");

    assert!(matches!(
        outcome,
        AcquireOutcome::Complete(ResolvedState {
            completion_evidence: AcquisitionCompletionEvidence::ProviderBoundaryUnproven,
            ..
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn provider_capable_initial_timeouts_are_outcome_unknown_for_all_entry_paths() {
    let registry = registered(&HangingCredential);
    let ops = only(&registry);
    let pending = unused_pending_store();
    let ctx = CredentialContext::for_owner("owner").with_session_id("session");
    let props = || json!({"token": "value"});

    let create_or_update = ops
        .resolve(props(), &ctx)
        .await
        .err()
        .expect("provider-capable resolve times out ambiguously");
    assert_matches!(create_or_update, CredentialServiceError::OutcomeUnknown);

    let initial_acquire = ops
        .acquire(
            props(),
            &ctx,
            &pending,
            AcquisitionIntent::create_for_key(HangingCredential::KEY),
        )
        .await
        .err()
        .expect("provider-capable begin times out ambiguously");
    assert_matches!(initial_acquire, CredentialServiceError::OutcomeUnknown);

    let reauthorization = ops
        .acquire(
            props(),
            &ctx,
            &pending,
            AcquisitionIntent::ReauthorizeExisting {
                credential_id: "cred-1".to_owned(),
                observed_version: 1,
                observed_material_epoch: 1,
                credential_key: HangingCredential::KEY.to_owned(),
            },
        )
        .await
        .err()
        .expect("provider-capable reauthorization begin times out ambiguously");
    assert_matches!(reauthorization, CredentialServiceError::OutcomeUnknown);
}

struct InteractiveEvidenceCredential;

#[nebula_credential::credential(key = "interactive_evidence_test")]
impl InteractiveEvidenceCredential {
    type Config = NormalizedProperties;
    type Scheme = SecretToken;
    type State = SecretToken;
    type Pending = NoPendingState;

    fn metadata() -> Metadata {
        Metadata::new(
            crate::metadata_name!("Interactive evidence"),
            "Interactive completion evidence fixture",
        )
    }

    fn project(state: &Self::State) -> Self::Scheme {
        state.clone()
    }

    async fn resolve(
        properties: &Self::Config,
        _: &CredentialContext,
    ) -> Result<StaticResolveResult<Self::State>, CredentialError> {
        Ok(StaticResolveResult::Complete(SecretToken::new(
            properties.token.clone(),
        )))
    }

    async fn begin(
        _: &Self::Config,
        _: &CredentialContext,
    ) -> Result<ResolveResult<Self::State, Self::Pending>, CredentialError> {
        Ok(ResolveResult::Pending {
            state: NoPendingState,
            interaction: InteractionRequest::DisplayInfo {
                title: "Continue".to_owned(),
                message: "Continue acquisition".to_owned(),
                data: DisplayData::Text("continue".to_owned()),
                expires_in: Some(60),
            },
        })
    }

    async fn continue_resolve(
        _: &Self::Pending,
        _: &UserInput,
        _: &CredentialContext,
    ) -> Result<ResolveResult<Self::State, Self::Pending>, CredentialError> {
        Ok(ResolveResult::Complete {
            state: SecretToken::new(SecretString::new("provider-result")),
            account: None,
        })
    }
}

struct ConsumedPendingStore {
    pending: Vec<u8>,
    consume_calls: AtomicUsize,
    consume_failure: ConsumeFailure,
    put_fails: bool,
}

#[derive(Clone, Copy)]
enum ConsumeFailure {
    None,
    NotFound,
    Backend,
}

impl DynPendingStateStore for ConsumedPendingStore {
    fn put_serialized<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: Zeroizing<Vec<u8>>,
        _: Duration,
    ) -> PendingFuture<'a, PendingToken> {
        assert!(
            self.put_fails,
            "completed continuation must not write pending state"
        );
        Box::pin(async { Err(backend_failure()) })
    }

    fn get_serialized<'a>(&'a self, _: &'a PendingToken) -> PendingFuture<'a, Zeroizing<Vec<u8>>> {
        panic!("bound continuation must not use unscoped get");
    }

    fn get_bound_serialized<'a>(
        &'a self,
        _: &'a str,
        _: &'a PendingToken,
        _: &'a str,
        _: &'a str,
    ) -> PendingFuture<'a, Zeroizing<Vec<u8>>> {
        Box::pin(async { Ok(Zeroizing::new(self.pending.clone())) })
    }

    fn consume_serialized<'a>(
        &'a self,
        _: &'a str,
        _: &'a PendingToken,
        _: &'a str,
        _: &'a str,
    ) -> PendingFuture<'a, Zeroizing<Vec<u8>>> {
        self.consume_calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async {
            match self.consume_failure {
                ConsumeFailure::None => Ok(Zeroizing::new(self.pending.clone())),
                ConsumeFailure::NotFound => Err(PendingStoreError::NotFound),
                ConsumeFailure::Backend => Err(backend_failure()),
            }
        })
    }

    fn delete<'a>(&'a self, _: &'a PendingToken) -> PendingFuture<'a, ()> {
        panic!("completed continuation must not delete pending state");
    }
}

fn backend_failure() -> PendingStoreError {
    PendingStoreError::Backend(Box::new(std::io::Error::other(
        "test pending backend failure",
    )))
}

#[tokio::test]
async fn reauthorization_continuation_marks_completion_after_consuming_authority() {
    let intent = AcquisitionIntent::ReauthorizeExisting {
        credential_id: "cred-1".to_owned(),
        observed_version: 4,
        observed_material_epoch: 2,
        credential_key: InteractiveEvidenceCredential::KEY.to_owned(),
    };
    let expectation = intent.expectation();
    let pending = AcquisitionPending::new(intent, NoPendingState);
    let pending = crate::serde_secret::expose_for_serialization(|| serde_json::to_vec(&pending))
        .expect("serialize pending fixture");
    let store = Arc::new(ConsumedPendingStore {
        pending,
        consume_calls: AtomicUsize::new(0),
        consume_failure: ConsumeFailure::None,
        put_fails: false,
    });
    let registry = registered(&InteractiveEvidenceCredential);
    let interactive = only(&registry)
        .interactive()
        .expect("the fixture is interactive");

    let outcome = (interactive.resume)(
        &PendingToken::generate(),
        &UserInput::Code {
            code: "one-time-code".to_owned(),
        },
        &CredentialContext::for_owner("owner").with_session_id("session"),
        &ErasedPendingStore::new(store.clone()),
        expectation,
    )
    .await
    .expect("provider continuation completes");

    assert_eq!(store.consume_calls.load(Ordering::Relaxed), 1);
    assert!(matches!(
        outcome,
        AcquireOutcome::Complete(ResolvedState {
            completion_evidence: AcquisitionCompletionEvidence::InteractiveContinuationComplete,
            ..
        })
    ));
}

#[tokio::test]
async fn post_provider_poll_finalization_preserves_exact_vs_unknown_store_failure() {
    let intent = AcquisitionIntent::create_for_key(InteractiveEvidenceCredential::KEY);
    let expectation = intent.expectation();
    let pending = AcquisitionPending::new(intent, NoPendingState);
    let pending = crate::serde_secret::expose_for_serialization(|| serde_json::to_vec(&pending))
        .expect("serialize pending fixture");
    let registry = registered(&InteractiveEvidenceCredential);
    let interactive = only(&registry)
        .interactive()
        .expect("the fixture is interactive");
    let ctx = CredentialContext::for_owner("owner").with_session_id("session");

    for (consume_failure, expected_unknown) in [
        (ConsumeFailure::Backend, true),
        (ConsumeFailure::NotFound, false),
    ] {
        let store = Arc::new(ConsumedPendingStore {
            pending: pending.clone(),
            consume_calls: AtomicUsize::new(0),
            consume_failure,
            put_fails: false,
        });
        let error = (interactive.resume)(
            &PendingToken::generate(),
            &UserInput::Poll,
            &ctx,
            &ErasedPendingStore::new(store.clone()),
            expectation.clone(),
        )
        .await
        .err()
        .expect("post-provider pending finalization must fail closed");
        if expected_unknown {
            assert_matches!(error, CredentialServiceError::OutcomeUnknown);
        } else {
            assert_matches!(
                error,
                CredentialServiceError::AcquisitionFinalizationRequired
            );
        }
        assert_eq!(store.consume_calls.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn post_provider_begin_pending_write_failure_is_outcome_unknown() {
    let store = ErasedPendingStore::new(Arc::new(ConsumedPendingStore {
        pending: Vec::new(),
        consume_calls: AtomicUsize::new(0),
        consume_failure: ConsumeFailure::None,
        put_fails: true,
    }));
    let registry = registered(&InteractiveEvidenceCredential);

    let error = only(&registry)
        .acquire(
            json!({"token": "value"}),
            &CredentialContext::for_owner("owner").with_session_id("session"),
            &store,
            AcquisitionIntent::create_for_key(InteractiveEvidenceCredential::KEY),
        )
        .await
        .err()
        .expect("post-provider pending write must fail closed");

    assert_matches!(error, CredentialServiceError::OutcomeUnknown);
}

#[test]
fn preparation_preserves_template_like_secret_strings_as_data() {
    let schema = NormalizedProperties::schema().unwrap();
    let (properties, _) =
        prepare_properties::<NormalizedCredential>(&schema, json!({"token": "{{ 1 / 0 }}"}))
            .unwrap();
    assert_eq!(properties.token.expose_secret(), "{{ 1 / 0 }}");
}

#[tokio::test]
async fn preparation_reports_structural_errors_without_input_material() {
    let registry = registered(&NormalizedCredential);
    for (input, code) in [
        (json!({}), "required"),
        (
            json!({"old_token": {"$expr": "private-expression"}}),
            "type_mismatch",
        ),
    ] {
        let result = only(&registry)
            .resolve(input, &CredentialContext::for_owner("owner"))
            .await;
        let Err(error) = result else {
            panic!("invalid properties must fail before provider dispatch");
        };
        assert!(!format!("{error:?} {error}").contains("private-expression"));
        let CredentialServiceError::ValidationFailed { report } = error else {
            panic!("expected structural validation failure");
        };
        assert_eq!(
            report
                .issues()
                .map(|issue| (issue.code(), issue.field()))
                .collect::<Vec<_>>(),
            [(code, Some("/token"))]
        );
    }
}

/// A key that the form does not have may be a secret in the wrong place.
#[test]
fn a_refused_property_is_named_only_as_far_as_the_form_goes() {
    let schema = NormalizedProperties::schema().unwrap();
    let issue = |place: &str| {
        let place = nebula_schema::ValuePath::from_pointer(place).unwrap();
        let error = ValidationError::builder("invalid_key").at(place).build();
        CredentialValidationIssue::property(&schema, &error)
    };
    assert_eq!(issue("/token/SECRET_CANARY").field(), Some("/token"));
    let unknown = issue("/SECRET_CANARY");
    assert_eq!((unknown.field(), unknown.path()), (None, ""));
    assert!(!format!("{unknown:?}").contains("SECRET_CANARY"));
}

#[test]
fn property_preparation_decodes_secret_into_the_typed_owner() {
    let (properties, _) = prepare_properties::<NormalizedCredential>(
        &NormalizedProperties::schema().unwrap(),
        json!({"token": "SECRET_CANARY"}),
    )
    .unwrap();
    assert_eq!(properties.token.expose_secret(), "SECRET_CANARY");
    assert!(!format!("{properties:?}").contains("SECRET_CANARY"));
}

#[test]
fn acquisition_preserves_unknown_provider_outcome() {
    assert_matches!(
        credential_error_to_service_error(CredentialError::OutcomeUnknown),
        CredentialServiceError::OutcomeUnknown
    );
}

/// A wrong client secret must not read as "the provider is unavailable".
#[test]
fn a_provider_error_with_a_code_is_for_the_user_to_correct() {
    let error =
        |kind| ProviderErrorContext::new(kind, SecretFreeMessage::new("the provider refused"));
    let CredentialServiceError::ValidationFailed { report } =
        credential_error_to_service_error(CredentialError::Provider(Box::new(
            error(ProviderErrorKind::Auth).with_code("oauth.invalid_client"),
        )))
    else {
        panic!("a coded provider error is a validation failure");
    };
    assert_eq!(report.primary().code(), "oauth.invalid_client");

    assert_matches!(
        credential_error_to_service_error(CredentialError::Provider(Box::new(error(
            ProviderErrorKind::Auth
        )))),
        CredentialServiceError::Provider(_)
    );
    assert_matches!(
        credential_error_to_service_error(CredentialError::Provider(Box::new(error(
            ProviderErrorKind::ServerError
        )))),
        CredentialServiceError::TransientProvider(_)
    );
}

#[test]
fn post_provider_protocol_finalization_failures_require_reconciliation() {
    for error in [
        crate::runtime::ExecutorError::InvalidContinuationOutcome,
        crate::runtime::ExecutorError::PostProviderPendingFinalization(
            PendingStoreError::ValidationFailed {
                reason: "closed test reason".to_owned(),
            },
        ),
    ] {
        assert_matches!(
            executor_error_to_service_error(error),
            CredentialServiceError::AcquisitionFinalizationRequired
        );
    }
}

#[derive(zeroize::ZeroizeOnDrop, crate::StateWireFingerprint)]
struct UnserializableState {
    token: String,
}

impl<'de> Deserialize<'de> for UnserializableState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let input = Value::deserialize(deserializer)?;
        Err(serde::de::Error::custom(input))
    }
}

impl serde::Serialize for UnserializableState {
    fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom(&self.token))
    }
}

crate::identity_state!(UnserializableState, "unserializable_fixture", 1);

struct UnserializableCredential;

#[nebula_credential::credential(key = "unserializable_fixture")]
impl UnserializableCredential {
    type Config = Value;
    type Scheme = ();
    type State = UnserializableState;

    fn metadata() -> Metadata {
        Metadata::new(
            crate::metadata_name!("Unserializable"),
            "Failing serializer fixture",
        )
    }

    fn project(_: &Self::State) {}

    async fn resolve(
        _: &Value,
        _: &CredentialContext,
    ) -> Result<StaticResolveResult<Self::State>, CredentialError> {
        Ok(StaticResolveResult::Complete(UnserializableState {
            token: "STATE_SECRET_CANARY".to_owned(),
        }))
    }

    async fn test((): &(), _: &CredentialContext) -> Result<TestResult, CredentialError> {
        panic!("invalid stored state must not reach the provider probe");
    }

    async fn revoke(
        _: &mut UnserializableState,
        _: &CredentialContext,
    ) -> Result<(), CredentialError> {
        panic!("invalid stored state must not reach provider revocation");
    }
}

#[tokio::test]
async fn stored_state_decoding_errors_never_publish_stored_material() {
    let registry = registered(&UnserializableCredential);
    let test = only(&registry).test().expect("the fixture is testable");
    let revoke = only(&registry).revoke().expect("the fixture is revocable");
    let context = CredentialContext::for_owner("owner");
    let stored = StoredState {
        data: br#"{"token":"STATE_SECRET_CANARY"}"#,
        kind: UnserializableState::KIND,
        version: UnserializableState::VERSION,
    };
    for error in [
        test(stored, &context).await.unwrap_err(),
        revoke(stored, &context).await.unwrap_err(),
    ] {
        let mut cause: Option<&dyn std::error::Error> = Some(&error);
        while let Some(current) = cause {
            assert!(!format!("{current:?} {current}").contains("STATE_SECRET_CANARY"));
            cause = current.source();
        }
        assert_matches!(error, CredentialServiceError::Internal(_));
    }
}

#[tokio::test]
async fn stored_state_serialization_errors_never_publish_provider_material() {
    let registry = registered(&UnserializableCredential);
    let ops = only(&registry);
    let context = CredentialContext::for_owner("owner");
    for error in [
        ops.resolve(json!({}), &context)
            .await
            .err()
            .expect("failing state serializer rejects resolution"),
        ops.acquire(
            json!({}),
            &context,
            &unused_pending_store(),
            AcquisitionIntent::create_for_key(UnserializableCredential::KEY),
        )
        .await
        .err()
        .expect("failing state serializer rejects acquisition"),
    ] {
        assert!(!format!("{error:?} {error}").contains("STATE_SECRET_CANARY"));
        assert_matches!(
            error,
            CredentialServiceError::AcquisitionFinalizationRequired
        );
    }
}
