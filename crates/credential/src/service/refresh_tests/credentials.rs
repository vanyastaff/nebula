//! Refreshable credential types that each misbehave, or behave, in one way
//! the built-in credentials do not.

use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::contract::plugin_capability_report;
use crate::error::{ProviderErrorContext, ProviderErrorKind, SecretFreeMessage};
use crate::resolve::StaticResolveResult;
use crate::runtime::{OAuthServerEndpoint, TokenPostRequest};
use crate::{
    CompletedResponseProof, Component, Credential, CredentialContext, CredentialError,
    CredentialState, Metadata, OAuth2Credential, OAuth2Token, RefreshAttempt, RefreshErrorKind,
    RefreshExecutionMode, RefreshFailureSpec, RefreshPolicy, RefreshReport, Refreshable,
    RetryAdvice, RetryDelay, SecretString, StateWireFingerprint, kind, metadata_name,
};

/// The parts of a test credential that do not depend on how it refreshes.
macro_rules! test_credential {
    ($credential:ident, key: $key:expr, state: $state:ty, project: $project:expr) => {
        impl Component for $credential {
            type Kind = kind::Credential;
            type Config = ();

            const KEY: &'static str = $key;

            fn metadata() -> Metadata {
                Metadata::new(
                    metadata_name!("Refresh test credential"),
                    "exercises the refresh critical section",
                )
            }
        }

        impl Credential for $credential {
            type Scheme = OAuth2Token;
            type State = $state;

            fn project(state: &$state) -> OAuth2Token {
                let project: fn(&$state) -> &str = $project;
                OAuth2Token::new(SecretString::new(project(state)))
            }

            async fn resolve(
                _properties: &(),
                _ctx: &CredentialContext,
            ) -> Result<StaticResolveResult<$state>, CredentialError> {
                unreachable!("these tests start from a stored credential")
            }
        }

        impl plugin_capability_report::IsRefreshable for $credential {
            const VALUE: bool = true;
            const POLICY: Option<RefreshPolicy> = Some(<Self as Refreshable>::REFRESH_POLICY);
        }
        impl plugin_capability_report::IsInteractive for $credential {
            const VALUE: bool = false;
        }
        impl plugin_capability_report::IsRevocable for $credential {
            const VALUE: bool = false;
        }
        impl plugin_capability_report::IsTestable for $credential {
            const VALUE: bool = false;
        }
        impl plugin_capability_report::IsDynamic for $credential {
            const VALUE: bool = false;
        }
    };
}

#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop, StateWireFingerprint)]
pub(super) struct TestState {
    pub(super) token: String,
}

impl CredentialState for TestState {
    const KIND: &'static str = "test_refreshable_state";
    const VERSION: u32 = 1;
}

fn provider_request() -> TokenPostRequest {
    let endpoint = OAuthServerEndpoint::parse("https://provider.example/token")
        .expect("the test endpoint is valid");
    TokenPostRequest::new(endpoint, Vec::new(), None)
}

/// Dispatch one request through the refresh transport, which counts it.
async fn call_provider(
    attempt: RefreshAttempt<'_>,
) -> Result<CompletedResponseProof, RefreshReport> {
    let Some(transport) = attempt.context().refresh_transport() else {
        return Err(attempt.outcome_unknown());
    };
    match attempt
        .dispatch(|| transport.post_token(provider_request()))
        .await
    {
        Ok(completed) => Ok(completed.into_parts().1),
        Err(unknown) => Err(unknown.into_report()),
    }
}

/// Its provider confirms that nothing changed and asks for a retry sooner than
/// the refresh policy allows.
pub(super) struct DeferredCredential;

test_credential!(DeferredCredential, key: "test.deferred", state: TestState, project: |state| &state.token);

impl Refreshable for DeferredCredential {
    const REFRESH_POLICY: RefreshPolicy = RefreshPolicy {
        min_retry_backoff: Duration::from_secs(40),
        ..RefreshPolicy::DEFAULT
    };

    async fn refresh(_state: &mut TestState, attempt: RefreshAttempt<'_>) -> RefreshReport {
        let proof = match call_provider(attempt).await {
            Ok(proof) => proof,
            Err(report) => return report,
        };
        let delay =
            RetryDelay::new(Duration::from_secs(1)).expect("one second is a valid retry delay");
        proof.confirmed_not_applied(RefreshFailureSpec::new(
            RefreshErrorKind::ProviderUnavailable,
            RetryAdvice::After(delay),
        ))
    }
}

/// Rotates its own material without a provider.
///
/// Its call counter is process-wide, so only one test may refresh it.
pub(super) struct LocalCredential;

pub(super) static LOCAL_REFRESH_CALLS: AtomicUsize = AtomicUsize::new(0);

test_credential!(LocalCredential, key: "test.local", state: TestState, project: |state| &state.token);

impl Refreshable for LocalCredential {
    const REFRESH_EXECUTION_MODE: RefreshExecutionMode = RefreshExecutionMode::Local;

    async fn refresh(state: &mut TestState, attempt: RefreshAttempt<'_>) -> RefreshReport {
        LOCAL_REFRESH_CALLS.fetch_add(1, Ordering::SeqCst);
        state.token = "local-refreshed".to_owned();
        attempt.local_refresh_completed()
    }
}

/// [`TestState`] one state version later, with the same wire shape: what the
/// first version bump of a stored state type looks like.
#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop, StateWireFingerprint)]
pub(super) struct VersionTwoState {
    pub(super) token: String,
}

impl CredentialState for VersionTwoState {
    const KIND: &'static str = TestState::KIND;
    const VERSION: u32 = 2;
}

pub(super) struct VersionTwoCredential;

test_credential!(VersionTwoCredential, key: "test.version_two", state: VersionTwoState, project: |state| &state.token);

impl Refreshable for VersionTwoCredential {
    const REFRESH_EXECUTION_MODE: RefreshExecutionMode = RefreshExecutionMode::Local;

    async fn refresh(state: &mut VersionTwoState, attempt: RefreshAttempt<'_>) -> RefreshReport {
        state.token = "refreshed-v2".to_owned();
        attempt.local_refresh_completed()
    }
}

/// Declares the default provider mode but completes as if it had no provider.
///
/// Its call counter is process-wide, so only one test may refresh it.
pub(super) struct MisdeclaredCredential;

pub(super) static MISDECLARED_REFRESH_CALLS: AtomicUsize = AtomicUsize::new(0);

test_credential!(MisdeclaredCredential, key: "test.misdeclared", state: TestState, project: |state| &state.token);

impl Refreshable for MisdeclaredCredential {
    async fn refresh(state: &mut TestState, attempt: RefreshAttempt<'_>) -> RefreshReport {
        MISDECLARED_REFRESH_CALLS.fetch_add(1, Ordering::SeqCst);
        state.token = "must-not-commit".to_owned();
        attempt.local_refresh_completed()
    }
}

/// Shares the OAuth2 credential's key but not its state type.
///
/// Its call counter is process-wide, so only one test may refresh it.
pub(super) struct SameKeyCredential;

pub(super) static SAME_KEY_REFRESH_CALLS: AtomicUsize = AtomicUsize::new(0);

test_credential!(SameKeyCredential, key: OAuth2Credential::KEY, state: TestState, project: |state| &state.token);

impl Refreshable for SameKeyCredential {
    async fn refresh(state: &mut TestState, attempt: RefreshAttempt<'_>) -> RefreshReport {
        let Ok(completed) = attempt
            .dispatch(|| async {
                SAME_KEY_REFRESH_CALLS.fetch_add(1, Ordering::SeqCst);
                Ok::<(), Infallible>(())
            })
            .await
        else {
            unreachable!("an infallible dispatch completes");
        };
        let ((), proof) = completed.into_parts();
        state.token = "same-key-typed-refresh".to_owned();
        proof.refreshed()
    }
}

/// Its provider call gives up as soon as the context it was handed is
/// cancelled.
pub(super) struct CancellationAwareCredential;

test_credential!(CancellationAwareCredential, key: "test.cancellation_aware", state: TestState, project: |state| &state.token);

impl Refreshable for CancellationAwareCredential {
    async fn refresh(state: &mut TestState, attempt: RefreshAttempt<'_>) -> RefreshReport {
        let Some(transport) = attempt.context().refresh_transport() else {
            return attempt.outcome_unknown();
        };
        let cancel = attempt.context().cancel_token().clone();
        let completed = match attempt
            .dispatch(|| async move {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(()),
                    response = transport.post_token(provider_request()) => response.map_err(drop),
                }
            })
            .await
        {
            Ok(completed) => completed,
            Err(unknown) => return unknown.into_report(),
        };
        let (_, proof) = completed.into_parts();
        state.token = "refreshed-after-caller-left".to_owned();
        proof.refreshed()
    }
}

/// What the serializer of [`UnencodableState`] puts in its error.
pub(super) const SERIALIZER_CANARY: &str = "client_secret=super-secret-refresh-canary";

/// State that stops encoding once it has been refreshed.
#[derive(Deserialize, Zeroize, ZeroizeOnDrop, StateWireFingerprint)]
pub(super) struct UnencodableState {
    pub(super) fail_serialization: bool,
}

impl Serialize for UnencodableState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;

        if self.fail_serialization {
            return Err(serde::ser::Error::custom(SERIALIZER_CANARY));
        }
        let mut state = serializer.serialize_struct("UnencodableState", 1)?;
        state.serialize_field("fail_serialization", &false)?;
        state.end()
    }
}

impl CredentialState for UnencodableState {
    const KIND: &'static str = "test_unencodable_state";
    const VERSION: u32 = 1;
}

pub(super) struct UnencodableCredential;

test_credential!(UnencodableCredential, key: "test.unencodable", state: UnencodableState, project: |_| "unused");

impl Refreshable for UnencodableCredential {
    async fn refresh(state: &mut UnencodableState, attempt: RefreshAttempt<'_>) -> RefreshReport {
        let proof = match call_provider(attempt).await {
            Ok(proof) => proof,
            Err(report) => return report,
        };
        state.fail_serialization = true;
        proof.refreshed()
    }
}

/// The same failure without a provider.
pub(super) struct UnencodableLocalCredential;

test_credential!(UnencodableLocalCredential, key: "test.unencodable_local", state: UnencodableState, project: |_| "unused");

impl Refreshable for UnencodableLocalCredential {
    const REFRESH_EXECUTION_MODE: RefreshExecutionMode = RefreshExecutionMode::Local;

    async fn refresh(state: &mut UnencodableState, attempt: RefreshAttempt<'_>) -> RefreshReport {
        state.fail_serialization = true;
        attempt.local_refresh_completed()
    }
}

/// Can be revoked but not refreshed. It asks its provider through the
/// acquisition transport, which counts the request.
pub(super) struct RevocableCredential;

/// A token whose revoke the provider confirms but the credential cannot finish.
pub(super) const UNFINISHED_REVOKE: &str = "unfinished-revoke";

#[nebula_credential::credential(key = "test.revocable")]
impl RevocableCredential {
    type Config = ();
    type Scheme = OAuth2Token;
    type State = TestState;

    fn metadata() -> Metadata {
        Metadata::new(
            metadata_name!("Revoke test credential"),
            "exercises the revoke critical section",
        )
    }

    fn project(state: &TestState) -> OAuth2Token {
        OAuth2Token::new(SecretString::new(state.token.clone()))
    }

    async fn resolve(
        _properties: &(),
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<TestState>, CredentialError> {
        unreachable!("these tests start from a stored credential")
    }

    async fn revoke(state: &mut TestState, ctx: &CredentialContext) -> Result<(), CredentialError> {
        let transport = ctx
            .acquisition_transport()
            .ok_or(CredentialError::AcquisitionTransportUnavailable)?;
        transport
            .post_token(provider_request())
            .await
            .map_err(|_| {
                CredentialError::Provider(Box::new(ProviderErrorContext::new(
                    ProviderErrorKind::Network,
                    SecretFreeMessage::new("the revoke response was lost"),
                )))
            })?;
        if state.token == UNFINISHED_REVOKE {
            return Err(CredentialError::PostProviderPersistence);
        }
        Ok(())
    }
}
