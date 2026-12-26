//! The slot ledger: which check results the schedule called for, and which
//! were stored, both by the time of the slot the check ran for.
//!
//! Every active check runs for a slot of its monitor's schedule, and its
//! result, once stored, is credited to that slot rather than to the time it
//! was stored. The figures cover the slots in a window that ended
//! [`SETTLE`] ago, long enough for any check to have run and stored its
//! result. So on a healthy node the two counts are equal, however few
//! monitors there are and however long their checks take, and any gap is
//! results that never came.
//!
//! Slots come from bookings: a monitor task books its check, with the first
//! slot and the interval, for as long as one is scheduled. A booking that
//! ends because the monitor was paused, edited or removed counts only the
//! slots whose checks started: those due since were never owed. A booking
//! whose task ended some other way, such as a panic, keeps every slot that
//! had come due, so those results show as missing. Each new booking for a
//! monitor starts after the last slot its earlier ones counted, so no slot
//! counts twice.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use uptimefish_core::{Interval, MonitorId, Timestamp};

use crate::clock::Clock;

/// How long after its slot a check's result is surely stored: the longest
/// check timeout, 60 s, which the checker enforces, plus 30 s for waiting
/// for a check permit and for the write. A result stored later still counts
/// for its slot, but only in the figures read after it arrived. A slot that
/// falls due while a slow check on request runs can be that late, as can
/// those after it until the schedule has caught up.
pub const SETTLE: Duration = Duration::from_secs(90);

/// The longest window the figures can cover.
pub const MAX_WINDOW: Duration = Duration::from_secs(15 * 60);

/// How much history is kept: the longest window, the settle lag before it,
/// and a margin.
const KEEP_MS: i64 = (SETTLE.as_millis() + MAX_WINDOW.as_millis()) as i64 + 60_000;

const RATE_SCALE: u64 = 1_000_000_000;

/// One monitor's checks per minute, `60 / interval`, in units of
/// 1 / [`RATE_SCALE`], rounded down by less than one unit.
fn rate_per_minute(interval: Interval) -> u64 {
    60 * RATE_SCALE / u64::from(interval.as_secs())
}

/// A task's booked check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Booking {
    key: u64,
    interval: Interval,
}

impl Booking {
    pub fn interval(self) -> Interval {
        self.interval
    }
}

/// Why a booking ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    /// The monitor was paused, edited or removed while `pending` was its
    /// next slot, not yet started. That slot and any after it were never
    /// owed.
    Changed { pending: Timestamp },
    /// The task ended without a change, such as by a panic: every slot
    /// due by now stays owed.
    Abandoned,
}

/// The figures over one window of slot times.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Throughput {
    /// Whether the engine has loaded its monitors and is scheduling them.
    /// Before that, and once it stops, the figures are all 0.
    pub started: bool,
    /// How long the window of slot times is: the window asked for, ending
    /// [`SETTLE`] ago, cut to start no earlier than the engine did. 0 until
    /// the engine has run for longer than [`SETTLE`].
    pub span: Duration,
    /// Slots in the window: results the schedule called for. A monitor
    /// counts while it has an active check booked: it is not paused and
    /// this node can run its check type. Monitors in a maintenance window
    /// count, as their results are still stored. Heartbeat monitors do not:
    /// they store a result only when a ping is overdue. Slots explicitly
    /// denied by the local admission policy are excluded.
    pub expected: u64,
    /// Results stored for the slots in the window, at most one a slot.
    pub stored: u64,
    /// The sum of `60 / interval` over the active checks booked now.
    pub booked_per_minute: f64,
}

/// See the [module docs](self).
pub(crate) struct Ledger {
    clock: Arc<dyn Clock>,
    inner: Mutex<Inner>,
}

impl fmt::Debug for Ledger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ledger").finish_non_exhaustive()
    }
}

impl Ledger {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            inner: Mutex::default(),
        }
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The engine is scheduling: figures count from now.
    pub fn start(&self) {
        let now = self.clock.now();
        self.inner().started_at = Some(now.as_unix_millis());
    }

    /// The engine is stopping: no more figures.
    pub fn stop(&self) {
        self.inner().started_at = None;
    }

    /// Whether the engine is scheduling: started and not stopping.
    pub fn started(&self) -> bool {
        self.inner().started_at.is_some()
    }

    /// Books `monitor`'s check every `interval` from the slot at `first`.
    pub fn book(&self, monitor: MonitorId, interval: Interval, first: Timestamp) -> Booking {
        self.inner().book(monitor, interval, first)
    }

    pub fn end(&self, booking: Booking, end: End) {
        let now = self.clock.now();
        self.inner().end(booking, end, now.as_unix_millis());
    }

    /// Split the booking around just the denied slot. If the task is
    /// already late, intervening slots still count as missed. Hold one
    /// lock so readers never see the monitor disappear from the schedule.
    pub fn exclude(&self, booking: Booking, monitor: MonitorId, due: Timestamp) -> Booking {
        let now = self.clock.now();
        let mut inner = self.inner();
        inner.end(booking, End::Changed { pending: due }, now.as_unix_millis());
        let interval = booking.interval();
        inner.book(monitor, interval, due.saturating_add(interval.duration()))
    }

    /// The result for `monitor`'s slot at `slot` was stored.
    pub fn credit(&self, monitor: MonitorId, slot: Timestamp) {
        let now = self.clock.now();
        self.inner()
            .credit(monitor, slot.as_unix_millis(), now.as_unix_millis());
    }

    /// The figures over `window`, at most [`MAX_WINDOW`].
    pub fn throughput(&self, window: Duration) -> Throughput {
        let now = self.clock.now();
        self.inner().throughput(window, now.as_unix_millis())
    }
}

#[derive(Debug, Default)]
struct Inner {
    /// When the engine started scheduling, while it runs.
    started_at: Option<i64>,
    booked: HashMap<u64, Slots>,
    /// Bookings ended within the history kept.
    ended: Vec<Slots>,
    next_key: u64,
    /// Sum of the rates booked.
    booked_rate: u64,
    monitors: HashMap<MonitorId, Seen>,
    /// Results stored, by the second of their slot.
    results: BTreeMap<i64, u64>,
    /// When old history was last forgotten.
    pruned_at: i64,
}

/// A booking's slots: `first`, then every `every`, those from `from` and
/// before `until`. All in Unix milliseconds.
#[derive(Debug, Clone, Copy)]
struct Slots {
    monitor: MonitorId,
    first: i64,
    every: i64,
    from: i64,
    until: Option<i64>,
    rate: u64,
}

impl Slots {
    /// Slots in `[a, b)`.
    fn count(&self, a: i64, b: i64) -> u64 {
        let lo = a.max(self.from);
        let hi = self.until.map_or(b, |until| until.min(b));
        if hi <= lo {
            return 0;
        }
        // Slots before `x`, for `x >= first`.
        let before = |x: i64| (x - self.first + self.every - 1).div_euclid(self.every);
        u64::try_from(before(hi) - before(lo)).unwrap_or(0)
    }

    /// The last slot counted, if any, when the booking ends at `until`.
    fn last_before(&self, until: i64) -> Option<i64> {
        if until <= self.from {
            return None;
        }
        let k = (until - 1 - self.first).div_euclid(self.every);
        let slot = self.first + k * self.every;
        (slot >= self.from).then_some(slot)
    }
}

/// What the ledger remembers of one monitor across its bookings.
#[derive(Debug, Default, Clone, Copy)]
struct Seen {
    /// The last slot an ended booking counted.
    counted_through: Option<i64>,
    /// The last slot a result was credited to.
    last_credited: Option<i64>,
}

impl Inner {
    fn book(&mut self, monitor: MonitorId, interval: Interval, first: Timestamp) -> Booking {
        let first = first.as_unix_millis();
        let seen = self.monitors.entry(monitor).or_default();
        let from = seen
            .counted_through
            .map_or(first, |counted| first.max(counted + 1));
        let slots = Slots {
            monitor,
            first,
            every: i64::from(interval.as_secs()) * 1000,
            from,
            until: None,
            rate: rate_per_minute(interval),
        };
        let key = self.next_key;
        self.next_key += 1;
        self.booked_rate += slots.rate;
        self.booked.insert(key, slots);
        Booking { key, interval }
    }

    fn end(&mut self, booking: Booking, end: End, now: i64) {
        let Some(mut slots) = self.booked.remove(&booking.key) else {
            return;
        };
        self.booked_rate -= slots.rate;
        self.prune_now_and_then(now);
        let until = match end {
            End::Changed { pending } => pending.as_unix_millis(),
            End::Abandoned => now + 1,
        };
        slots.until = Some(until);
        if let Some(last) = slots.last_before(until) {
            let seen = self.monitors.entry(slots.monitor).or_default();
            seen.counted_through = seen.counted_through.max(Some(last));
        }
        if slots.from < until {
            self.ended.push(slots);
        }
    }

    fn credit(&mut self, monitor: MonitorId, slot: i64, now: i64) {
        let seen = self.monitors.entry(monitor).or_default();
        // A slot run again, such as after a panic, is credited once.
        if seen.last_credited == Some(slot) {
            return;
        }
        seen.last_credited = Some(slot);
        *self.results.entry(slot.div_euclid(1000)).or_default() += 1;
        self.prune_now_and_then(now);
    }

    fn throughput(&mut self, window: Duration, now: i64) -> Throughput {
        self.prune(now);
        let booked_per_minute = self.booked_rate as f64 / RATE_SCALE as f64;
        let Some(started_at) = self.started_at else {
            return Throughput {
                started: false,
                span: Duration::ZERO,
                expected: 0,
                stored: 0,
                booked_per_minute,
            };
        };
        // Whole seconds, so results, kept by the second, match the slots.
        let settle = SETTLE.as_millis() as i64;
        let window = window.min(MAX_WINDOW).as_secs() as i64 * 1000;
        let b = (now - settle).div_euclid(1000) * 1000;
        let a = (b - window).max((started_at + 999).div_euclid(1000) * 1000);
        if b <= a {
            return Throughput {
                started: true,
                span: Duration::ZERO,
                expected: 0,
                stored: 0,
                booked_per_minute,
            };
        }
        let expected = self
            .booked
            .values()
            .chain(&self.ended)
            .map(|slots| slots.count(a, b))
            .sum();
        let stored = self.results.range(a / 1000..b / 1000).map(|(_, n)| n).sum();
        Throughput {
            started: true,
            span: Duration::from_millis(u64::try_from(b - a).unwrap_or(0)),
            expected,
            stored,
            booked_per_minute,
        }
    }

    /// Prunes at most once a minute, so the history stays bounded whether
    /// or not anything reads the figures.
    fn prune_now_and_then(&mut self, now: i64) {
        if now.abs_diff(self.pruned_at) >= 60_000 {
            self.prune(now);
        }
    }

    /// Forgets what is older than the history kept.
    fn prune(&mut self, now: i64) {
        self.pruned_at = now;
        let oldest = now - KEEP_MS;
        let oldest_second = oldest.div_euclid(1000);
        while let Some(entry) = self.results.first_entry()
            && *entry.key() < oldest_second
        {
            entry.remove();
        }
        self.ended
            .retain(|slots| slots.until.is_some_and(|until| until > oldest));
        let booked: HashSet<MonitorId> = self.booked.values().map(|s| s.monitor).collect();
        self.monitors.retain(|id, seen| {
            booked.contains(id)
                || seen.counted_through.is_some_and(|at| at > oldest)
                || seen.last_credited.is_some_and(|at| at > oldest)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;
    const W: Duration = Duration::from_secs(300);
    const LONG: Duration = Duration::from_secs(900);

    fn interval(secs: u32) -> Interval {
        Interval::from_secs(secs).unwrap()
    }

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_unix_millis(ms)
    }

    /// A ledger started at `T`, read at `now`.
    const T: i64 = 1_700_000_000_000;

    fn started() -> Inner {
        Inner {
            started_at: Some(T),
            ..Inner::default()
        }
    }

    #[test]
    fn rates_are_checks_per_minute() {
        assert_eq!(rate_per_minute(interval(20)), 3 * RATE_SCALE);
        assert_eq!(rate_per_minute(interval(60)), RATE_SCALE);
        assert_eq!(rate_per_minute(Interval::MAX), 694_444);
        assert_eq!(rate_per_minute(interval(70)), 857_142_857);
    }

    #[test]
    fn nothing_until_started_and_settled() {
        let mut ledger = Inner::default();
        ledger.book(MonitorId(1), interval(20), ts(T));
        let figures = ledger.throughput(W, T + 30 * MIN);
        assert!(!figures.started);
        assert_eq!((figures.expected, figures.span), (0, Duration::ZERO));
        assert!((figures.booked_per_minute - 3.0).abs() < 1e-9);

        let mut ledger = started();
        ledger.book(MonitorId(1), interval(20), ts(T));
        // Slots from the start are not settled yet.
        let figures = ledger.throughput(W, T + 90_000);
        assert!(figures.started);
        assert_eq!(figures.span, Duration::ZERO);
        // A minute after that, they are.
        let figures = ledger.throughput(W, T + 90_000 + MIN);
        assert_eq!(figures.span, Duration::from_secs(60));
        assert_eq!(figures.expected, 3);
        // Later, the window is the one asked for.
        let figures = ledger.throughput(W, T + 30 * MIN + 500);
        assert_eq!(figures.span, W);
        assert_eq!(figures.expected, 15);
    }

    /// Regression: one 60 s monitor read 0.95 expected a minute over a
    /// 315 s window, below the watchdog's floor of 1, so a node storing
    /// nothing never paged.
    #[test]
    fn one_minutely_monitor_expects_one_a_minute() {
        let mut ledger = started();
        ledger.book(MonitorId(1), interval(60), ts(T + 7_123));
        for k in 0..200 {
            let figures = ledger.throughput(W, T + 20 * MIN + k * 21_000 + k);
            assert_eq!(figures.span, W);
            let per_minute = figures.expected as f64 / (figures.span.as_secs_f64() / 60.0);
            assert!((per_minute - 1.0).abs() < 1e-9, "{per_minute}");
            assert_eq!(figures.stored, 0);
        }
    }

    #[test]
    fn results_count_for_their_slot_whenever_stored() {
        let mut ledger = started();
        let first = T + 10 * MIN;
        ledger.book(MonitorId(1), interval(960), ts(first));
        // Stored 59 s after its slot.
        ledger.credit(MonitorId(1), first, first + 59_000);
        // Once settled, the slot and its result are in the window.
        let figures = ledger.throughput(W, first + 91_000);
        assert_eq!((figures.expected, figures.stored), (1, 1));
        // A slot run twice is credited once.
        ledger.credit(MonitorId(1), first, first + 60_000);
        let figures = ledger.throughput(W, first + 91_000);
        assert_eq!((figures.expected, figures.stored), (1, 1));
    }

    /// Regression (item C): a pause committed while a resume's write was
    /// stuck retired the slots that came due meanwhile, which never ran,
    /// into the expected results.
    #[test]
    fn a_change_drops_the_slots_never_started() {
        let mut ledger = started();
        let first = T + 10 * MIN;
        let booking = ledger.book(MonitorId(1), interval(20), ts(first));
        // Stuck until the pause, 5 s after a slot, 7 slots later.
        ledger.end(
            booking,
            End::Changed { pending: ts(first) },
            first + 6 * 20_000 + 5_000,
        );
        let figures = ledger.throughput(LONG, first + 10 * MIN);
        assert_eq!(figures.expected, 0);
        assert_eq!(figures.booked_per_minute, 0.0);
    }

    #[test]
    fn an_abandoned_booking_keeps_its_due_slots() {
        let mut ledger = started();
        let first = T + 10 * MIN;
        let booking = ledger.book(MonitorId(1), interval(20), ts(first));
        ledger.end(booking, End::Abandoned, first + 6 * 20_000 + 5_000);
        let figures = ledger.throughput(LONG, first + 10 * MIN);
        assert_eq!(figures.expected, 7);
    }

    /// Regression (item D): an interval change at a slot both grids share
    /// counted that slot in the old booking and again in the new one.
    #[test]
    fn a_slot_counts_once_across_bookings() {
        let mut ledger = started();
        let first = T + 10 * MIN;
        let old = ledger.book(MonitorId(1), interval(40), ts(first));
        // Ran at first and first + 40 s; at first + 80 s, the change wins.
        let shared = first + 80_000;
        ledger.end(
            old,
            End::Changed {
                pending: ts(shared),
            },
            shared,
        );
        ledger.book(MonitorId(1), interval(20), ts(shared));
        let figures = ledger.throughput(LONG, first + 80_000 + 4 * MIN + 91_000);
        // 2 old slots, then shared, +20, ..., up to 4 minutes on: 13.
        assert_eq!(figures.expected, 2 + 13);

        // An abandoned booking's last slot is not counted again by the
        // one that replaces it, even when it is booked again.
        let mut ledger = started();
        let old = ledger.book(MonitorId(1), interval(20), ts(first));
        ledger.end(old, End::Abandoned, first);
        ledger.book(MonitorId(1), interval(20), ts(first));
        let figures = ledger.throughput(W, first + 91_000);
        assert_eq!(figures.expected, 1);
    }

    #[test]
    fn old_history_is_forgotten() {
        let mut ledger = started();
        let booking = ledger.book(MonitorId(1), interval(20), ts(T));
        ledger.credit(MonitorId(1), T, T);
        ledger.end(
            booking,
            End::Changed {
                pending: ts(T + 20_000),
            },
            T + 1,
        );
        let later = T + 60 * MIN;
        ledger.credit(MonitorId(2), later, later);
        ledger.throughput(W, later);
        assert!(ledger.ended.is_empty());
        assert_eq!(ledger.results.len(), 1);
        assert!(!ledger.monitors.contains_key(&MonitorId(1)));
    }

    /// With no witness, nothing reads the figures: history is forgotten
    /// all the same.
    #[test]
    fn history_stays_bounded_unread() {
        let mut ledger = started();
        for k in 0..2_000 {
            let now = T + k * 20_000;
            let id = MonitorId(k as u64);
            let booking = ledger.book(id, interval(20), ts(now));
            ledger.credit(id, now, now);
            ledger.end(
                booking,
                End::Changed {
                    pending: ts(now + 20_000),
                },
                now + 1,
            );
        }
        // 17½ minutes kept, at one booking and one result each 20 s, and
        // up to a minute more between prunes.
        assert!(ledger.ended.len() <= 60, "{}", ledger.ended.len());
        assert!(ledger.monitors.len() <= 60, "{}", ledger.monitors.len());
        assert!(ledger.results.len() <= 60, "{}", ledger.results.len());
    }
}
