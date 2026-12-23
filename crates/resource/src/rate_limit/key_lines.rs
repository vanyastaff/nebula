//! What one limiter knows about each per-key limit its callers use: who is
//! in line, when the key is next free, and which pauses only this process
//! holds.
//!
//! A limit store keeps one schedule per key and can only append to it, so a
//! slot booked far ahead on the account quota would push every other caller
//! behind it. Callers of a busy key therefore wait here, in arrival order,
//! and only the first of them books, once the key is nearly free (see
//! [`ResourceLimiter::aligned_slots`](super::ResourceLimiter)).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use tokio::{sync::OwnedMutexGuard, time::Instant};

use super::{Grant, LimitKey, Rate, pause_deadline};

/// Bound on key pauses kept only in this process (their store write
/// failed); past it such a pause pauses the whole account locally instead,
/// which errs on sending less.
const MAX_KEPT_KEY_PAUSES: usize = 4_096;

/// Bound on the keys remembered for their schedule alone, with no caller and
/// no kept pause. A forgotten key costs its next caller one account slot: the
/// key turns out busy only once both are booked.
const MAX_KNOWN_KEYS: usize = 4_096;

/// Keys held before the first sweep of those with nothing left to remember.
const FIRST_SWEEP: usize = 64;

/// The time on a limit store's clock, carried forward from its last answer.
#[derive(Debug, Clone, Copy)]
struct StoreClock {
    at: u64,
    seen: Instant,
}

impl StoreClock {
    /// A grant's slot lies its wait after the store's own `now`.
    fn of(grant: &Grant) -> Self {
        Self {
            at: grant.allow_at.saturating_sub(nanos(grant.wait)),
            seen: Instant::now(),
        }
    }

    fn now(self) -> u64 {
        self.at.saturating_add(nanos(self.seen.elapsed()))
    }
}

/// Callers of one key in this process, and what is known of its limit.
#[derive(Debug, Default)]
struct KeyLine {
    /// Callers booking or waiting right now.
    callers: usize,
    /// Permits of the callers in line that have not booked yet.
    unbooked: u64,
    /// Held by the caller whose turn it is to book.
    turn: Arc<tokio::sync::Mutex<()>>,
    /// End of the key's schedule as this process last saw it, on the store's
    /// clock; `0` when nothing is known. Another process may have booked
    /// since, so the key is never free earlier, only later.
    tat: u64,
    /// The latest pause recorded for the key in this process.
    paused_until: Option<Instant>,
    /// The pause did not reach the store, so it is kept here past its
    /// callers, until it ends.
    kept: bool,
}

impl KeyLine {
    fn keeps_pause(&self, now: Instant) -> bool {
        self.kept && self.paused_until.is_some_and(|until| until > now)
    }

    fn pause_until(&mut self, until: Instant) -> Option<Instant> {
        let previous = self.paused_until;
        self.paused_until = Some(previous.map_or(until, |current| current.max(until)));
        previous
    }
}

#[derive(Debug)]
struct Lines {
    keys: HashMap<LimitKey, KeyLine>,
    clock: Option<StoreClock>,
    /// Keys held when the next sweep runs; doubles with what a sweep keeps,
    /// so sweeping costs a constant per key.
    sweep_at: usize,
}

impl Lines {
    /// The store's time, `u64::MAX` before any answer: then no schedule is
    /// known either, and none is worth keeping.
    fn store_now(&self) -> u64 {
        self.clock.map_or(u64::MAX, StoreClock::now)
    }

    fn sweep(&mut self) {
        let (now, store_now) = (Instant::now(), self.store_now());
        let held = |line: &KeyLine| line.callers > 0 || line.keeps_pause(now);
        self.keys
            .retain(|_, line| held(line) || line.tat > store_now);
        if self.keys.len() >= MAX_KNOWN_KEYS {
            self.keys.retain(|_, line| held(line));
        }
        self.sweep_at = self.keys.len().saturating_mul(2).max(FIRST_SWEEP);
    }
}

/// The per-key lines of one limiter.
#[derive(Debug)]
pub(super) struct KeyLines(Mutex<Lines>);

impl KeyLines {
    pub(super) fn new() -> Self {
        Self(Mutex::new(Lines {
            keys: HashMap::new(),
            clock: None,
            sweep_at: FIRST_SWEEP,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Lines> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers one caller of `key` for as long as the result lives, so a
    /// pause recorded meanwhile reaches it.
    pub(super) fn enter(&self, key: &LimitKey) -> KeyInterest<'_> {
        let mut lines = self.lock();
        if lines.keys.len() >= lines.sweep_at && !lines.keys.contains_key(key) {
            lines.sweep();
        }
        lines.keys.entry(key.clone()).or_default().callers += 1;
        KeyInterest {
            lines: self,
            key: key.clone(),
        }
    }

    /// Joins the line of the key `interest` registered for.
    pub(super) fn join<'a>(
        &'a self,
        interest: &'a KeyInterest<'a>,
        rate: &Rate,
        permits: u32,
    ) -> Place<'a> {
        let mut lines = self.lock();
        let clock = lines.clock;
        let line = lines.keys.entry(interest.key.clone()).or_default();
        line.unbooked = line.unbooked.saturating_add(u64::from(permits));
        let (tat, unbooked, turn) = (line.tat, line.unbooked, Arc::clone(&line.turn));
        drop(lines);
        let expected_wait = clock.map_or(Duration::ZERO, |clock| {
            let now = clock.now();
            let slot = slot_after(tat.max(now), rate, unbooked);
            Duration::from_nanos(slot.saturating_sub(now))
        });
        Place {
            interest,
            permits,
            expected_wait,
            turn,
            held: None,
        }
    }

    /// When `permits` of `key` are next free as far as this process knows,
    /// and the time now, both on the store's clock; `None` before the store's
    /// first answer.
    pub(super) fn next_slot(
        &self,
        key: &LimitKey,
        rate: &Rate,
        permits: u32,
    ) -> Option<(u64, u64)> {
        let lines = self.lock();
        let now = lines.clock?.now();
        let tat = lines.keys.get(key)?.tat;
        drop(lines);
        Some((slot_after(tat, rate, u64::from(permits)), now))
    }

    /// Records where `grant`, just answered by the store, left the schedule of
    /// `key`.
    pub(super) fn booked(&self, key: &LimitKey, grant: &Grant) {
        let clock = StoreClock::of(grant);
        let mut lines = self.lock();
        lines.clock = Some(clock);
        if let Some(line) = lines.keys.get_mut(key) {
            line.tat = grant.end_tat;
        }
    }

    /// Records that the permits of `grant` went back to `key`.
    pub(super) fn refunded(&self, key: &LimitKey, rate: &Rate, grant: &Grant) {
        if let Some(line) = self.lock().keys.get_mut(key) {
            line.tat = tat_before(grant, rate);
        }
    }

    /// Records a pause of `key` for its callers and, once the store's clock
    /// is known, for later ones; `true` when the pause is news: it starts one
    /// or moves its end by more than `slack`.
    pub(super) fn pause(
        &self,
        key: &LimitKey,
        rate: &Rate,
        block: Duration,
        slack: Duration,
    ) -> bool {
        let now = Instant::now();
        let until = pause_deadline(now, block);
        let mut lines = self.lock();
        let resumes = lines
            .clock
            .map(|clock| clock.now().saturating_add(nanos(block)));
        let Some(line) = lines.keys.get_mut(key) else {
            return true;
        };
        if let Some(resumes) = resumes {
            line.tat = line.tat.max(resumes.saturating_add(tolerance(rate)));
        }
        is_news(line.pause_until(until), until, now, slack)
    }

    /// Keeps a pause of `key` in this process until it ends, for a pause the
    /// store could not record: callers arriving later would otherwise book
    /// through the store unaware of it. Past [`MAX_KEPT_KEY_PAUSES`] nothing
    /// is kept and the pause's end is returned: the caller pauses the account
    /// instead.
    pub(super) fn keep_pause(&self, key: &LimitKey, block: Duration) -> Option<Instant> {
        let now = Instant::now();
        let until = pause_deadline(now, block);
        let mut lines = self.lock();
        let full = !lines.keys.get(key).is_some_and(|line| line.kept)
            && lines
                .keys
                .values()
                .filter(|line| line.keeps_pause(now))
                .count()
                >= MAX_KEPT_KEY_PAUSES;
        if full {
            return Some(until);
        }
        let line = lines.keys.entry(key.clone()).or_default();
        line.kept = true;
        line.pause_until(until);
        None
    }

    /// The pauses only this process holds.
    pub(super) fn kept_pauses(&self) -> Vec<(LimitKey, Duration)> {
        let now = Instant::now();
        self.lock()
            .keys
            .iter()
            .filter(|(_, line)| line.keeps_pause(now))
            .filter_map(|(key, line)| {
                let until = line.paused_until?;
                Some((key.clone(), until.saturating_duration_since(now)))
            })
            .collect()
    }

    /// Time left of the latest pause recorded for `key` in this process.
    pub(super) fn pause_remaining(&self, key: &LimitKey) -> Duration {
        self.lock()
            .keys
            .get(key)
            .and_then(|line| line.paused_until)
            .map_or(Duration::ZERO, |until| {
                until.saturating_duration_since(Instant::now())
            })
    }

    /// Keys remembered right now.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.lock().keys.len()
    }
}

/// One caller of a key, counted for as long as it lives, including when the
/// call is cancelled.
pub(super) struct KeyInterest<'a> {
    lines: &'a KeyLines,
    key: LimitKey,
}

impl Drop for KeyInterest<'_> {
    fn drop(&mut self) {
        let mut lines = self.lines.lock();
        let (now, store_now) = (Instant::now(), lines.store_now());
        if let Some(line) = lines.keys.get_mut(&self.key) {
            line.callers = line.callers.saturating_sub(1);
            if line.callers == 0 && !line.keeps_pause(now) && line.tat <= store_now {
                lines.keys.remove(&self.key);
            }
        }
    }
}

/// One caller's place in its key's line, from joining until it has booked;
/// dropping it lets the next caller book.
#[must_use = "dropping the place leaves the line"]
pub(super) struct Place<'a> {
    interest: &'a KeyInterest<'a>,
    permits: u32,
    /// The shortest wait the caller could expect when it joined: behind the
    /// key's known schedule and everyone already in line.
    pub(super) expected_wait: Duration,
    turn: Arc<tokio::sync::Mutex<()>>,
    held: Option<OwnedMutexGuard<()>>,
}

impl Place<'_> {
    /// Takes the turn if nobody is ahead.
    pub(super) fn is_first(&mut self) -> bool {
        if self.held.is_none() {
            self.held = Arc::clone(&self.turn).try_lock_owned().ok();
        }
        self.held.is_some()
    }

    /// Waits for the turn, in arrival order.
    pub(super) async fn wait_turn(&mut self) {
        if self.held.is_none() {
            self.held = Some(Arc::clone(&self.turn).lock_owned().await);
        }
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        // Before the turn passes on: `held` is dropped after this body.
        let mut lines = self.interest.lines.lock();
        if let Some(line) = lines.keys.get_mut(&self.interest.key) {
            line.unbooked = line.unbooked.saturating_sub(u64::from(self.permits));
        }
    }
}

/// Whether a pause until `until` starts one or moves its end by more than
/// `slack`, given the one in place.
pub(super) fn is_news(
    previous: Option<Instant>,
    until: Instant,
    now: Instant,
    slack: Duration,
) -> bool {
    let left = |end: Instant| end.saturating_duration_since(now);
    previous.map_or(Duration::ZERO, left).is_zero()
        || previous.is_some_and(|previous| left(until) > left(previous).saturating_add(slack))
}

/// Where the schedule ended before `grant` was booked on it.
pub(super) fn tat_before(grant: &Grant, rate: &Rate) -> u64 {
    let booked = nanos(rate.emission_interval()).saturating_mul(u64::from(grant.permits));
    grant.end_tat.saturating_sub(booked)
}

/// The slot at which the last of `permits` fits on a schedule that ends at
/// `tat`, as the store computes it.
fn slot_after(tat: u64, rate: &Rate, permits: u64) -> u64 {
    nanos(rate.emission_interval())
        .saturating_mul(permits.saturating_sub(1))
        .saturating_add(tat)
        .saturating_sub(tolerance(rate))
}

/// How far past `now` a schedule may end with a permit still free at once.
fn tolerance(rate: &Rate) -> u64 {
    nanos(rate.emission_interval()).saturating_mul(u64::from(rate.burst().get() - 1))
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}
