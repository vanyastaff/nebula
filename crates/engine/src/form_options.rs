//! Loading the options a form offers while a user fills it in.
//!
//! `nebula-schema` finds the loader behind a field and decides which values it
//! may see. It has no clock and knows no tenant, so the limits live here: how
//! long a loader may take, and how much of the process one workspace can keep
//! busy with sources that do not answer.

use std::{collections::HashMap, panic::AssertUnwindSafe, sync::Arc, time::Duration};

use futures::FutureExt;
use nebula_action::ActionFactory;
use nebula_schema::{
    FieldOptionsRequest, LoaderRegistry, LoaderResult, SelectOption, ValidSchema, ValidationError,
};
use nebula_storage_port::Scope;
use parking_lot::Mutex;
use tokio::{
    sync::{AcquireError, Semaphore},
    time::timeout,
};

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

/// Why the options of a field could not be loaded.
///
/// None of these carries what the loader or the provider behind it said.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum FormOptionsError {
    /// The request does not fit the form: no such field, a field without a
    /// source, or values of another shape.
    #[error("the request does not fit the form")]
    Request(#[source] ValidationError),
    /// The source failed or returned an unusable page.
    #[error("the option source failed")]
    Source,
    /// The source did not answer in time.
    #[error("the option source did not answer in time")]
    TimedOut,
    /// Too many loads are already running.
    #[error("too many options are being loaded")]
    Busy,
}

/// Loads the options of action and resource forms.
///
/// Share one instance per process: it holds the limits. Clones are cheap and
/// share them.
#[derive(Debug, Clone)]
pub struct FormOptions {
    limits: Arc<Limits>,
}

#[derive(Debug)]
struct Limits {
    load_timeout: Duration,
    wait_timeout: Duration,
    workspace_loads: usize,
    process: Semaphore,
    workspaces: Mutex<HashMap<Scope, Arc<Semaphore>>>,
}

impl Default for FormOptions {
    fn default() -> Self {
        Self::with_limits(LOAD_TIMEOUT, WAIT_TIMEOUT, MAX_WORKSPACE_LOADS)
    }
}

impl FormOptions {
    fn with_limits(load_timeout: Duration, wait_timeout: Duration, workspace_loads: usize) -> Self {
        Self {
            limits: Arc::new(Limits {
                load_timeout,
                wait_timeout,
                workspace_loads,
                process: Semaphore::new(MAX_LOADS),
                workspaces: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Load options for a field of an action's input form.
    ///
    /// # Errors
    ///
    /// Returns [`FormOptionsError`] when the request does not fit the form, or
    /// the source fails, is too slow or has to wait too long for its turn.
    ///
    /// cancel-safe: dropping the call drops the loader and frees its turn.
    pub async fn load_for_action(
        &self,
        scope: &Scope,
        factory: &dyn ActionFactory,
        request: FieldOptionsRequest,
    ) -> Result<LoaderResult<SelectOption>, FormOptionsError> {
        let schema = factory.definition().base().schema();
        self.load(scope, schema, &factory.loaders(), request).await
    }

    /// Load options for a field of a resource's `config` form, whose values are
    /// data and never expressions.
    ///
    /// # Errors
    ///
    /// As [`load_for_action`](Self::load_for_action), and
    /// [`FormOptionsError::Source`] when the type has no admitted definition.
    ///
    /// cancel-safe: dropping the call drops the loader and frees its turn.
    pub async fn load_for_resource(
        &self,
        scope: &Scope,
        factory: &dyn ResourceFactory,
        request: FieldOptionsRequest,
    ) -> Result<LoaderResult<SelectOption>, FormOptionsError> {
        let definition = factory.definition().map_err(|error| {
            tracing::error!(resource_key = %factory.key(), %error, "resource type has no definition");
            FormOptionsError::Source
        })?;
        let schema = definition.base().schema();
        self.load(scope, schema, &factory.loaders(), request.literal_only())
            .await
    }

    #[tracing::instrument(
        name = "engine.form_options",
        skip_all,
        fields(workspace_id = %scope.workspace_id, field = %request.field)
    )]
    async fn load(
        &self,
        scope: &Scope,
        schema: &ValidSchema,
        loaders: &LoaderRegistry,
        request: FieldOptionsRequest,
    ) -> Result<LoaderResult<SelectOption>, FormOptionsError> {
        let limits = &*self.limits;
        let workspace = limits.workspace(scope);
        let turn = async {
            let own = workspace.loads.acquire().await?;
            Ok::<_, AcquireError>((own, limits.process.acquire().await?))
        };
        let Ok(Ok(_turn)) = timeout(limits.wait_timeout, turn).await else {
            tracing::warn!("no turn to load options within the wait limit");
            return Err(FormOptionsError::Busy);
        };
        let load = AssertUnwindSafe(schema.load_field_options(loaders, request)).catch_unwind();
        match timeout(limits.load_timeout, load).await {
            Ok(Ok(result)) => result.map_err(failure),
            Ok(Err(_)) => {
                tracing::error!("option source panicked");
                Err(FormOptionsError::Source)
            },
            Err(_) => {
                tracing::warn!("option source did not answer within the load limit");
                Err(FormOptionsError::TimedOut)
            },
        }
    }
}

/// Admission proved that every source is registered, so whatever goes wrong
/// behind the form is the source's failure and the rest is the request's.
fn failure(error: ValidationError) -> FormOptionsError {
    match error.code() {
        "loader.failed" | "loader.result_too_large" | "loader.not_registered" => {
            tracing::warn!(code = %error.code(), "option source failed");
            FormOptionsError::Source
        },
        _ => FormOptionsError::Request(error),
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
#[path = "form_options_tests.rs"]
mod tests;
