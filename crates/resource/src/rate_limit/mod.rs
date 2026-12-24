//! Per-resource rate limiting, declared by the resource author.
//!
//! A provider's limit is known to whoever wrote the integration, so the
//! [`Provider`](crate::Provider) declares a [`ResiliencePolicy`]; a stored
//! row may only *override* it within the bounds the policy allows
//! ([`Override`]). The limit itself is a
//! [GCRA](nebula_resilience::rate_limiter::gcra) enforced through a
//! [`LimitStore`](nebula_resilience::rate_limiter::gcra::LimitStore) keyed by
//! a [`LimitKey`]: two rows with the same key share one quota, which is how
//! several resources on one provider account stay within that account's
//! limit.
//!
//! Every row has a [`ResourceLimiter`]. Until a handle of the row is used,
//! it is consumed once per acquire; once the managed call facade
//! ([`crate::call`]) serves the row, every granted provider attempt books its
//! declared [`Cost`](crate::call::Cost) through
//! [`OperationCx::call`](crate::call::OperationCx::call) and an acquire only
//! honours pauses (see [`RateLimitProfile`]). Action code never sees the
//! limit.
//!
//! A call that returns
//! [`OperationError::throttled`](crate::call::OperationError::throttled)
//! reports the provider's "slow down": every caller of the quota then pauses
//! for the provider's `retry_after` (capped at the policy's `max_penalty`),
//! or for an exponential backoff when it named no time;
//! [`throttled_key`](crate::call::OperationError::throttled_key) pauses only
//! the key the call booked. Calls of a busy or paused key wait in line for that
//! key and book the account only when it is about to be free, so they never
//! hold back the account's other calls. A resource that declares no rate pays nothing for
//! this: its limiter paces nothing and only honours pauses.
//!
//! When the limit is exhausted the caller waits for its slot, never past its
//! deadline: beyond it the caller gets
//! [`ErrorKind::Exhausted`](crate::ErrorKind::Exhausted) with a
//! `retry_after` at once and nothing is consumed. A limit is local policy,
//! not backend health, so a denial never trips a
//! [`RecoveryGate`](crate::RecoveryGate); an unreachable shared store fails
//! closed as [`ErrorKind::Backpressure`](crate::ErrorKind::Backpressure).
//! That gate has its settings in the same [`ResiliencePolicy`]: the author of a
//! resource says there how much silence of the service pauses its calls.
//!
//! Lifecycle events are published on *transitions* only —
//! [`RateLimitEngaged`](crate::ResourceEvent::RateLimitEngaged),
//! [`RateLimitCleared`](crate::ResourceEvent::RateLimitCleared),
//! [`RateLimitPenalized`](crate::ResourceEvent::RateLimitPenalized),
//! [`RateLimitStoreUnavailable`](crate::ResourceEvent::RateLimitStoreUnavailable)
//! — never per call, so a saturated limiter cannot flood the bounded event
//! bus. They carry the resource key only, never limit keys.

use std::{
    fmt::{self, Write as _},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nebula_core::ResourceKey;
use nebula_eventbus::EventBus;
pub use nebula_resilience::rate_limiter::gcra::{
    Denied, ErasedLimitStore, Grant, LimitKey, LimitStoreError, MemoryLimitStore, Rate, RateConfig,
    ReserveRequest,
};
use nebula_schema::Schema;
use serde::{Deserialize, Serialize};

use sha2::{Digest as _, Sha256};

use crate::{error::Error, events::ResourceEvent, recovery::RecoveryGateConfig};

mod key_lines;

use key_lines::{KeyLines, Place, is_news, tat_before};

/// Default cap on how long one provider `Retry-After` may block a key.
pub const DEFAULT_MAX_PENALTY: Duration = Duration::from_mins(5);

/// Where a limit's state lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum LimitScope {
    /// Shared by every worker process: a provider's quota is per account, not
    /// per process. Falls back to [`Process`](Self::Process), with a warning,
    /// until the manager is given a shared store.
    #[default]
    Cluster,
    /// This process only: for protecting local capacity.
    Process,
}

/// What a stored row may change about the declared limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Override {
    /// Nothing: the declared limit is enforced as is.
    Fixed,
    /// Only slower: a longer interval and no larger burst. With no declared
    /// limit, any limit is a tightening.
    #[default]
    TightenOnly,
    /// Anything up to this ceiling, e.g. a provider's higher paid tier.
    UpTo(Rate),
}

/// The resilience behaviour a resource author declares for their resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResiliencePolicy {
    rate: Option<Rate>,
    keyed: Vec<(&'static str, Rate)>,
    scope: LimitScope,
    overrides: Override,
    max_penalty: Duration,
    account_slots: Vec<&'static str>,
    recovery: Option<RecoveryGateConfig>,
}

impl Default for ResiliencePolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl ResiliencePolicy {
    /// No declared limit; rows may add one ([`Override::TightenOnly`]). A row
    /// stops calling a service that does not answer
    /// ([`RecoveryGateConfig::DEFAULT`]).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            rate: None,
            keyed: Vec::new(),
            scope: LimitScope::Cluster,
            overrides: Override::TightenOnly,
            max_penalty: DEFAULT_MAX_PENALTY,
            account_slots: Vec::new(),
            recovery: Some(RecoveryGateConfig::DEFAULT),
        }
    }

    /// Declares the provider's limit.
    #[must_use]
    pub const fn rate(mut self, rate: Rate) -> Self {
        self.rate = Some(rate);
        self
    }

    /// Declares a limit per value of `dimension` — a provider's "one message
    /// per second per chat" — on top of the account limit.
    ///
    /// Calls opt in by naming the value
    /// ([`Cost::keyed`](crate::call::Cost::keyed),
    /// [`ResourceLimiter::ready_for`]); only the call
    /// knows which chat or recipient it addresses. Values are hashed before
    /// they reach a limit store. Declaring a dimension again replaces it.
    #[must_use]
    pub fn keyed(mut self, dimension: &'static str, rate: Rate) -> Self {
        self.keyed.retain(|(declared, _)| *declared != dimension);
        self.keyed.push((dimension, rate));
        self
    }

    /// Names the credential slot that identifies the provider account the
    /// limit belongs to; may be called for several slots.
    ///
    /// Rows bound to the same credentials share one account quota. By
    /// default every bound credential counts, which splits the quota when
    /// rows share the account credential but differ in an auxiliary one (a
    /// TLS or signing credential). Declaring the account slots keys the
    /// quota by those alone.
    #[must_use]
    pub fn account_credential(mut self, slot: &'static str) -> Self {
        if !self.account_slots.contains(&slot) {
            self.account_slots.push(slot);
        }
        self
    }

    /// The credential slots that identify the provider account; empty when
    /// every bound credential does.
    #[must_use]
    pub fn account_slots(&self) -> &[&'static str] {
        &self.account_slots
    }

    /// The declared per-key limits, by dimension.
    #[must_use]
    pub fn keyed_rates(&self) -> &[(&'static str, Rate)] {
        &self.keyed
    }

    /// Chooses where the limit's state lives (default: cluster-wide).
    #[must_use]
    pub const fn scope(mut self, scope: LimitScope) -> Self {
        self.scope = scope;
        self
    }

    /// Chooses what stored rows may override (default: tighten only).
    #[must_use]
    pub const fn overrides(mut self, overrides: Override) -> Self {
        self.overrides = overrides;
        self
    }

    /// Caps how long one provider `Retry-After` may block the limit.
    #[must_use]
    pub const fn max_penalty(mut self, max_penalty: Duration) -> Self {
        self.max_penalty = max_penalty;
        self
    }

    /// Chooses when a row stops calling a service that does not answer, and how
    /// often it tries again (default: [`RecoveryGateConfig::DEFAULT`]).
    #[must_use]
    pub const fn recovery_gate(mut self, config: RecoveryGateConfig) -> Self {
        self.recovery = Some(config);
        self
    }

    /// Lets every call through, however the last ones ended: for a resource
    /// that reaches many services, where the silence of one says nothing about
    /// the next.
    #[must_use]
    pub const fn without_recovery_gate(mut self) -> Self {
        self.recovery = None;
        self
    }

    /// How a row's own [`RecoveryGate`](crate::RecoveryGate) is set up; `None`
    /// for a resource without one.
    #[must_use]
    pub const fn recovery_config(&self) -> Option<RecoveryGateConfig> {
        self.recovery
    }

    /// The declared limit, if any.
    #[must_use]
    pub const fn declared_rate(&self) -> Option<Rate> {
        self.rate
    }

    /// Where the limit's state lives.
    #[must_use]
    pub const fn limit_scope(&self) -> LimitScope {
        self.scope
    }

    /// The longest one provider `Retry-After` may block the limit.
    #[must_use]
    pub const fn penalty_cap(&self) -> Duration {
        self.max_penalty
    }

    /// The limit to enforce once `requested` is applied.
    ///
    /// # Errors
    ///
    /// A permanent [`Error`] when the override is not allowed: any override
    /// under [`Override::Fixed`], a looser one under
    /// [`Override::TightenOnly`], one above the ceiling under
    /// [`Override::UpTo`].
    pub fn effective_rate(&self, requested: Option<Rate>) -> Result<Option<Rate>, Error> {
        let Some(requested) = requested else {
            return Ok(self.rate);
        };
        self.check_override(self.rate, requested)
            .map_err(|rule| Error::permanent(format!("resilience_override.rate: {rule}")))?;
        Ok(Some(requested))
    }

    /// The per-key limits to enforce once `requested` overrides are applied,
    /// by dimension.
    ///
    /// Only declared dimensions exist: an override cannot invent one, since
    /// no call would name it. Each override obeys the same [`Override`] rule
    /// as the account rate, against its own declared rate; a dimension's
    /// [`UpTo`](Override::UpTo) ceiling is its declared rate.
    ///
    /// # Errors
    ///
    /// A permanent [`Error`] for an undeclared dimension or an override the
    /// policy does not allow. Messages never restate the dimension name, which
    /// is operator input.
    pub fn effective_keyed(
        &self,
        requested: &[(String, Rate)],
    ) -> Result<Vec<(&'static str, Rate)>, Error> {
        let undeclared = requested
            .iter()
            .any(|(name, _)| !self.keyed.iter().any(|(declared, _)| declared == name));
        if undeclared {
            return Err(Error::permanent(
                "resilience_override.keyed: names a dimension this resource does not declare",
            ));
        }
        self.keyed
            .iter()
            .map(|(dimension, declared)| {
                let Some((_, rate)) = requested.iter().find(|(name, _)| name == dimension) else {
                    return Ok((*dimension, *declared));
                };
                let ceiling = match self.overrides {
                    Override::UpTo(_) => Override::UpTo(*declared),
                    other => other,
                };
                Self::check_rule(ceiling, Some(*declared), *rate)
                    .map(|()| (*dimension, *rate))
                    .map_err(|rule| Error::permanent(format!("resilience_override.keyed: {rule}")))
            })
            .collect()
    }

    fn check_override(&self, declared: Option<Rate>, requested: Rate) -> Result<(), &'static str> {
        Self::check_rule(self.overrides, declared, requested)
    }

    /// Why `requested` may not replace `declared` under `rule`. The reasons
    /// name the rule, never the values: they reach API clients verbatim.
    fn check_rule(
        rule: Override,
        declared: Option<Rate>,
        requested: Rate,
    ) -> Result<(), &'static str> {
        let refusal = match (rule, declared) {
            (Override::Fixed, _) => Some("this resource does not allow overriding it"),
            (Override::TightenOnly, None) => None,
            (Override::TightenOnly, Some(declared)) => (!requested.is_no_looser_than(&declared))
                .then_some(
                    "may only be slower than the resource's declared rate, with no larger burst",
                ),
            (Override::UpTo(ceiling), _) => {
                (!requested.is_no_looser_than(&ceiling)).then_some("exceeds the resource's ceiling")
            },
        };
        refusal.map_or(Ok(()), Err)
    }
}

/// Operator form of a rate-limit override (the UI schema of
/// [`RateConfig`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct RateLimitSettings {
    /// Requests permitted per `period_ms`; at least 1.
    #[property(display(label = "Requests", description = "Permitted per period; at least 1"))]
    pub requests: u32,
    /// Window the requests are spread over, in milliseconds; positive.
    #[property(display(
        label = "Period (ms)",
        description = "Window the requests are spread over"
    ))]
    pub period_ms: u64,
    /// Requests allowed back to back after an idle spell; defaults to 1.
    #[property(display(
        label = "Burst",
        description = "Back-to-back requests after idling; default 1"
    ))]
    pub burst: Option<u32>,
}

impl RateLimitSettings {
    /// `requests` per `period_ms`, no burst.
    #[must_use]
    pub const fn new(requests: u32, period_ms: u64) -> Self {
        Self {
            requests,
            period_ms,
            burst: None,
        }
    }

    /// Allows `burst` requests back to back.
    #[must_use]
    pub const fn with_burst(mut self, burst: u32) -> Self {
        self.burst = Some(burst);
        self
    }

    /// The validated rate.
    ///
    /// # Errors
    ///
    /// A permanent [`Error`] for zero requests, period or burst, or an
    /// unrepresentable rate.
    pub fn to_rate(self) -> Result<Rate, Error> {
        let mut config = RateConfig::new(self.requests, self.period_ms);
        if let Some(burst) = self.burst {
            config = config.with_burst(burst);
        }
        Rate::try_from(config)
            .map_err(|error| Error::permanent(format!("invalid rate limit: {error}")))
    }
}

/// What an operator may change about a resource's resilience, stored on the
/// resource row (`resilience_override`) and bounded by the resource's
/// [`ResiliencePolicy`].
///
/// A document rather than a bare rate so later knobs (window quotas) extend
/// it without another column.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ResilienceOverride {
    /// Replaces the resource's declared rate, within its policy.
    pub rate: Option<RateLimitSettings>,
    /// Replaces declared per-key limits, one entry per dimension.
    #[property(input(default = []))]
    #[serde(default = "Vec::new")]
    pub keyed: Vec<KeyedOverride>,
}

/// An override of one declared per-key limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct KeyedOverride {
    /// The dimension the resource declares, e.g. `chat_id`.
    #[property(display(
        label = "Dimension",
        description = "Declared by the resource, e.g. chat_id"
    ))]
    pub dimension: String,
    /// The limit per value of that dimension.
    pub rate: RateLimitSettings,
}

impl ResilienceOverride {
    /// An override of the rate.
    #[must_use]
    pub const fn rate(rate: RateLimitSettings) -> Self {
        Self {
            rate: Some(rate),
            keyed: Vec::new(),
        }
    }

    /// Adds an override of the per-key limit of `dimension`.
    #[must_use]
    pub fn with_keyed(mut self, dimension: impl Into<String>, rate: RateLimitSettings) -> Self {
        self.keyed.push(KeyedOverride {
            dimension: dimension.into(),
            rate,
        });
        self
    }

    /// The per-key rates this override asks for, validated, by dimension.
    ///
    /// # Errors
    ///
    /// A permanent [`Error`] for a dimension named twice or a zero or
    /// unrepresentable rate.
    pub fn requested_keyed(&self) -> Result<Vec<(String, Rate)>, Error> {
        let mut rates: Vec<(String, Rate)> = Vec::with_capacity(self.keyed.len());
        for entry in &self.keyed {
            if rates.iter().any(|(name, _)| *name == entry.dimension) {
                return Err(Error::permanent(
                    "resilience_override.keyed: names a dimension more than once",
                ));
            }
            let rate = entry.rate.to_rate().map_err(|error| {
                Error::permanent(
                    "resilience_override.keyed.rate: requests, period_ms and burst must be \
                     positive and representable",
                )
                .with_source(error)
            })?;
            rates.push((entry.dimension.clone(), rate));
        }
        Ok(rates)
    }

    /// Parses the stored document (`None` or `null` = no override).
    ///
    /// # Errors
    ///
    /// A permanent [`Error`] naming the offending field for a malformed
    /// document or an invalid rate. Messages carry field paths, never the
    /// submitted values; the parser's own report is kept as the source.
    pub fn from_value(value: Option<&serde_json::Value>) -> Result<Self, Error> {
        match value {
            None | Some(serde_json::Value::Null) => Ok(Self::default()),
            Some(value) => Self::deserialize(value).map_err(|error| {
                Error::permanent(
                    "resilience_override: expected an object with an optional `rate` \
                     ({requests, period_ms, burst?}) and optional `keyed` \
                     ([{dimension, rate}])",
                )
                .with_source(error)
            }),
        }
    }

    /// The rate this override asks for, validated.
    ///
    /// # Errors
    ///
    /// A permanent [`Error`] for a zero or unrepresentable rate.
    pub fn requested_rate(&self) -> Result<Option<Rate>, Error> {
        self.rate
            .map(|settings| {
                settings.to_rate().map_err(|error| {
                    Error::permanent(
                        "resilience_override.rate: requests, period_ms and burst must be \
                         positive and representable",
                    )
                    .with_source(error)
                })
            })
            .transpose()
    }

    /// The rate to enforce under `policy` once this override is applied.
    ///
    /// # Errors
    ///
    /// As [`requested_rate`](Self::requested_rate), and a permanent
    /// [`Error`] when `policy` does not allow the override.
    pub fn apply(&self, policy: &ResiliencePolicy) -> Result<Option<Rate>, Error> {
        policy.effective_rate(self.requested_rate()?)
    }

    /// The per-key limits to enforce under `policy` once this override is
    /// applied, by dimension.
    ///
    /// # Errors
    ///
    /// As [`requested_keyed`](Self::requested_keyed), and a permanent
    /// [`Error`] for an undeclared dimension or an override `policy` does not
    /// allow.
    pub fn apply_keyed(
        &self,
        policy: &ResiliencePolicy,
    ) -> Result<Vec<(&'static str, Rate)>, Error> {
        policy.effective_keyed(&self.requested_keyed()?)
    }
}

/// Registration-time limit input for one row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RowLimit {
    /// Operator override of the declared rate, checked against the policy.
    pub rate: Option<Rate>,
    /// Operator overrides of declared per-key limits, by dimension, checked
    /// against the policy.
    pub keyed: Vec<(String, Rate)>,
    /// Quota the row draws on. Rows with equal keys share one limit (the
    /// engine keys stored rows by provider account). `None` keys the limit
    /// to this registry row alone.
    pub key: Option<LimitKey>,
}

impl RowLimit {
    /// An override of the declared rate.
    #[must_use]
    pub const fn rate(rate: Rate) -> Self {
        Self {
            rate: Some(rate),
            keyed: Vec::new(),
            key: None,
        }
    }

    /// Overrides the per-key limit of `dimension`.
    #[must_use]
    pub fn with_keyed(mut self, dimension: impl Into<String>, rate: Rate) -> Self {
        self.keyed.push((dimension.into(), rate));
        self
    }

    /// Shares the quota under `key`.
    #[must_use]
    pub fn with_key(mut self, key: LimitKey) -> Self {
        self.key = Some(key);
        self
    }
}

/// A limit store shared by every worker process, for
/// [`LimitScope::Cluster`] limits.
#[derive(Clone)]
pub struct SharedLimitStore(pub Arc<dyn ErasedLimitStore>);

impl fmt::Debug for SharedLimitStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SharedLimitStore")
    }
}

/// The GCRA quota a limiter draws on.
pub(crate) struct Quota {
    store: Arc<dyn ErasedLimitStore>,
    key: LimitKey,
    rate: Rate,
}

impl Quota {
    pub(crate) fn new(store: Arc<dyn ErasedLimitStore>, key: LimitKey, rate: Rate) -> Self {
        Self { store, key, rate }
    }
}

/// Per-key limits of a row ([`ResiliencePolicy::keyed`]), drawn from the
/// same store as its quota under keys derived from the row's limit key, so
/// they are shared exactly as widely as the quota and never across tenants.
pub(crate) struct KeyedLimits {
    store: Arc<dyn ErasedLimitStore>,
    base: LimitKey,
    rates: Vec<(&'static str, Rate)>,
}

impl KeyedLimits {
    pub(crate) fn new(
        store: Arc<dyn ErasedLimitStore>,
        base: LimitKey,
        rates: Vec<(&'static str, Rate)>,
    ) -> Self {
        Self { store, base, rates }
    }

    /// The limit key and rate of one value of `dimension`. The value is
    /// hashed: a chat id or an e-mail address never reaches a limit store.
    fn limit_for(&self, dimension: &str, value: &str) -> Result<(LimitKey, Rate), Error> {
        let Some((dimension, rate)) = self
            .rates
            .iter()
            .find(|(declared, _)| *declared == dimension)
        else {
            return Err(Error::permanent(format!(
                "rate limit: the resource declares no per-key limit named `{dimension}`"
            )));
        };
        let digest = Sha256::new()
            .chain_update(dimension.as_bytes())
            .chain_update([0])
            .chain_update(value.as_bytes())
            .finalize();
        let hash = digest[..16]
            .iter()
            .fold(String::with_capacity(32), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            });
        let key = LimitKey::new(format!("{}:k:{dimension}:{hash}", self.base.as_str())).map_err(
            |_| {
                Error::permanent(format!(
                    "rate limit: per-key limit `{dimension}` does not form a valid limit key"
                ))
            },
        )?;
        Ok((key, *rate))
    }
}

/// How a row's rate limit is enforced, as observed on its
/// [`ResourceLimiter`].
///
/// The profile is observed, not declared: a row reports
/// [`PerAttempt`](Self::PerAttempt) from the moment the managed call facade
/// first serves it — a [`Manager::handle`](crate::Manager::handle) of the
/// row — and keeps it for the row's life. Before that it reports
/// [`PerAcquire`](Self::PerAcquire) or [`PausesOnly`](Self::PausesOnly) by
/// whether it has a rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RateLimitProfile {
    /// No rate: an acquire only waits out a provider's pause, kept in this
    /// process. Nothing is paced.
    PausesOnly,
    /// Each acquire books one permit of the row's rate, so a lease is
    /// budgeted as one provider call however many calls it makes.
    PerAcquire,
    /// The managed call facade serves the row: every granted provider
    /// attempt books its declared cost, and acquires only honour pauses.
    PerAttempt,
}

impl RateLimitProfile {
    /// Stable lowercase name for logs and status views: `pauses_only`,
    /// `per_acquire` or `per_attempt`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PausesOnly => "pauses_only",
            Self::PerAcquire => "per_acquire",
            Self::PerAttempt => "per_attempt",
        }
    }
}

/// Where a limiter reports: the row's resource key and the manager's bus.
struct Reporter {
    resource_key: ResourceKey,
    events: Arc<EventBus<ResourceEvent>>,
}

/// The limit of one registry row.
///
/// Every row has one. With a rate (declared by the resource or set on the
/// row) it paces calls on the row's quota and records a provider's "slow
/// down" in the limit store, where every caller of the quota sees it. Without
/// a rate it paces nothing and only honours pauses, kept in this process: a
/// resource with no limit pays one uncontended lock per acquire.
pub struct ResourceLimiter {
    quota: Option<Quota>,
    keyed: Option<KeyedLimits>,
    max_penalty: Duration,
    reporter: Option<Reporter>,
    /// The latest account pause this process recorded. The only pause of a
    /// limiter without a quota; with a quota the store holds the pause for
    /// new bookings, and this lets callers already sleeping on an earlier
    /// booking honour it when they wake.
    paused_until: Mutex<Option<tokio::time::Instant>>,
    engaged: AtomicBool,
    /// Callers currently waiting for a slot; the limit clears when the last
    /// one's wait ends.
    waiters: AtomicUsize,
    store_down: AtomicBool,
    /// The run of refusals of the account quota.
    refusals: Mutex<RefusalRun>,
    /// The run of refusals of each key that has one.
    key_refusals: Mutex<std::collections::HashMap<LimitKey, RefusalRun>>,
    /// Callers of each per-key limit, in line for their turn to book.
    keys: KeyLines,
    /// End of the account's schedule as this process last booked it, on the
    /// store's clock: a key's slot that lies within it leaves no gap.
    account_booked_to: AtomicU64,
    /// Refunds running in the background (see [`release`](Self::release)).
    refunds: Arc<AtomicUsize>,
    /// Set once the managed call facade serves the row: its granted attempts
    /// book the quota at their declared cost, so an acquire only honours
    /// pauses (see [`ready_to_acquire`](Self::ready_to_acquire)).
    per_attempt: AtomicBool,
}

/// What a caller does once its wait is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admission {
    /// Its slot has come and nothing holds it back.
    Proceed,
    /// It waited out a pause past its slot: it books again.
    Rebook,
}

/// Bound on refunds one limiter runs in the background at once; past it a
/// slot given up lapses unused, which errs on sending less.
const MAX_PENDING_REFUNDS: usize = 32;

/// How long one background refund may take before it is abandoned.
const REFUND_BUDGET: Duration = Duration::from_secs(5);

/// How long recording a provider refusal in the shared store may hold the
/// call that reported it. The local pause is in place before the store is
/// asked and outlives an abandoned write, so past the budget the call returns
/// its own outcome and the pause still holds on this process.
const REPORT_BUDGET: Duration = Duration::from_secs(5);

/// A pause that moves the end of the one in place by no more than this is not
/// worth an event: calls refused together each name nearly the same time.
const PAUSE_EVENT_SLACK: Duration = Duration::from_secs(1);

/// Bound on the keys whose refusal runs are remembered; past it the key
/// refused longest ago is forgotten, so its next refusal backs off from
/// the start again.
const MAX_KEY_REFUSAL_RUNS: usize = 4_096;

/// Keeps a key's pause in this process when dropped unconfirmed: the
/// store write may have failed or been cancelled, and then only this
/// process knows the pause.
struct KeepUnlessConfirmed<'a> {
    limiter: &'a ResourceLimiter,
    key: &'a LimitKey,
    block: Duration,
    confirmed: bool,
}

impl Drop for KeepUnlessConfirmed<'_> {
    fn drop(&mut self) {
        if !self.confirmed {
            self.limiter.keep_key_pause(self.key, self.block);
        }
    }
}

/// Refusals of one quota in a row, counted once per episode.
///
/// Calls in flight together are refused together: ten refusals of one moment
/// say no more than one does. So only a call granted after the last recorded
/// refusal lengthens the run, or ends it by passing.
#[derive(Debug, Clone, Copy, Default)]
struct RefusalRun {
    count: u32,
    last: Option<tokio::time::Instant>,
}

impl RefusalRun {
    /// Whether a call granted at `granted` ran after the last refusal.
    fn is_over_for(&self, granted: tokio::time::Instant) -> bool {
        self.last.is_none_or(|last| granted > last)
    }

    /// Records the refusal of a call granted at `granted` and returns how many
    /// refusals preceded this episode.
    fn refused(&mut self, granted: tokio::time::Instant) -> u32 {
        if self.is_over_for(granted) {
            self.count = self.count.saturating_add(1);
            self.last = Some(tokio::time::Instant::now());
        }
        self.count.saturating_sub(1)
    }

    /// Ends the run when the call the quota admitted at `granted` ran after
    /// its last refusal; `true` when nothing is left of it.
    fn admitted(&mut self, granted: tokio::time::Instant) -> bool {
        if self.is_over_for(granted) {
            *self = Self::default();
        }
        self.count == 0
    }
}

/// Counts one waiting caller for as long as it lives, including when the
/// wait is cancelled.
struct Waiting<'a>(&'a ResourceLimiter);

impl<'a> Waiting<'a> {
    fn start(limiter: &'a ResourceLimiter) -> Self {
        limiter.waiters.fetch_add(1, Ordering::AcqRel);
        limiter.engage();
        Self(limiter)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        // The limit is not cleared when the last waiter leaves: a lone caller
        // at saturation would then report engaged and cleared on every call.
        // It is cleared when a caller passes without waiting and nobody else
        // waits (see `wait_out`), which is when it has stopped holding back.
        self.0.waiters.fetch_sub(1, Ordering::AcqRel);
    }
}

impl fmt::Debug for ResourceLimiter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResourceLimiter")
            .field(
                "resource_key",
                &self
                    .reporter
                    .as_ref()
                    .map(|reporter| &reporter.resource_key),
            )
            .field("rate", &self.rate())
            .finish_non_exhaustive()
    }
}

impl ResourceLimiter {
    pub(crate) fn new(
        quota: Option<Quota>,
        keyed: Option<KeyedLimits>,
        max_penalty: Duration,
        resource_key: ResourceKey,
        events: Arc<EventBus<ResourceEvent>>,
    ) -> Self {
        Self::build(
            quota,
            keyed,
            max_penalty,
            Some(Reporter {
                resource_key,
                events,
            }),
        )
    }

    /// A limiter of no registry row: no rate, no events, pauses kept in this
    /// value alone.
    pub(crate) fn detached() -> Arc<Self> {
        Arc::new(Self::build(None, None, DEFAULT_MAX_PENALTY, None))
    }

    fn build(
        quota: Option<Quota>,
        keyed: Option<KeyedLimits>,
        max_penalty: Duration,
        reporter: Option<Reporter>,
    ) -> Self {
        Self {
            quota,
            keyed,
            max_penalty,
            reporter,
            paused_until: Mutex::new(None),
            engaged: AtomicBool::new(false),
            per_attempt: AtomicBool::new(false),
            waiters: AtomicUsize::new(0),
            store_down: AtomicBool::new(false),
            refusals: Mutex::new(RefusalRun::default()),
            key_refusals: Mutex::new(std::collections::HashMap::new()),
            keys: KeyLines::new(),
            account_booked_to: AtomicU64::new(0),
            refunds: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// The refusal of a quota wait whose admission generation closed while
    /// it waited: `CredentialUnavailable` when a credential suspension
    /// closed it, otherwise `Cancelled`.
    fn admission_closed(
        &self,
        generation: &crate::runtime::admission::AdmissionGeneration,
    ) -> Error {
        match generation.close_cause() {
            Some(crate::runtime::admission::CloseCause::Credential(reason)) => {
                self.tagged(Error::credential_unavailable(reason))
            },
            None => self.tagged(Error::cancelled()),
        }
    }

    /// Waits for `wait` unless `generation` closes or `cancel` fires first.
    ///
    /// The quota wait of work admitted under a known generation — a managed
    /// attempt (its lease's generation, or the row's current one when its
    /// unit was submitted) or a strict credential read — must end when that
    /// generation stops admitting work, not when the slot comes: a suspended
    /// or retired row must not send a call it already refused to admit.
    /// Closing wins over a slot ready at the same instant (`biased`).
    ///
    /// # Errors
    ///
    /// `CredentialUnavailable` or `Cancelled` when `generation` closed (see
    /// [`admission_closed`](Self::admission_closed)), `Cancelled` when
    /// `cancel` fired, otherwise `wait`'s own outcome.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future drops `wait`, which forfeits any booked slot: the
    /// limiter errs on sending less.
    pub(crate) async fn wait_under<T>(
        &self,
        generation: &crate::runtime::admission::AdmissionGeneration,
        cancel: Option<&tokio_util::sync::CancellationToken>,
        wait: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        let cancelled = async {
            match cancel {
                Some(cancel) => cancel.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = generation.token().cancelled() => Err(self.admission_closed(generation)),
            () = cancelled => Err(self.tagged(Error::cancelled())),
            ready = wait => ready,
        }
    }

    /// The enforced rate; `None` when the row only honours pauses.
    #[must_use]
    pub fn rate(&self) -> Option<Rate> {
        self.quota.as_ref().map(|quota| quota.rate)
    }

    /// How this limit is enforced right now; see [`RateLimitProfile`].
    ///
    /// Latches to [`RateLimitProfile::PerAttempt`] when the managed call
    /// facade first serves the row, and never changes back.
    #[must_use]
    pub fn profile(&self) -> RateLimitProfile {
        if self.per_attempt.load(Ordering::Acquire) {
            RateLimitProfile::PerAttempt
        } else if self.quota.is_some() {
            RateLimitProfile::PerAcquire
        } else {
            RateLimitProfile::PausesOnly
        }
    }

    /// Latches the row to [`RateLimitProfile::PerAttempt`]: from now on the
    /// managed call facade books each granted attempt at its declared cost,
    /// so an acquire only honours pauses (see
    /// [`ready_to_acquire`](Self::ready_to_acquire)). Never unlatches.
    pub(crate) fn latch_per_attempt(&self) {
        self.per_attempt.store(true, Ordering::Release);
    }

    /// Whether the managed call facade serves the row.
    pub(crate) fn per_attempt_latched(&self) -> bool {
        self.per_attempt.load(Ordering::Acquire)
    }

    /// What an acquire of the row waits for: a permit, as [`ready`](Self::ready),
    /// or, once the managed call facade serves the row, only the end of a
    /// pause. Managed attempts book the quota themselves; booking at acquire
    /// as well would count every provider call twice.
    ///
    /// An acquire made before the latch has already booked a permit; the
    /// first attempt after it books its own rather than reuse it. That
    /// permit's slot was taken before the attempt existed and cannot tell
    /// whether the attempt still runs in it, so reusing it could let the next
    /// booked attempt run too close; the unused permit errs on sending less.
    ///
    /// # Errors
    ///
    /// As [`ready`](Self::ready).
    pub(crate) async fn ready_to_acquire(
        &self,
        deadline: Option<std::time::Instant>,
    ) -> Result<(), Error> {
        if self.per_attempt.load(Ordering::Acquire) {
            return self.wait_pause_only(deadline).await;
        }
        self.ready(deadline).await
    }

    /// What the caller that tries a silent service again waits for (see
    /// [`RecoveryGate`](crate::RecoveryGate)): the pauses of the account and
    /// of `key`, not a slot.
    ///
    /// Its slot would come after those of everybody in the queue, who all wait
    /// for what it finds out. Theirs lapse unused meanwhile: it is the only one
    /// that calls.
    ///
    /// # Errors
    ///
    /// As [`ready`](Self::ready).
    pub(crate) async fn ready_to_try(
        &self,
        key: Option<(&str, &str)>,
        deadline: Option<std::time::Instant>,
    ) -> Result<(), Error> {
        let key = key.and_then(|key| self.limit_key(key)).map(|(key, _)| key);
        loop {
            self.past_deadline(deadline)?;
            let pause = self.pause_everywhere(key.as_ref(), deadline).await?;
            if pause.is_zero() {
                return Ok(());
            }
            let _waiting = Waiting::start(self);
            tokio::time::sleep(pause).await;
        }
    }

    /// Waits out a local pause only, one extended meanwhile included, never
    /// past `deadline`, and refuses a deadline that has passed (before or
    /// after the wait).
    async fn wait_pause_only(&self, deadline: Option<std::time::Instant>) -> Result<(), Error> {
        let mut pause = self.pause_within(deadline)?;
        if pause.is_zero() {
            return Ok(());
        }
        let _waiting = Waiting::start(self);
        while !pause.is_zero() {
            tokio::time::sleep(pause).await;
            pause = self.pause_within(deadline)?;
        }
        Ok(())
    }

    /// What is left of the local pause, refused when it or the call would
    /// overrun `deadline`.
    fn pause_within(&self, deadline: Option<std::time::Instant>) -> Result<Duration, Error> {
        self.past_deadline(deadline)?;
        let pause = self.pause_remaining();
        if pause > max_wait_until(deadline) {
            return Err(self.paused_past_deadline(pause));
        }
        Ok(pause)
    }

    /// Refuses a deadline that has passed: the call then does not run.
    fn past_deadline(&self, deadline: Option<std::time::Instant>) -> Result<(), Error> {
        if deadline.is_some_and(|deadline| std::time::Instant::now() > deadline) {
            return Err(self.tagged(Error::exhausted(
                "rate limit wait overran the deadline",
                None,
            )));
        }
        Ok(())
    }

    /// Waits for one permit, never past `deadline`.
    ///
    /// # Errors
    ///
    /// - [`ErrorKind::Exhausted`](crate::ErrorKind::Exhausted) with a
    ///   `retry_after` when the slot (or the end of a pause) lands after
    ///   `deadline`; nothing is consumed.
    /// - [`ErrorKind::Backpressure`](crate::ErrorKind::Backpressure) when the
    ///   limit store cannot be reached (fail closed).
    ///
    /// The deadline is absolute: time spent reaching a shared store counts
    /// against it, and a slot that no longer fits once the store has
    /// answered is returned rather than waited for. A pause recorded while
    /// the caller waits still holds when it wakes.
    ///
    /// # Cancel safety
    ///
    /// Cancelling during the wait forfeits the booked slot: the limiter errs
    /// on sending less, never more.
    pub async fn ready(&self, deadline: Option<std::time::Instant>) -> Result<(), Error> {
        self.ready_weighted(1, deadline).await
    }

    /// Waits for `permits` permits of the account limit booked as one slot,
    /// never past `deadline`: one provider call that the provider counts as
    /// `permits` requests.
    ///
    /// # Errors
    ///
    /// As [`ready`](Self::ready); a permanent error when `permits` exceed the
    /// quota's burst (they could never be granted at once).
    ///
    /// # Cancel safety
    ///
    /// As [`ready`](Self::ready).
    pub(crate) async fn ready_weighted(
        &self,
        permits: u32,
        deadline: Option<std::time::Instant>,
    ) -> Result<(), Error> {
        loop {
            let wait = self.account_slot(permits, deadline).await?;
            if self.wait_out(wait, None, deadline).await? == Admission::Proceed {
                return Ok(());
            }
        }
    }

    /// Waits for one permit of the per-key limit `dimension` for `value` —
    /// one chat, one recipient — and one of the account limit, never past
    /// `deadline`.
    ///
    /// # Errors
    ///
    /// As [`ready`](Self::ready), and a permanent error when the resource
    /// declares no per-key limit named `dimension`.
    ///
    /// # Cancel safety
    ///
    /// As [`ready`](Self::ready).
    pub async fn ready_for(
        &self,
        dimension: &str,
        value: impl fmt::Display,
        deadline: Option<std::time::Instant>,
    ) -> Result<(), Error> {
        self.ready_for_weighted(dimension, &value.to_string(), 1, deadline)
            .await
    }

    /// As [`ready_for`](Self::ready_for), booking `permits` permits of both
    /// the key's limit and the account limit as one slot each.
    ///
    /// # Errors
    ///
    /// As [`ready_for`](Self::ready_for); a permanent error when `permits`
    /// exceed either burst.
    ///
    /// # Cancel safety
    ///
    /// As [`ready`](Self::ready).
    pub(crate) async fn ready_for_weighted(
        &self,
        dimension: &str,
        value: &str,
        permits: u32,
        deadline: Option<std::time::Instant>,
    ) -> Result<(), Error> {
        let keyed = self.keyed_limits()?;
        let (key, rate) = keyed
            .limit_for(dimension, value)
            .map_err(|error| self.tagged(error))?;
        // Registered before booking, so a pause recorded after this caller's
        // slot was booked still reaches it when it wakes.
        let interest = self.keys.enter(&key);
        loop {
            let wait = if let Some(quota) = &self.quota {
                let place = self.keys.join(&interest, &rate, permits);
                self.aligned_slots(quota, keyed, (&key, &rate), permits, deadline, place)
                    .await?
            } else {
                // No account rate, only its pauses: a pause is waited out
                // before the key's slot is booked, so the key's calls keep
                // their spacing instead of all running as the pause ends.
                let pause = self.account_slot(permits, deadline).await?;
                if !pause.is_zero() {
                    let _waiting = Waiting::start(self);
                    tokio::time::sleep(pause).await;
                    continue;
                }
                let slot = self
                    .book(&keyed.store, &key, &rate, permits, deadline, 0)
                    .await?;
                self.keys.booked(&key, &slot);
                slot.wait
            };
            if self.wait_out(wait, Some(&key), deadline).await? == Admission::Proceed {
                return Ok(());
            }
        }
    }

    /// Books one account slot and one slot of a key at the same instant and
    /// returns the wait until it.
    ///
    /// The two limits have a schedule each, and running at the later of two
    /// slots booked apart would bunch one limit's calls. So the account is
    /// booked first, no earlier than the key is known to be free, and the key
    /// at the account's slot. If the key turns out taken there (another
    /// process booked it, or the provider paused it), both slots go back and
    /// the caller waits for the key once more.
    ///
    /// Nothing is booked while the key is far from free: an account slot in
    /// the future moves the whole quota's schedule behind it, so one paused
    /// or busy key would stop every other caller. Until then the caller holds
    /// its turn in the key's line, and the key's later callers wait behind it.
    async fn aligned_slots(
        &self,
        quota: &Quota,
        keyed: &KeyedLimits,
        (key, rate): (&LimitKey, &Rate),
        permits: u32,
        deadline: Option<std::time::Instant>,
        mut place: Place<'_>,
    ) -> Result<Duration, Error> {
        if permits > rate.burst().get() {
            return Err(self.never_fits(permits, rate.burst().get()));
        }
        self.wait_turn(&mut place, deadline).await?;
        let (mut lead, mut round) = (KEY_LEAD, 1);
        loop {
            let not_before = self
                .near_key_slot(key, rate, permits, lead, deadline)
                .await?;
            let account = self
                .book(
                    &quota.store,
                    &quota.key,
                    &quota.rate,
                    permits,
                    deadline,
                    not_before,
                )
                .await?;
            self.account_booked_to
                .store(account.end_tat, Ordering::Relaxed);
            // Taken as the time for both: the key may turn out busy there.
            let slot = match self
                .book(&keyed.store, key, rate, permits, deadline, account.allow_at)
                .await
            {
                Ok(slot) => slot,
                Err(error) => {
                    self.release(&quota.store, &quota.key, &quota.rate, account);
                    return Err(error);
                },
            };
            self.keys.booked(key, &slot);
            // A key slot that is due means the account's is as well: the
            // store's clock only moved on between the two answers.
            let aligned = slot.wait.is_zero() || slot.allow_at <= account.allow_at;
            // Past the last round the call runs at the later slot, holding
            // both. Limits that share one schedule always get there (a full
            // in-process store serves its new keys from one overflow limit),
            // and two slots for one call then err on sending less.
            if aligned || round >= MAX_ALIGN_ROUNDS {
                return Ok(slot.wait);
            }
            // The key's slot first: it is the last one booked also when both
            // limits share a schedule.
            if self
                .give_back(&keyed.store, key, rate, &slot, deadline)
                .await
            {
                self.keys.refunded(key, rate, &slot);
            }
            if self
                .give_back(&quota.store, &quota.key, &quota.rate, &account, deadline)
                .await
            {
                self.account_booked_to
                    .store(tat_before(&account, &quota.rate), Ordering::Relaxed);
            }
            // Booking earlier next time wins the key from processes that lost
            // it less often, for a longer gap in the account's schedule.
            lead = (lead * 2).min(MAX_KEY_LEAD);
            round += 1;
        }
    }

    /// Waits for `place`'s turn to book, or refuses at once when the callers
    /// ahead of it, or a pause of the account, already put its slot past
    /// `deadline`.
    async fn wait_turn(
        &self,
        place: &mut Place<'_>,
        deadline: Option<std::time::Instant>,
    ) -> Result<(), Error> {
        let wait = place.expected_wait.max(self.pause_remaining());
        if wait > max_wait_until(deadline) {
            self.engage();
            return Err(self.exhausted(wait));
        }
        if place.is_first() {
            return Ok(());
        }
        let _waiting = Waiting::start(self);
        // Past the deadline only when the account quota held the line back:
        // the key's own schedule was known to fit.
        within(deadline, place.wait_turn()).await.ok_or_else(|| {
            self.tagged(Error::exhausted(
                "rate limit exhausted before the deadline",
                None,
            ))
        })
    }

    /// Waits until the key's next slot is at most `lead` past the end of the
    /// account's schedule, and returns that slot for the account to be booked
    /// no earlier (`0` when nothing is known of the key).
    async fn near_key_slot(
        &self,
        key: &LimitKey,
        rate: &Rate,
        permits: u32,
        lead: Duration,
        deadline: Option<std::time::Instant>,
    ) -> Result<u64, Error> {
        loop {
            // Read again after every sleep: a pause recorded meanwhile moves
            // the key's slot later.
            let Some((slot, now)) = self.keys.next_slot(key, rate, permits) else {
                return Ok(0);
            };
            let wait = Duration::from_nanos(slot.saturating_sub(now));
            if wait > max_wait_until(deadline) {
                self.engage();
                return Err(self.exhausted(wait));
            }
            let booked_to = self.account_booked_to.load(Ordering::Relaxed).max(now);
            let gap = Duration::from_nanos(slot.saturating_sub(booked_to));
            if gap <= lead {
                return Ok(slot);
            }
            // The gap also closes as other callers book the account, so it is
            // measured again rather than slept out: on a saturated account
            // the caller joins the queue behind them instead of after them.
            let _waiting = Waiting::start(self);
            tokio::time::sleep(gap.saturating_sub(lead).max(KEY_LEAD / 2)).await;
        }
    }

    /// Gives `grant` back to `store` while it is still the last one booked;
    /// `false` when it lapses unused instead.
    async fn give_back(
        &self,
        store: &Arc<dyn ErasedLimitStore>,
        key: &LimitKey,
        rate: &Rate,
        grant: &Grant,
        deadline: Option<std::time::Instant>,
    ) -> bool {
        matches!(
            within(deadline, store.cancel_boxed(key, rate, grant)).await,
            Some(Ok(true))
        )
    }

    fn keyed_limits(&self) -> Result<&KeyedLimits, Error> {
        self.keyed.as_ref().ok_or_else(|| {
            self.tagged(Error::permanent(
                "rate limit: the resource declares no per-key limits",
            ))
        })
    }

    /// The wait for `permits` account permits: a slot of the quota, or the
    /// end of a local pause (a limiter without a quota counts nothing).
    async fn account_slot(
        &self,
        permits: u32,
        deadline: Option<std::time::Instant>,
    ) -> Result<Duration, Error> {
        if let Some(quota) = &self.quota {
            let grant = self
                .book(&quota.store, &quota.key, &quota.rate, permits, deadline, 0)
                .await?;
            self.account_booked_to
                .store(grant.end_tat, Ordering::Relaxed);
            return Ok(grant.wait);
        }
        let wait = self.pause_remaining();
        if wait > max_wait_until(deadline) {
            self.engage();
            return Err(self.paused_past_deadline(wait));
        }
        Ok(wait)
    }

    /// Waits out `wait`, then any pause recorded meanwhile for the account
    /// or for `key`: a caller that booked before a provider's "slow down"
    /// must not wake into it.
    ///
    /// After sleeping, pauses are read both from this process and from the
    /// limit store, so a penalty another worker recorded after this caller
    /// booked holds it back too. A caller that did not wait needs no such
    /// read: its slot was booked after any penalty already in the store.
    async fn wait_out(
        &self,
        wait: Duration,
        key: Option<&LimitKey>,
        deadline: Option<std::time::Instant>,
    ) -> Result<Admission, Error> {
        // The deadline may already have passed, before the store answered or
        // before a late wake-up: the call then does not run.
        if wait.is_zero() && self.local_pause(key).is_zero() {
            self.past_deadline(deadline)?;
            if self.waiters.load(Ordering::Acquire) == 0 {
                self.clear();
            }
            return Ok(Admission::Proceed);
        }
        let _waiting = Waiting::start(self);
        tokio::time::sleep(wait).await;
        self.past_deadline(deadline)?;
        // A penalty recorded after this caller booked, by this process or
        // any other sharing the store, holds it back as well.
        let pause = self.pause_everywhere(key, deadline).await?;
        if pause.is_zero() {
            return Ok(Admission::Proceed);
        }
        // The booked slot lapses unused, which errs on sending less. After the
        // pause another one is booked: every caller that booked before it
        // would otherwise run the moment it ends, all together.
        tokio::time::sleep(pause).await;
        Ok(Admission::Rebook)
    }

    /// Time left of the pauses of the account and of `key` that this process
    /// knows.
    fn local_pause(&self, key: Option<&LimitKey>) -> Duration {
        let of_key = key.map_or(Duration::ZERO, |key| self.keys.pause_remaining(key));
        self.pause_remaining().max(of_key)
    }

    /// Time left of the pauses of the account and of `key`, from this process
    /// and from the limit store; refused when they end after `deadline`.
    async fn pause_everywhere(
        &self,
        key: Option<&LimitKey>,
        deadline: Option<std::time::Instant>,
    ) -> Result<Duration, Error> {
        let Some(shared) = within(deadline, self.shared_penalty(key)).await else {
            return Err(self.tagged(Error::exhausted(
                "rate limit store did not answer before the deadline",
                None,
            )));
        };
        let pause = self.local_pause(key).max(shared?);
        if pause > max_wait_until(deadline) {
            return Err(self.paused_past_deadline(pause));
        }
        Ok(pause)
    }

    /// Time left of a penalty the limit store holds on the account quota or
    /// on `key`; zero for a limiter without a store.
    async fn shared_penalty(&self, key: Option<&LimitKey>) -> Result<Duration, Error> {
        let mut left = Duration::ZERO;
        if let Some(quota) = &self.quota {
            let penalty = quota
                .store
                .penalty_boxed(&quota.key)
                .await
                .map_err(|error| self.store_unavailable(&error))?;
            left = left.max(penalty);
        }
        if let (Some(key), Some(keyed)) = (key, &self.keyed) {
            let penalty = keyed
                .store
                .penalty_boxed(key)
                .await
                .map_err(|error| self.store_unavailable(&error))?;
            left = left.max(penalty);
        }
        Ok(left)
    }

    fn exhausted(&self, wait: Duration) -> Error {
        self.tagged(Error::exhausted(
            "rate limit exhausted before the deadline",
            Some(wait),
        ))
    }

    fn never_fits(&self, permits: u32, burst: u32) -> Error {
        self.tagged(Error::permanent(format!(
            "rate limit: {permits} permits exceed the burst of {burst}"
        )))
    }

    fn paused_past_deadline(&self, pause: Duration) -> Error {
        self.tagged(Error::exhausted(
            "resource paused past the deadline",
            Some(pause),
        ))
    }

    /// Books one slot of `permits` permits of `key`, no earlier than
    /// `not_before` (a slot this store returned; `0` for none), that
    /// `deadline` still covers once the store has answered.
    async fn book(
        &self,
        store: &Arc<dyn ErasedLimitStore>,
        key: &LimitKey,
        rate: &Rate,
        permits: u32,
        deadline: Option<std::time::Instant>,
        not_before: u64,
    ) -> Result<Grant, Error> {
        let request = ReserveRequest::new(permits, max_wait_until(deadline)).not_before(not_before);
        // Bounded by the deadline: a store slow to answer (a pool wait, a
        // row lock) does not keep the caller past it. A grant that lands
        // after the caller gave up lapses unused, which errs on sending less.
        let Some(decision) = within(deadline, store.reserve_boxed(key, rate, request)).await else {
            self.engage();
            return Err(self.tagged(Error::exhausted(
                "rate limit store did not answer before the deadline",
                None,
            )));
        };
        match decision {
            Ok(Ok(grant)) => {
                self.store_recovered();
                // The store call itself took time: a slot booked within the
                // budget measured before it can lie past the deadline now.
                // Return it rather than wait past the deadline.
                if grant.wait > max_wait_until(deadline) {
                    self.release(store, key, rate, grant);
                    self.engage();
                    return Err(self.exhausted(grant.wait));
                }
                Ok(grant)
            },
            Ok(Err(Denied::Later { retry_after })) => {
                self.store_recovered();
                self.engage();
                Err(self.exhausted(retry_after))
            },
            Ok(Err(Denied::Never { burst })) => Err(self.never_fits(permits, burst)),
            Ok(Err(_)) => {
                Err(self.tagged(Error::exhausted("rate limit refused the request", None)))
            },
            Err(error) => Err(self.store_unavailable(&error)),
        }
    }

    /// Time left of a local pause; clears one that has ended.
    fn pause_remaining(&self) -> Duration {
        let mut paused_until = self
            .paused_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let remaining = paused_until.map_or(Duration::ZERO, |until| {
            until.saturating_duration_since(tokio::time::Instant::now())
        });
        if remaining.is_zero() {
            *paused_until = None;
        }
        remaining
    }

    /// Pauses every caller of this limit for `retry_after`, capped at the
    /// policy's `max_penalty`.
    ///
    /// A managed call that returns
    /// [`OperationError::throttled`](crate::call::OperationError::throttled)
    /// does this for you; call it directly only for a signal that does not
    /// come back from a call.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Backpressure`](crate::ErrorKind::Backpressure) when the
    /// limit store cannot be reached.
    pub async fn penalize(&self, retry_after: Duration) -> Result<(), Error> {
        let block = retry_after.min(self.max_penalty);
        // Recorded locally first, before the store round trip, so callers of
        // this process already sleeping on an earlier booking wake no sooner
        // than the pause ends, even if the store is slow, fails, or this
        // call is cancelled.
        let now = tokio::time::Instant::now();
        let until = pause_deadline(now, block);
        let news = is_news(self.pause_until(until), until, now, PAUSE_EVENT_SLACK);
        self.engaged.store(true, Ordering::Relaxed);
        if let Some(quota) = &self.quota {
            quota
                .store
                .penalize_boxed(&quota.key, &quota.rate, retry_after, self.max_penalty)
                .await
                .map_err(|error| self.store_unavailable(&error))?;
        }
        if news {
            self.emit(|key| ResourceEvent::RateLimitPenalized {
                key,
                retry_after: block,
            });
        }
        Ok(())
    }

    /// Pauses every caller of the per-key limit `dimension` for `value` —
    /// one chat, not the whole account — for `retry_after`, capped at the
    /// policy's `max_penalty`.
    ///
    /// # Errors
    ///
    /// A permanent error when the resource declares no per-key limit named
    /// `dimension`;
    /// [`ErrorKind::Backpressure`](crate::ErrorKind::Backpressure) when the
    /// limit store cannot be reached.
    pub async fn penalize_for(
        &self,
        dimension: &str,
        value: impl fmt::Display,
        retry_after: Duration,
    ) -> Result<(), Error> {
        let (key, rate) = self
            .keyed_limits()?
            .limit_for(dimension, &value.to_string())
            .map_err(|error| self.tagged(error))?;
        self.penalize_key(&key, &rate, retry_after).await
    }

    async fn penalize_key(
        &self,
        key: &LimitKey,
        rate: &Rate,
        retry_after: Duration,
    ) -> Result<(), Error> {
        let keyed = self.keyed_limits()?;
        // Local first, as in `penalize`, and kept while the store records it:
        // this call counts as a caller of the key meanwhile, so one arriving
        // before the store has the penalty still sees it here.
        let block = retry_after.min(self.max_penalty);
        let _recording = self.keys.enter(key);
        let news = self.keys.pause(key, rate, block, PAUSE_EVENT_SLACK);
        // Unless the store confirms it, the pause is kept here until it ends:
        // on a store error, and equally when this call is cancelled while the
        // write is pending (the write may then be rolled back).
        let mut unconfirmed = KeepUnlessConfirmed {
            limiter: self,
            key,
            block,
            confirmed: false,
        };
        if let Err(error) = keyed
            .store
            .penalize_boxed(key, rate, retry_after, self.max_penalty)
            .await
        {
            return Err(self.store_unavailable(&error));
        }
        unconfirmed.confirmed = true;
        if news {
            self.emit(|key| ResourceEvent::RateLimitPenalized {
                key,
                retry_after: block,
            });
        }
        Ok(())
    }

    /// Records the verdict on one call granted at `granted` and made under
    /// `key` (a per-key limit's dimension and value, if the call named one): a
    /// pause on a provider's "slow down", a backoff reset otherwise.
    ///
    /// Without a `retry_after`, or with a zero one (the provider refused the
    /// call all the same), the pause backs off exponentially over consecutive
    /// refusals, from one second up to the cap; a refusal attributed to one
    /// quota ends the other's run. Calls in flight together count as one
    /// refusal (see [`RefusalRun`]), and one that names no time adds nothing
    /// to a pause in force. A failure to record the pause is logged, and
    /// recording it in the shared store is bounded by [`REPORT_BUDGET`];
    /// neither masks or delays the call's own outcome past that bound.
    pub(crate) async fn report(
        &self,
        verdict: Verdict,
        key: Option<(&str, &str)>,
        granted: tokio::time::Instant,
    ) {
        let (retry_after, on_key) = match verdict {
            Verdict::Pass => {
                self.account_admitted(granted);
                self.key_admitted(key, granted);
                return;
            },
            Verdict::Throttled { retry_after } => (retry_after, false),
            Verdict::KeyThrottled { retry_after } => (retry_after, true),
        };
        // Refusals are counted per quota: the account's, and each key's
        // apart, so one chat's refusals never lengthen another's pause. A
        // refusal attributed to one quota means the other one admitted the
        // call, so that quota's run ends here.
        let penalized = key.filter(|_| on_key).and_then(|key| self.limit_key(key));
        let (refusals, pause) = if let Some((limit_key, _)) = &penalized {
            self.account_admitted(granted);
            (
                self.key_refused(limit_key, granted),
                self.keys.pause_remaining(limit_key),
            )
        } else {
            self.key_admitted(key, granted);
            let refusals = self
                .refusals
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .refused(granted);
            (refusals, self.pause_remaining())
        };
        let block = match retry_after.filter(|named| !named.is_zero()) {
            Some(named) => named,
            None if pause.is_zero() => backoff(refusals),
            None => return,
        };
        let recording = async {
            match &penalized {
                Some((limit_key, rate)) => self.penalize_key(limit_key, rate, block).await,
                None => self.penalize(block).await,
            }
        };
        let recorded = match tokio::time::timeout(REPORT_BUDGET, recording).await {
            Ok(recorded) => recorded,
            Err(_elapsed) => {
                tracing::debug!(
                    target: "nebula_resource::rate_limit",
                    budget_ms = REPORT_BUDGET.as_millis(),
                    "recording a provider refusal outlasted its budget; the local pause holds"
                );
                return;
            },
        };
        if let Err(error) = recorded {
            tracing::debug!(
                target: "nebula_resource::rate_limit",
                %error,
                "could not record a provider refusal"
            );
        }
    }

    /// Gives `grant`'s slot back in the background, best effort: it returns
    /// while it is still the last one booked and otherwise lapses unused,
    /// and the caller never waits on the store for it.
    ///
    /// Bounded, so a stalled store cannot pile refunds up behind it: at most
    /// [`MAX_PENDING_REFUNDS`] run at once, each for at most
    /// [`REFUND_BUDGET`]; past either, the slot lapses instead.
    fn release(
        &self,
        store: &Arc<dyn ErasedLimitStore>,
        key: &LimitKey,
        rate: &Rate,
        grant: Grant,
    ) {
        let reserved = self
            .refunds
            .try_update(Ordering::AcqRel, Ordering::Acquire, |running| {
                (running < MAX_PENDING_REFUNDS).then_some(running + 1)
            });
        if reserved.is_err() {
            return;
        }
        let (store, key, rate, refunds) = (
            Arc::clone(store),
            key.clone(),
            *rate,
            Arc::clone(&self.refunds),
        );
        tokio::spawn(async move {
            // The slot is given back when the task ends however it ends: a
            // store that panics in `cancel` (or a runtime that drops the task)
            // must not keep one of the `MAX_PENDING_REFUNDS` slots forever.
            let _slot = std::mem::DropGuard::new(refunds, |refunds| {
                refunds.fetch_sub(1, Ordering::AcqRel);
            });
            let _ =
                tokio::time::timeout(REFUND_BUDGET, store.cancel_boxed(&key, &rate, &grant)).await;
        });
    }

    /// The limit key and rate of a per-key limit's dimension and value; `None`
    /// when the resource declares no such limit.
    fn limit_key(&self, (dimension, value): (&str, &str)) -> Option<(LimitKey, Rate)> {
        self.keyed.as_ref()?.limit_for(dimension, value).ok()
    }

    /// The account quota admitted a call granted at `granted`.
    fn account_admitted(&self, granted: tokio::time::Instant) {
        self.refusals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .admitted(granted);
    }

    /// The limit of `key`, if the call named one, admitted a call granted at
    /// `granted`.
    fn key_admitted(&self, key: Option<(&str, &str)>, granted: tokio::time::Instant) {
        let runs = || {
            self.key_refusals
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        // Hashing the value is only worth it when some key has a run to end.
        let Some(key) = key.filter(|_| !runs().is_empty()) else {
            return;
        };
        let Some((key, _)) = self.limit_key(key) else {
            return;
        };
        let mut runs = runs();
        if runs.get_mut(&key).is_some_and(|run| run.admitted(granted)) {
            runs.remove(&key);
        }
    }

    /// Records the refusal of a call granted at `granted` in the run of `key`
    /// and returns how many refusals preceded this episode.
    ///
    /// Every key keeps its own run; a pass ends it. At most
    /// [`MAX_KEY_REFUSAL_RUNS`] runs are kept: a new key past that replaces
    /// the one refused longest ago.
    fn key_refused(&self, key: &LimitKey, granted: tokio::time::Instant) -> u32 {
        let mut runs = self
            .key_refusals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !runs.contains_key(key)
            && runs.len() >= MAX_KEY_REFUSAL_RUNS
            && let Some(oldest) = runs
                .iter()
                .min_by_key(|(_, run)| run.last)
                .map(|(oldest, _)| oldest.clone())
        {
            runs.remove(&oldest);
        }
        runs.entry(key.clone()).or_default().refused(granted)
    }

    /// Moves the end of the account's pause in this process to `until`, never
    /// earlier, and returns the previous one.
    fn pause_until(&self, until: tokio::time::Instant) -> Option<tokio::time::Instant> {
        let mut paused_until = self
            .paused_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let previous = *paused_until;
        *paused_until = Some(previous.map_or(until, |current| current.max(until)));
        previous
    }

    /// Keeps a pause of `key` in this process until it ends, for a pause the
    /// store could not record; the account pauses instead when too many keys
    /// already have one.
    fn keep_key_pause(&self, key: &LimitKey, block: Duration) {
        if let Some(until) = self.keys.keep_pause(key, block) {
            self.pause_until(until);
        }
    }

    /// Whether a call under `key` would run into a pause this process knows
    /// of: one recorded for the account, or for the key.
    pub(crate) fn is_paused(&self, key: Option<(&str, &str)>) -> bool {
        !self.pause_remaining().is_zero()
            || key
                .and_then(|key| self.limit_key(key))
                .is_some_and(|(key, _)| !self.keys.pause_remaining(&key).is_zero())
    }

    /// Takes over the pauses `previous` kept in this process: the account
    /// pause and every key pause kept past its callers. For a limiter that
    /// replaces another on the same row (a re-registration), so the
    /// replacement does not forget a provider's "slow down" that only this
    /// process knows. Pauses held in a limit store need nothing: the new
    /// limiter reads the same store.
    pub(crate) fn inherit_pauses(&self, previous: &Self) {
        let account = *previous
            .paused_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(until) = account.filter(|until| *until > tokio::time::Instant::now()) {
            self.pause_until(until);
        }
        for (key, left) in previous.keys.kept_pauses() {
            self.keep_key_pause(&key, left);
        }
    }

    fn tagged(&self, error: Error) -> Error {
        match &self.reporter {
            Some(reporter) => error.with_resource_key(reporter.resource_key.clone()),
            None => error,
        }
    }

    fn emit(&self, event: impl FnOnce(ResourceKey) -> ResourceEvent) {
        if let Some(reporter) = &self.reporter {
            let _ = reporter.events.emit(event(reporter.resource_key.clone()));
        }
    }

    fn engage(&self) {
        if !self.engaged.swap(true, Ordering::Relaxed) {
            self.emit(|key| ResourceEvent::RateLimitEngaged { key });
        }
    }

    fn clear(&self) {
        if self.engaged.swap(false, Ordering::Relaxed) {
            self.emit(|key| ResourceEvent::RateLimitCleared { key });
        }
    }

    fn store_recovered(&self) {
        if self.store_down.swap(false, Ordering::Relaxed) {
            self.emit(|key| ResourceEvent::RateLimitStoreRecovered { key });
        }
    }

    fn store_unavailable(&self, error: &LimitStoreError) -> Error {
        if !self.store_down.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                target: "nebula_resource::rate_limit",
                resource_key = ?self.reporter.as_ref().map(|reporter| &reporter.resource_key),
                %error,
                "rate limit store unavailable; failing closed"
            );
            self.emit(|key| ResourceEvent::RateLimitStoreUnavailable { key });
        }
        self.tagged(Error::backpressure("rate limit store unavailable"))
    }
}

/// What one call's outcome says about the provider's limit; the managed call
/// facade derives it from the call's
/// [`OperationError`](crate::call::OperationError).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Not a limit signal; resets the backoff.
    Pass,
    /// The provider asked to slow down: every caller of the quota pauses for
    /// `retry_after` (capped at the policy's `max_penalty`), or for an
    /// exponential backoff when the provider named no time.
    Throttled {
        /// How long the provider asked to wait, if it said.
        retry_after: Option<Duration>,
    },
    /// The provider asked to slow down for the one key the call named — a
    /// chat's own flood limit — so only that key pauses
    /// ([`Cost::keyed`](crate::call::Cost::keyed)). A call that named no key
    /// pauses the quota, as for [`Throttled`](Self::Throttled).
    KeyThrottled {
        /// How long the provider asked to wait, if it said.
        retry_after: Option<Duration>,
    },
}

/// `now + block`, saturating to a far-future instant: an author's
/// `max_penalty` may be as large as `Duration::MAX`.
fn pause_deadline(now: tokio::time::Instant, block: Duration) -> tokio::time::Instant {
    tokio::time::Instant::from_std(crate::deadline::deadline_after(
        now.into_std(),
        block,
        crate::deadline::UNBOUNDED_HORIZON,
    ))
}

/// Rounds [`ResourceLimiter::aligned_slots`] books both limits before it runs
/// at the later of two slots that will not meet.
const MAX_ALIGN_ROUNDS: usize = 8;

/// How long before a key is free its next caller books both limits: enough to
/// ask the store twice and to give a slot back before it is due, and at most
/// the time the account's schedule stands idle for it.
const KEY_LEAD: Duration = Duration::from_millis(100);

/// The lead of a caller that keeps losing the key to other processes.
const MAX_KEY_LEAD: Duration = Duration::from_millis(1_600);

/// `future`, abandoned at `deadline` (`None` when it did not finish by
/// then); unbounded without a deadline.
async fn within<T>(
    deadline: Option<std::time::Instant>,
    future: impl Future<Output = T>,
) -> Option<T> {
    match deadline {
        None => Some(future.await),
        Some(deadline) => tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), future)
            .await
            .ok(),
    }
}

fn max_wait_until(deadline: Option<std::time::Instant>) -> Duration {
    deadline.map_or(Duration::MAX, |deadline| {
        deadline.saturating_duration_since(std::time::Instant::now())
    })
}

/// Block after the `refusals`-th consecutive provider refusal that carried no
/// `retry_after`: 1 s, 2 s, 4 s, … (the policy cap applies on top).
///
/// Jittered over the upper half of each step ("equal jitter"), so workers
/// and quotas refused at the same moment do not all resume on the same
/// power-of-two boundary and hit the provider together.
fn backoff(refusals: u32) -> Duration {
    let step = Duration::from_secs(1u64 << refusals.min(20));
    let half = step / 2;
    half + half.mul_f64(fastrand::f64())
}

/// Parses an HTTP `Retry-After` header value: delay seconds or an HTTP date
/// (a date in the past is zero).
///
/// Anything malformed yields `None`; a throttle without a `retry_after`
/// ([`OperationError::throttled(None)`](crate::call::OperationError::throttled))
/// then falls back to the limiter's own backoff.
#[must_use]
pub fn retry_after_from_header(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(
        at.duration_since(std::time::SystemTime::now())
            .unwrap_or(Duration::ZERO),
    )
}

#[cfg(test)]
#[path = "../rate_limit_tests.rs"]
mod tests;
