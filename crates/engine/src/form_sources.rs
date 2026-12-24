//! Loading what a form offers while a user fills it in: the options of a select
//! and the fields of a dynamic record.
//!
//! `nebula-schema` finds the loader behind a field and decides which values it
//! may see. It has no clock and knows no tenant, so the limits live here: how
//! long a loader may take, and how much of the process one workspace can keep
//! busy with sources that do not answer. The credential that a source works with
//! is opened here too, for the length of one load.

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    panic::AssertUnwindSafe,
    sync::Arc,
    time::Duration,
};

use futures::FutureExt;
use nebula_action::ActionFactory;
use nebula_core::Dependencies;
use nebula_credential::{
    Capabilities, CredentialId, CredentialSlotResolveError, CredentialSlotResolver, TenantScope,
};
use nebula_resource::ResourceDefinition;
use nebula_schema::{
    FormField, LoaderRegistry, LoaderResult, SelectOption, SourceGrant, SourceRequest, ValidSchema,
    ValidationError,
};
use nebula_storage_port::Scope;
use parking_lot::Mutex;
use tokio::{
    sync::{AcquireError, Semaphore},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::ResourceFactory;

/// How long one loader may take.
const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a request may wait for its turn.
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Loads running at once in this process.
const MAX_LOADS: usize = 64;
/// Loads one workspace may run at once: enough for a form that opens with
/// several fields to fill, and an eighth of the process at most.
const MAX_WORKSPACE_LOADS: usize = 8;

/// Why a source could not fill in a form.
///
/// None of these carries what the loader or the provider behind it said.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum FormSourceError {
    /// The request does not fit the form: no such field, a field without a
    /// source, or values of another shape.
    #[error("the request does not fit the form")]
    Request(#[source] ValidationError),
    /// The source failed or returned what a form cannot offer.
    #[error("the form source failed")]
    Source,
    /// The source did not answer in time.
    #[error("the form source did not answer in time")]
    TimedOut,
    /// Too many loads are already running.
    #[error("too many form sources are being loaded")]
    Busy,
    /// The source works with a credential and the form has none in this slot.
    #[error("the slot `{slot}` has no credential for the form source to work with")]
    NoCredential {
        /// Name of the credential slot.
        slot: String,
    },
    /// The credential chosen for the slot cannot be used now.
    #[error("the credential in the slot `{slot}` cannot be used: {reason}")]
    Credential {
        /// Name of the credential slot.
        slot: String,
        /// Why it cannot be used.
        #[source]
        reason: CredentialSlotResolveError,
    },
    /// The credential chosen for the slot has a list of hosts it may be sent to,
    /// and nothing says where the source sends it.
    #[error(
        "the credential in the slot `{slot}` may only be sent to the hosts on its list, and a form \
         source does not say where it sends it"
    )]
    LimitedCredential {
        /// Name of the credential slot.
        slot: String,
    },
    /// This process cannot open credentials.
    #[error("this instance cannot open credentials for form sources")]
    NoCredentialStore,
}

/// The credentials chosen in a form: the credential's id by the name of its slot.
pub type ChosenCredentials = BTreeMap<String, String>;

/// Loads the options and the fields of action and resource forms.
///
/// Share one instance per process: it holds the limits. Clones are cheap and
/// share them.
#[derive(Clone)]
pub struct FormSources {
    limits: Arc<Limits>,
    credentials: Option<Arc<dyn CredentialSlotResolver>>,
}

impl fmt::Debug for FormSources {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FormSources")
            .field("limits", &self.limits)
            .field("opens_credentials", &self.credentials.is_some())
            .finish()
    }
}

#[derive(Debug)]
struct Limits {
    load_timeout: Duration,
    wait_timeout: Duration,
    workspace_loads: usize,
    process: Semaphore,
    workspaces: Mutex<HashMap<Scope, Arc<Semaphore>>>,
}

impl Default for FormSources {
    fn default() -> Self {
        Self::with_limits(LOAD_TIMEOUT, WAIT_TIMEOUT, MAX_WORKSPACE_LOADS)
    }
}

impl FormSources {
    fn with_limits(load_timeout: Duration, wait_timeout: Duration, workspace_loads: usize) -> Self {
        Self {
            limits: Arc::new(Limits {
                load_timeout,
                wait_timeout,
                workspace_loads,
                process: Semaphore::new(MAX_LOADS),
                workspaces: Mutex::new(HashMap::new()),
            }),
            credentials: None,
        }
    }

    /// Open the credentials that sources work with through `resolver`.
    #[must_use]
    pub fn with_credentials(mut self, resolver: Arc<dyn CredentialSlotResolver>) -> Self {
        self.credentials = Some(resolver);
        self
    }

    /// Load a page of options for a select of an action's input form.
    ///
    /// # Errors
    ///
    /// Returns [`FormSourceError`] when the request does not fit the form, the
    /// credential that the source works with is not among `credentials` or cannot
    /// be used, or the source fails, is too slow or has to wait too long for its
    /// turn.
    ///
    /// cancel-safe: dropping the call drops the loader and frees its turn.
    pub async fn options_for_action(
        &self,
        scope: &Scope,
        factory: &dyn ActionFactory,
        credentials: &ChosenCredentials,
        request: SourceRequest,
    ) -> Result<LoaderResult<SelectOption>, FormSourceError> {
        let form = Form {
            schema: factory.definition().base().schema(),
            dependencies: factory.dependencies(),
            loaders: factory.loaders(),
        };
        self.options(scope, &form, credentials, request).await
    }

    /// Load the fields of a dynamic record of an action's input form.
    ///
    /// # Errors
    ///
    /// As [`options_for_action`](Self::options_for_action).
    ///
    /// cancel-safe: dropping the call drops the loader and frees its turn.
    pub async fn fields_for_action(
        &self,
        scope: &Scope,
        factory: &dyn ActionFactory,
        credentials: &ChosenCredentials,
        request: SourceRequest,
    ) -> Result<Vec<FormField>, FormSourceError> {
        let form = Form {
            schema: factory.definition().base().schema(),
            dependencies: factory.dependencies(),
            loaders: factory.loaders(),
        };
        self.fields(scope, &form, credentials, request).await
    }

    /// Load a page of options for a select of a resource's `config` form, whose
    /// values are data and never expressions.
    ///
    /// # Errors
    ///
    /// As [`options_for_action`](Self::options_for_action), and
    /// [`FormSourceError::Source`] when the type has no admitted definition.
    ///
    /// cancel-safe: dropping the call drops the loader and frees its turn.
    pub async fn options_for_resource(
        &self,
        scope: &Scope,
        factory: &dyn ResourceFactory,
        credentials: &ChosenCredentials,
        request: SourceRequest,
    ) -> Result<LoaderResult<SelectOption>, FormSourceError> {
        let form = Form {
            schema: resource_definition(factory)?.base().schema(),
            dependencies: factory.dependencies(),
            loaders: factory.loaders(),
        };
        self.options(scope, &form, credentials, request.literal_only())
            .await
    }

    /// Load the fields of a dynamic record of a resource's `config` form.
    ///
    /// # Errors
    ///
    /// As [`options_for_resource`](Self::options_for_resource).
    ///
    /// cancel-safe: dropping the call drops the loader and frees its turn.
    pub async fn fields_for_resource(
        &self,
        scope: &Scope,
        factory: &dyn ResourceFactory,
        credentials: &ChosenCredentials,
        request: SourceRequest,
    ) -> Result<Vec<FormField>, FormSourceError> {
        let form = Form {
            schema: resource_definition(factory)?.base().schema(),
            dependencies: factory.dependencies(),
            loaders: factory.loaders(),
        };
        self.fields(scope, &form, credentials, request.literal_only())
            .await
    }

    #[tracing::instrument(
        name = "engine.form_options",
        skip_all,
        fields(workspace_id = %scope.workspace_id, field = %request.field)
    )]
    async fn options(
        &self,
        scope: &Scope,
        form: &Form<'_>,
        credentials: &ChosenCredentials,
        request: SourceRequest,
    ) -> Result<LoaderResult<SelectOption>, FormSourceError> {
        self.in_turn(scope, async {
            let request = self.granted(scope, form, credentials, request).await?;
            let options = form.schema.load_field_options(&form.loaders, request);
            options.await.map_err(failure)
        })
        .await
    }

    #[tracing::instrument(
        name = "engine.form_fields",
        skip_all,
        fields(workspace_id = %scope.workspace_id, field = %request.field)
    )]
    async fn fields(
        &self,
        scope: &Scope,
        form: &Form<'_>,
        credentials: &ChosenCredentials,
        request: SourceRequest,
    ) -> Result<Vec<FormField>, FormSourceError> {
        self.in_turn(scope, async {
            let request = self.granted(scope, form, credentials, request).await?;
            let fields = form.schema.load_record_fields(&form.loaders, request);
            fields.await.map_err(failure)
        })
        .await
    }

    /// Opens the credential that the source behind `request.field` works with.
    ///
    /// The caller may edit what the form belongs to and could run it with any
    /// credential of the workspace, so choosing one here gives no new right. One
    /// with a list of hosts stays here: a source sees the values of the form, and
    /// the address it calls may be one of them.
    async fn granted(
        &self,
        scope: &Scope,
        form: &Form<'_>,
        credentials: &ChosenCredentials,
        request: SourceRequest,
    ) -> Result<SourceRequest, FormSourceError> {
        let needed = form
            .schema
            .source_credential(&request)
            .map_err(FormSourceError::Request)?;
        let Some(needed) = needed else {
            return Ok(request);
        };
        let Some((slot, key)) = form
            .dependencies
            .credential_slots()
            .find(|(_, key)| key.as_str() == needed)
        else {
            // Admission refuses such a form.
            tracing::error!(
                credential_key = needed,
                "form source has no credential slot"
            );
            return Err(FormSourceError::Source);
        };
        let slot = slot.slot_key;
        let chosen = credentials
            .get(slot)
            .ok_or_else(|| FormSourceError::NoCredential {
                slot: slot.to_owned(),
            })?;
        let resolver = self
            .credentials
            .as_ref()
            .ok_or(FormSourceError::NoCredentialStore)?;
        let unusable = |reason| {
            tracing::debug!(credential_key = needed, slot, %reason, "form source got no credential");
            FormSourceError::Credential {
                slot: slot.to_owned(),
                reason,
            }
        };
        let id = CredentialId::parse(chosen)
            .map_err(|_| unusable(CredentialSlotResolveError::NotFound))?;
        let guard = resolver
            .resolve_slot(
                &TenantScope::from_scope(scope),
                id,
                key.clone(),
                Capabilities::empty(),
                CancellationToken::new(),
            )
            .await
            .map_err(unusable)?;
        if guard.metadata().allowed_hosts().is_some() {
            tracing::debug!(
                credential_key = needed,
                slot,
                "credential with a list of hosts not given to a form source"
            );
            return Err(FormSourceError::LimitedCredential {
                slot: slot.to_owned(),
            });
        }
        Ok(request.with_grant(SourceGrant::new(guard)))
    }

    /// Runs one load within the limits of the process and of the workspace.
    async fn in_turn<T>(
        &self,
        scope: &Scope,
        load: impl Future<Output = Result<T, FormSourceError>>,
    ) -> Result<T, FormSourceError> {
        let limits = &*self.limits;
        let workspace = limits.workspace(scope);
        let turn = async {
            let own = workspace.loads.acquire().await?;
            Ok::<_, AcquireError>((own, limits.process.acquire().await?))
        };
        let Ok(Ok(_turn)) = timeout(limits.wait_timeout, turn).await else {
            tracing::warn!("no turn to load within the wait limit");
            return Err(FormSourceError::Busy);
        };
        let load = AssertUnwindSafe(load).catch_unwind();
        match timeout(limits.load_timeout, load).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                tracing::error!("form source panicked");
                Err(FormSourceError::Source)
            },
            Err(_) => {
                tracing::warn!("form source did not answer within the load limit");
                Err(FormSourceError::TimedOut)
            },
        }
    }
}

/// A form with sources, and what its owner declared for them.
struct Form<'a> {
    schema: &'a ValidSchema,
    dependencies: &'a Dependencies,
    loaders: LoaderRegistry,
}

fn resource_definition(
    factory: &dyn ResourceFactory,
) -> Result<&ResourceDefinition, FormSourceError> {
    factory.definition().map_err(|error| {
        tracing::error!(resource_key = %factory.key(), %error, "resource type has no definition");
        FormSourceError::Source
    })
}

/// Admission proved that every source is registered, so whatever goes wrong
/// behind the form is the source's failure and the rest is the request's.
fn failure(error: ValidationError) -> FormSourceError {
    match error.code() {
        "loader.failed" | "loader.result_too_large" | "loader.not_registered" => {
            tracing::warn!(code = %error.code(), "form source failed");
            FormSourceError::Source
        },
        _ => FormSourceError::Request(error),
    }
}

impl Limits {
    fn workspace(&self, scope: &Scope) -> WorkspaceLoads<'_> {
        let loads = Arc::clone(
            self.workspaces
                .lock()
                .entry(scope.clone())
                .or_insert_with(|| Arc::new(Semaphore::new(self.workspace_loads))),
        );
        WorkspaceLoads {
            limits: self,
            scope: scope.clone(),
            loads,
        }
    }
}

/// One request's hold on its workspace's share.
struct WorkspaceLoads<'a> {
    limits: &'a Limits,
    scope: Scope,
    loads: Arc<Semaphore>,
}

impl Drop for WorkspaceLoads<'_> {
    fn drop(&mut self) {
        let mut workspaces = self.limits.workspaces.lock();
        // References are taken only under this lock, so when the map's and this
        // one are the last two, nobody is waiting or loading.
        if Arc::strong_count(&self.loads) == 2 {
            workspaces.remove(&self.scope);
        }
    }
}

#[cfg(test)]
#[path = "form_sources_tests.rs"]
mod tests;
