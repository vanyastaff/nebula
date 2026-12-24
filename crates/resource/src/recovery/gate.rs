//! The gate that keeps callers off a service that does not answer.
//!
//! Every registry row has one, unless its author opted out
//! ([`ResiliencePolicy::without_recovery_gate`](crate::rate_limit::ResiliencePolicy::without_recovery_gate)).
//! It hears how each provider call and each failed checkout of the row ended.
//! After [`failures`](RecoveryGateConfig::failures) of them in a row without an
//! answer it closes: callers wait, and one of them at a time tries the service
//! again, after a backoff that doubles up to
//! [`max_backoff`](RecoveryGateConfig::max_backoff). The first answer opens it.
//!
//! # State machine
//!
//! ```text
//!        failures in a row               backoff over
//! Idle ────────────────────▶ Failed ────────────────────▶ InProgress
//!  ▲                           ▲                              │
//!  │                           └────── the probe failed ──────┤
//!  └─────────────────── the service answered ─────────────────┘
//! ```
//!
//! A caller waits for a closed gate only for a moment ([`MAX_GATE_WAIT`]), so a
//! short outage delays it and a long one fails it at once, with the time of the
//! next try. A gate never gives up on a service: nobody would be there to
//! reset it.

use std::{
    num::NonZeroU32,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nebula_core::ResourceKey;
use nebula_eventbus::EventBus;
use tokio::sync::Notify;

use crate::{
    deadline::{UNBOUNDED_HORIZON, deadline_after},
    events::ResourceEvent,
    metrics::ResourceOpsMetrics,
};

/// Longest time a caller waits for a closed gate, within its own deadline.
///
/// Long enough to sit out a restart of the service, and short enough that the
/// callers of a dead one do not take up the places of others.
pub const MAX_GATE_WAIT: Duration = Duration::from_secs(10);

/// Silence shorter than this says nothing about the service when it is the
/// caller's own deadline that ended the call: it may only be slow.
pub(crate) const MIN_SILENCE: Duration = Duration::from_secs(5);

/// What a caller refused by a closed gate is told, on the record of its node
/// too.
pub(crate) const PAUSED: &str = "the service does not answer; calls to it are paused until it does";

/// Where a gate reports its transitions: [`ResourceEvent::RecoveryGateChanged`]
/// for each, and a count of the pauses. Attached once by the manager at
/// registration time (see [`RecoveryGate::report_to`]).
#[derive(Debug)]
pub(crate) struct GateReports {
    pub(crate) bus: Arc<EventBus<ResourceEvent>>,
    pub(crate) key: ResourceKey,
    pub(crate) metrics: Option<ResourceOpsMetrics>,
}

impl GateReports {
    fn count_pause(&self, started: bool) {
        if let Some(metrics) = &self.metrics {
            metrics.record_pause(started);
        }
    }
}

/// Returns a short, redacted label for a gate state — used as the `state`
/// field of [`ResourceEvent::RecoveryGateChanged`].
///
/// **Redaction contract:** the label intentionally omits the human-readable
/// failure message (it can echo upstream service text); only the variant
/// shape + attempt counter cross the event boundary.
fn gate_state_label(state: &GateState) -> String {
    match state {
        GateState::Idle => "idle".to_string(),
        GateState::InProgress { attempt } => format!("in_progress(attempt={attempt})"),
        GateState::Failed { attempt, .. } => format!("failed(attempt={attempt})"),
    }
}

/// Current state of a [`RecoveryGate`].
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum GateState {
    /// Open: the service is presumed healthy, and nobody is held back.
    Idle,
    /// Closed while one caller tries the service.
    InProgress {
        /// Which attempt number this is (1-based).
        attempt: u32,
    },
    /// Closed: the last attempt failed, the next may begin at `retry_at`.
    Failed {
        /// Human-readable failure reason.
        message: String,
        /// Earliest instant a new attempt may begin.
        retry_at: Instant,
        /// How many attempts have been made so far.
        attempt: u32,
    },
}

/// Configuration for a [`RecoveryGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryGateConfig {
    /// Failures in a row, without an answer of the service between them, that
    /// close the gate.
    pub failures: NonZeroU32,
    /// How long the gate stays closed first (doubled each attempt).
    pub base_backoff: Duration,
    /// Longest time between two attempts. Not longer than [`MAX_GATE_WAIT`],
    /// a caller that comes when the service is back waits for the attempt that
    /// finds out. Longer, it may be refused once more.
    pub max_backoff: Duration,
}

impl RecoveryGateConfig {
    /// Five failures, then one second up to [`MAX_GATE_WAIT`].
    pub const DEFAULT: Self = Self {
        failures: NonZeroU32::new(5).unwrap(),
        base_backoff: Duration::from_secs(1),
        max_backoff: MAX_GATE_WAIT,
    };
}

impl Default for RecoveryGateConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Outcome of [`RecoveryGate::try_begin`] when the caller cannot proceed.
#[derive(Debug)]
#[non_exhaustive]
pub enum TryBeginError {
    /// Another caller is already trying the service.
    AlreadyInProgress {
        /// Which attempt number that is (1-based).
        attempt: u32,
    },
    /// The gate is in [`GateState::Failed`] and the backoff has not expired.
    RetryLater {
        /// When the next attempt is allowed.
        retry_at: Instant,
    },
}

/// RAII ticket granting exclusive recovery rights.
///
/// If dropped without calling [`resolve`](RecoveryTicket::resolve) or
/// [`fail_transient`](RecoveryTicket::fail_transient), the gate automatically
/// transitions to [`GateState::Failed`] with a backoff.
#[must_use = "dropping a RecoveryTicket without resolve/fail triggers auto-fail"]
pub struct RecoveryTicket {
    gate: Arc<Inner>,
    /// Which ticket of the gate this is: a gate that was reset meanwhile no
    /// longer knows it.
    number: u64,
    attempt: u32,
    /// What failed before this attempt.
    previous: Arc<str>,
}

impl std::fmt::Debug for RecoveryTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecoveryTicket")
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

impl RecoveryTicket {
    /// Marks the recovery as successful, returning the gate to
    /// [`GateState::Idle`] and waking all waiters.
    pub fn resolve(self) {
        self.gate.end(self.number, End::Answered);
    }

    /// Marks the recovery as failed with exponential backoff.
    ///
    /// The imposed delay is the jittered nominal backoff — uniform in
    /// `[backoff/2, backoff]` (equal jitter, spread `0.5`, internal
    /// `EQUAL_JITTER_SPREAD`), so a fleet of gates failing at the same
    /// instant does not re-line up on the same retry tick.
    pub fn fail_transient(self, message: impl Into<String>) {
        self.gate.end(self.number, End::Failed(&message.into()));
    }

    /// Gives the attempt back untried: whoever comes next may take it at once.
    fn give_back(self) {
        self.gate.end(self.number, End::Untried(&self.previous));
    }

    /// Returns the current attempt number (1-based).
    pub fn attempt(&self) -> u32 {
        self.attempt
    }
}

impl Drop for RecoveryTicket {
    fn drop(&mut self) {
        // Nothing to do for a ticket that ended: the gate has moved on.
        self.gate.end(
            self.number,
            End::Failed("recovery ticket dropped without resolution"),
        );
    }
}

/// How the attempt of a ticket ended.
enum End<'a> {
    Answered,
    Failed(&'a str),
    /// Not made; what failed before it still stands.
    Untried(&'a Arc<str>),
}

/// What the end of one provider call says about the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Health {
    /// It answered, whatever the answer was.
    Answered,
    /// It did not answer, for the reason given.
    Down(&'static str),
    /// The call was made, and nobody said how it went.
    Unknown,
}

/// One caller that a gate let through, until its call has ended.
///
/// Dropped unsettled, it says nothing about the service: the call was not made,
/// or was given up early. If it held the attempt of a closed gate, that goes
/// back for the next caller.
#[must_use = "settle the pass with how the call ended"]
pub(crate) struct Pass {
    /// `None` for a row without a gate.
    gate: Option<Arc<Inner>>,
    started: Instant,
    /// Boxed: a unit carries its pass across every wait, and few hold a ticket.
    ticket: Option<Box<RecoveryTicket>>,
}

impl Pass {
    fn new(gate: Option<Arc<Inner>>, ticket: Option<RecoveryTicket>) -> Self {
        Self {
            gate,
            started: now(),
            ticket: ticket.map(Box::new),
        }
    }

    /// The pass of a row without a gate.
    pub(crate) fn ungated() -> Self {
        Self::new(None, None)
    }

    /// The attempt this caller makes for everybody, if the gate is closed: its
    /// number, how long the gate stays closed if it fails, and what failed
    /// before.
    pub(crate) fn probe(&self) -> Option<(u32, Duration, &str)> {
        let (gate, ticket) = (self.gate.as_ref()?, self.ticket.as_ref()?);
        Some((
            ticket.attempt,
            gate.config.nominal_backoff(ticket.attempt),
            &ticket.previous,
        ))
    }

    /// Whether this caller makes the attempt for everybody.
    pub(crate) fn tries(&self) -> bool {
        self.ticket.is_some()
    }

    /// Whether the attempt this caller makes for everybody has to run on an
    /// instance built for it.
    ///
    /// Every other attempt does, beginning with the first. The instances from
    /// before the outage may all be dead, and each would cost one more backoff.
    /// But a service may also refuse new connections while the ones it has
    /// work, so the attempt after that takes what there is.
    pub(crate) fn wants_new_instance(&self) -> bool {
        self.ticket
            .as_ref()
            .is_some_and(|ticket| ticket.attempt.is_multiple_of(2))
    }

    /// Whether the caller may still go on: the gate did not close while it
    /// waited for something else, or it holds the attempt.
    pub(crate) fn holds(&self) -> bool {
        self.tries() || self.gate.as_ref().is_none_or(|gate| gate.is_open())
    }

    /// The call begins at `now`.
    pub(crate) fn start(&mut self, now: Instant) {
        self.started = now;
    }

    /// The call ended as `health` says.
    pub(crate) fn settle(mut self, health: Health) {
        match health {
            Health::Down(message) => self.fail(message),
            Health::Answered => self.answered(),
            // Nobody can tell whether the service was reached: a closed gate
            // opens, or the callers of a resource that never says more would
            // go one at a time for good.
            Health::Unknown => {
                if let Some(ticket) = self.ticket.take() {
                    ticket.resolve();
                }
            },
        }
    }

    /// The service did not answer.
    pub(crate) fn fail(mut self, message: &str) {
        match (self.ticket.take(), &self.gate) {
            (Some(ticket), _) => ticket.fail_transient(message),
            (None, Some(gate)) => gate.failed(self.started, message),
            (None, None) => {},
        }
    }

    fn answered(&mut self) {
        match (self.ticket.take(), &self.gate) {
            (Some(ticket), _) => ticket.resolve(),
            (None, Some(gate)) => gate.answered(),
            (None, None) => {},
        }
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket.take() {
            ticket.give_back();
        }
    }
}

impl std::fmt::Debug for Pass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pass")
            .field("gated", &self.gate.is_some())
            .field("ticket", &self.ticket)
            .finish_non_exhaustive()
    }
}

/// The phase of a gate.
enum Phase {
    Open,
    Closed {
        retry_at: Instant,
        attempt: u32,
        message: Arc<str>,
    },
    Probing {
        attempt: u32,
        /// The number of the ticket that may end it.
        ticket: u64,
    },
}

impl Phase {
    fn state(&self) -> GateState {
        match self {
            Self::Open => GateState::Idle,
            Self::Closed {
                retry_at,
                attempt,
                message,
            } => GateState::Failed {
                message: message.to_string(),
                retry_at: *retry_at,
                attempt: *attempt,
            },
            Self::Probing { attempt, .. } => GateState::InProgress { attempt: *attempt },
        }
    }
}

struct Core {
    phase: Phase,
    /// Failures since the last answer, while the gate is open.
    failures: u32,
    /// When the gate opened last. What a call that began before then says is
    /// about the outage that is over.
    opened_at: Option<Instant>,
    /// Tickets given out so far.
    tickets: u64,
}

/// Shared interior of [`RecoveryGate`].
struct Inner {
    core: Mutex<Core>,
    /// The gate is open and has no failure to count, so an answer has nothing
    /// to change: the path of every call of a healthy service.
    calm: AtomicBool,
    changed: Notify,
    config: RecoveryGateConfig,
    /// Attached once via [`RecoveryGate::report_to`]. `OnceLock` so the gate
    /// can be constructed before its owning manager (engine registrar, scoped
    /// registries) and wired up later without disturbing live waiters.
    reports: OnceLock<GateReports>,
}

impl Inner {
    fn core(&self) -> MutexGuard<'_, Core> {
        self.core.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_open(&self) -> bool {
        self.calm.load(Ordering::Acquire) || matches!(self.core().phase, Phase::Open)
    }

    /// Moves to `next`, tells the subscribers and wakes the waiters.
    ///
    /// Published under the lock, so events arrive in the order of the states
    /// and a subscriber that reads the gate never sees an older one.
    fn enter(&self, core: &mut Core, next: Phase) {
        let opens = matches!(next, Phase::Open);
        if opens {
            core.failures = 0;
            core.opened_at = Some(now());
        }
        self.calm.store(opens, Ordering::Release);
        let was_open = matches!(core.phase, Phase::Open);
        core.phase = next;
        if let Some(reports) = self.reports.get() {
            if was_open != opens {
                reports.count_pause(was_open);
            }
            let _ = reports.bus.emit(ResourceEvent::RecoveryGateChanged {
                key: reports.key.clone(),
                state: gate_state_label(&core.phase.state()),
            });
        }
        self.changed.notify_waiters();
    }

    /// Ends the attempt of ticket `number`, if it is still the current one.
    fn end(&self, number: u64, end: End<'_>) {
        let mut core = self.core();
        let attempt = match core.phase {
            Phase::Probing { attempt, ticket } if ticket == number => attempt,
            _ => return,
        };
        match end {
            End::Answered => {
                self.enter(&mut core, Phase::Open);
                drop(core);
                tracing::info!(
                    resource.key = self.key(),
                    attempt,
                    "the service answers again; calls go on"
                );
            },
            End::Failed(message) => self.close(&mut core, attempt, message),
            End::Untried(previous) => self.enter(
                &mut core,
                Phase::Closed {
                    retry_at: now(),
                    attempt: attempt.saturating_sub(1).max(1),
                    message: Arc::clone(previous),
                },
            ),
        }
    }

    /// The `attempt`-th try failed: closed until the next is due.
    fn close(&self, core: &mut Core, attempt: u32, message: &str) {
        let backoff =
            crate::jitter::apply_jitter(self.config.nominal_backoff(attempt), EQUAL_JITTER_SPREAD);
        self.enter(
            core,
            Phase::Closed {
                retry_at: deadline_after(now(), backoff, UNBOUNDED_HORIZON),
                attempt,
                message: message.into(),
            },
        );
    }

    /// A call that began at `started` got no answer.
    fn failed(&self, started: Instant, message: &str) {
        let mut core = self.core();
        let stale = core.opened_at.is_some_and(|opened| started < opened);
        if stale || !matches!(core.phase, Phase::Open) {
            return;
        }
        self.calm.store(false, Ordering::Release);
        core.failures = core.failures.saturating_add(1);
        if core.failures < self.config.failures.get() {
            return;
        }
        self.close(&mut core, 1, message);
        drop(core);
        tracing::warn!(
            resource.key = self.key(),
            failures = self.config.failures,
            "the service does not answer; calls wait while one at a time tries it"
        );
    }

    /// A call was answered.
    fn answered(&self) {
        if self.calm.load(Ordering::Acquire) {
            return;
        }
        let mut core = self.core();
        // A closed gate opens through its attempt only: an answer to a call
        // from before says little about the next one.
        if matches!(core.phase, Phase::Open) {
            core.failures = 0;
            self.calm.store(true, Ordering::Release);
        }
    }

    fn key(&self) -> &str {
        self.reports
            .get()
            .map_or("", |reports| reports.key.as_str())
    }
}

impl Drop for Inner {
    /// A resource that is gone holds nothing back, so its pause is over.
    fn drop(&mut self) {
        if let Some(reports) = self.reports.get()
            && !matches!(self.core().phase, Phase::Open)
        {
            reports.count_pause(false);
        }
    }
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inner")
            .field("state", &self.core().phase.state())
            .field("config", &self.config)
            .field("reports_wired", &self.reports.get().is_some())
            .finish_non_exhaustive()
    }
}

/// Keeps callers off a service that does not answer; see the
/// [module docs](self).
///
/// # Examples
///
/// ```
/// use nebula_resource::recovery::{RecoveryGate, RecoveryGateConfig};
///
/// let gate = RecoveryGate::new(RecoveryGateConfig::default());
///
/// // First caller wins the ticket
/// match gate.try_begin() {
///     Ok(ticket) => ticket.resolve(),
///     Err(_) => unreachable!("gate starts idle"),
/// }
/// ```
#[derive(Debug, Clone)]
pub struct RecoveryGate {
    inner: Arc<Inner>,
}

impl RecoveryGate {
    /// Creates a new gate in [`GateState::Idle`].
    pub fn new(config: RecoveryGateConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                core: Mutex::new(Core {
                    phase: Phase::Open,
                    failures: 0,
                    opened_at: None,
                    tickets: 0,
                }),
                calm: AtomicBool::new(true),
                changed: Notify::new(),
                config,
                reports: OnceLock::new(),
            }),
        }
    }

    /// The configuration the gate was built with.
    #[must_use]
    pub fn config(&self) -> RecoveryGateConfig {
        self.inner.config
    }

    /// Reports subsequent state transitions as
    /// [`ResourceEvent::RecoveryGateChanged`] and counts the pauses. Wired by
    /// [`Manager::register`](crate::Manager::register) at registration
    /// time; not part of the public crate surface — the
    /// `Arc<EventBus<ResourceEvent>>` is an internal transport detail the
    /// manager owns.
    ///
    /// **Idempotent** — the first call wins; subsequent calls silently
    /// no-op so a gate handed to multiple registries does not flip
    /// subscribers mid-flight.
    ///
    /// **A shared gate reports under one key.** Resources on one backend may
    /// share a gate; every transition then carries the key of the resource
    /// registered first.
    pub(crate) fn report_to(&self, reports: GateReports) {
        let core = self.inner.core();
        // OnceLock::set returns Err on second call — we treat that as
        // a no-op rather than a programming error, since the manager
        // may re-register a resource that already had a gate wired.
        if self.inner.reports.set(reports).is_ok()
            && !matches!(core.phase, Phase::Open)
            && let Some(reports) = self.inner.reports.get()
        {
            reports.count_pause(true);
        }
    }

    /// Attempts to begin a recovery.
    ///
    /// Callers of a resource never do this themselves: the manager begins one
    /// for them. It is here for a host that learns of an outage elsewhere.
    ///
    /// # Errors
    ///
    /// Returns [`TryBeginError::AlreadyInProgress`] if another caller already
    /// holds the ticket, and [`TryBeginError::RetryLater`] if the backoff has
    /// not expired.
    pub fn try_begin(&self) -> Result<RecoveryTicket, TryBeginError> {
        self.begin(&mut self.inner.core())
    }

    fn begin(&self, core: &mut Core) -> Result<RecoveryTicket, TryBeginError> {
        let (attempt, previous) = match &core.phase {
            Phase::Open => (1, Arc::from("")),
            Phase::Closed {
                retry_at,
                attempt,
                message,
            } => {
                if now() < *retry_at {
                    return Err(TryBeginError::RetryLater {
                        retry_at: *retry_at,
                    });
                }
                (attempt.saturating_add(1), Arc::clone(message))
            },
            Phase::Probing { attempt, .. } => {
                return Err(TryBeginError::AlreadyInProgress { attempt: *attempt });
            },
        };
        core.tickets += 1;
        let number = core.tickets;
        let probing = Phase::Probing {
            attempt,
            ticket: number,
        };
        self.inner.enter(core, probing);
        Ok(RecoveryTicket {
            gate: Arc::clone(&self.inner),
            number,
            attempt,
            previous,
        })
    }

    /// Lets a caller through at once, or says what it has to wait for.
    pub(crate) fn try_pass(&self) -> Result<Pass, TryBeginError> {
        let ticket = if self.inner.calm.load(Ordering::Acquire) {
            None
        } else {
            let mut core = self.inner.core();
            match core.phase {
                Phase::Open => None,
                Phase::Closed { .. } | Phase::Probing { .. } => Some(self.begin(&mut core)?),
            }
        };
        Ok(Pass::new(Some(Arc::clone(&self.inner)), ticket))
    }

    /// Lets a caller through when the gate is open or its turn to try has
    /// come, waiting for that at most [`MAX_GATE_WAIT`] and never past `deadline`.
    ///
    /// # Errors
    ///
    /// When to come back, if the gate stays closed for longer.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives nothing up: it holds no attempt.
    pub(crate) async fn pass(&self, deadline: Option<Instant>) -> Result<Pass, Duration> {
        if let Ok(pass) = self.try_pass() {
            return Ok(pass);
        }
        let limit = now() + MAX_GATE_WAIT;
        let limit = deadline.map_or(limit, |deadline| deadline.min(limit));
        loop {
            // Created before the state is read: `notify_waiters` reaches a
            // future that exists, polled or not, so no change is missed.
            let changed = self.inner.changed.notified();
            let (wake_at, retry_after) = match self.try_pass() {
                Ok(pass) => return Ok(pass),
                Err(TryBeginError::RetryLater { retry_at }) => {
                    (retry_at, retry_at.saturating_duration_since(now()))
                },
                // The next try after the one under way, should that fail.
                Err(TryBeginError::AlreadyInProgress { attempt }) => {
                    (limit, self.inner.config.nominal_backoff(attempt))
                },
            };
            if wake_at > limit || limit <= now() {
                return Err(retry_after);
            }
            tokio::select! {
                () = changed => {},
                () = tokio::time::sleep_until(wake_at.into()) => {},
            }
        }
    }

    /// Whether callers go through.
    pub(crate) fn is_open(&self) -> bool {
        self.inner.is_open()
    }

    /// Returns a snapshot of the current gate state.
    #[must_use]
    pub fn state(&self) -> GateState {
        self.inner.core().phase.state()
    }

    /// Opens the gate: what is known of the service no longer holds, as after
    /// a change of the address.
    pub fn reset(&self) {
        let mut core = self.inner.core();
        if matches!(core.phase, Phase::Open) && core.failures == 0 {
            return;
        }
        self.inner.enter(&mut core, Phase::Open);
    }
}

/// The time every deadline of a gate is measured in: that of the runtime, so a
/// test can move it.
fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

impl RecoveryGateConfig {
    /// How long the gate stays closed after the `attempt`-th failure (1-based)
    /// before jitter: `base * 2^(attempt - 1)`, at most `max_backoff`.
    pub(crate) fn nominal_backoff(&self, attempt: u32) -> Duration {
        compute_backoff(self.base_backoff, self.max_backoff, attempt)
    }
}

/// Computes exponential backoff: `base * 2^(attempt - 1)`, at most `cap`.
///
/// Computed in `u128` nanoseconds so a sub-millisecond `base` still
/// escalates (instead of truncating to a zero delay) and no `base`/`attempt`
/// combination can wrap below the cap. A zero `base` stays zero.
fn compute_backoff(base: Duration, cap: Duration, attempt: u32) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let backoff = 1u128
        .checked_shl(attempt.saturating_sub(1))
        .and_then(|multiplier| base.as_nanos().checked_mul(multiplier))
        .and_then(|nanos| u64::try_from(nanos).ok())
        .map_or(cap, Duration::from_nanos);
    backoff.min(cap)
}

/// Spread of the equal-jitter band below `nominal`, passed to
/// [`crate::jitter::apply_jitter`] at every call site in this module —
/// `0.5` means `[nominal/2, nominal]` ("equal jitter"), the classic AWS
/// retry-jitter spread.
///
/// Without jitter, a fleet of gates that failed at the same instant (one
/// dead backend behind many resources, a cold-start stampede) all expire
/// their `retry_at` on the same tick and re-probe in lockstep — the exact
/// herd the gate exists to prevent, just phase-shifted. Keeping at least
/// half the nominal delay preserves the exponential-escalation contract
/// (`retry_at` never lands before `nominal/2`, never after `nominal`, so the
/// cap still holds). See [`crate::jitter::apply_jitter`] for
/// the shared algorithm, entropy source, and zero-nominal edge case — its
/// other consumer is the pool reaper's much smaller `max_lifetime`
/// attenuation, which is *why* the spread is a parameter there rather than
/// hardcoded into the helper.
const EQUAL_JITTER_SPREAD: f64 = 0.5;

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;
