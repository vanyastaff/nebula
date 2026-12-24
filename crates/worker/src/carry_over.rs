//! Taking over executions whose build has no worker any more.

use std::{collections::HashMap, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use nebula_core::{WorkerFlavorRevisionId, accessor::Clock as _, accessor::SystemClock};
use nebula_engine::{ExecutionCarryOver, ExecutionCarryOverError, ExecutionCarryOverService};
use nebula_storage_port::store::{LeftBehindExecution, TurnRecovery};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Executions that one look at the backend brings.
const PAGE_SIZE: u32 = 64;

/// The next page is due soon, and the next pass over all of them later.
const PAGE_PAUSE: Duration = Duration::from_millis(500);

/// When to try an execution again that did not move.
///
/// What is in the way of it does not go away while this process runs, except
/// that a worker of its own build finishes the node that is.
const RETRY_REFUSED: Duration = Duration::from_mins(15);
const RETRY_FAILED: Duration = Duration::from_mins(1);

/// Executions that did not move and are remembered, about 10 MB. Beyond that
/// they are checked again at every pass.
const MAX_REMEMBERED: usize = 100_000;

/// When to try an execution again that did not move.
struct Retry {
    at: Instant,
    /// It only waits, so it is tried at once when something is due.
    unless_due: bool,
}

/// The executions that did not move.
#[derive(Default)]
struct Waiting(HashMap<String, Retry>);

impl Waiting {
    fn has(&self, left: &LeftBehindExecution, now: Instant) -> bool {
        self.0
            .get(left.execution_id())
            .is_some_and(|retry| retry.at > now && !(retry.unless_due && left.is_due()))
    }

    fn add(&mut self, left: &LeftBehindExecution, retry: Retry) {
        let id = left.execution_id();
        if self.0.len() < MAX_REMEMBERED || self.0.contains_key(id) {
            self.0.insert(id.to_owned(), retry);
        }
    }

    fn forget_past(&mut self, now: Instant) {
        self.0.retain(|_, retry| retry.at > now);
    }
}

/// Look for executions of other builds that nobody has worked on for `patience`,
/// and move those to `flavor` that can go on under it. The usual loops of the
/// worker find them then.
///
/// Nothing that happens here stops the worker: its own executions do not
/// depend on it.
#[tracing::instrument(name = "worker.execution_carry_over", skip_all)]
pub(crate) async fn run(
    service: Arc<ExecutionCarryOverService>,
    owner: Arc<dyn TurnRecovery>,
    flavor: WorkerFlavorRevisionId,
    patience: Duration,
    (holder, lease_ttl): (String, Duration),
    shutdown: CancellationToken,
) {
    let mut waiting = Waiting::default();
    let mut after: Option<String> = None;
    loop {
        let step = step(
            &service,
            owner.as_ref(),
            flavor,
            SystemClock.now() - patience,
            (&holder, lease_ttl),
            &mut waiting,
            &mut after,
        );
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            () = step => {},
        }
        let pause = if after.is_some() {
            PAGE_PAUSE
        } else {
            waiting.forget_past(Instant::now());
            // Workers of one build that started together do not all look at
            // the same moment.
            Duration::from_millis(rand::random_range(8_000..=12_000))
        };
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            () = tokio::time::sleep(pause) => {},
        }
    }
}

/// One page. `after` is where the next one begins, or nothing at the end.
async fn step(
    service: &ExecutionCarryOverService,
    owner: &dyn TurnRecovery,
    flavor: WorkerFlavorRevisionId,
    idle_since: DateTime<Utc>,
    (holder, lease_ttl): (&str, Duration),
    waiting: &mut Waiting,
    after: &mut Option<String>,
) {
    let page = owner
        .list_left_behind(flavor, idle_since, after.as_deref(), PAGE_SIZE)
        .await;
    let page = match page {
        Ok(page) => page,
        Err(error) => {
            tracing::warn!(%error, "could not look for executions that other builds left behind");
            *after = None;
            return;
        },
    };
    *after = page
        .last()
        .filter(|_| page.len() == PAGE_SIZE as usize)
        .map(|last| last.execution_id().to_owned());
    for left in page {
        if waiting.has(&left, Instant::now()) {
            continue;
        }
        let execution_id = left.execution_id();
        let result = service
            .carry_over(&left, idle_since, holder, lease_ttl)
            .await;
        let mut unless_due = false;
        let retry = match result {
            Ok(ExecutionCarryOver::Moved { .. } | ExecutionCarryOver::NotNeeded) => continue,
            // Its own build has `patience` from then on, too.
            Ok(ExecutionCarryOver::NotDue { until }) => {
                unless_due = true;
                until
                    .and_then(|until| (until - idle_since).to_std().ok())
                    .map_or(RETRY_REFUSED, |pause| pause.min(RETRY_REFUSED))
            },
            Err(ExecutionCarryOverError::Refused(places)) => {
                let places: Vec<_> = places
                    .iter()
                    .map(|place| format!("{} {}", place.code(), place.path()))
                    .collect();
                tracing::warn!(
                    %execution_id,
                    ?places,
                    "an execution waits for a worker of the build that it belongs to"
                );
                RETRY_REFUSED
            },
            Err(error) => {
                tracing::warn!(
                    %execution_id,
                    code = error.code(),
                    %error,
                    "could not take over an execution that another build left behind"
                );
                RETRY_FAILED
            },
        };
        let at = Instant::now() + retry;
        waiting.add(&left, Retry { at, unless_due });
    }
}
