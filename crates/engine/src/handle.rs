//! The handle the API uses to tell the engine about changes, and its stats.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::mpsc;
use tokio::time::Instant;
use uptimefish_core::{Interval, MonitorId, Timestamp};

/// A change the API reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    Changed(MonitorId),
    Removed(MonitorId),
    Heartbeat(MonitorId, Timestamp),
    MaintenanceChanged,
}

/// Tells a running engine about changes. Cheap to clone. Calls never block;
/// they queue for the engine and are dropped once it has stopped.
///
/// The methods match the API's `MonitorEvents` trait, so the server
/// implements it by forwarding.
#[derive(Debug, Clone)]
pub struct EngineHandle {
    commands: mpsc::UnboundedSender<Command>,
    counters: Arc<Counters>,
}

impl EngineHandle {
    pub(crate) fn new(commands: mpsc::UnboundedSender<Command>, counters: Arc<Counters>) -> Self {
        Self { commands, counters }
    }

    /// A monitor was created or edited, including paused or resumed. The
    /// engine reloads it from storage.
    pub fn monitor_changed(&self, id: MonitorId) {
        self.send(Command::Changed(id));
    }

    /// A monitor was deleted. The engine stops scheduling it.
    pub fn monitor_removed(&self, id: MonitorId) {
        self.send(Command::Removed(id));
    }

    /// A heartbeat ping arrived at `at` and is already stored. The engine
    /// moves the monitor's deadline and observes it up.
    pub fn heartbeat(&self, id: MonitorId, at: Timestamp) {
        self.send(Command::Heartbeat(id, at));
    }

    /// A maintenance window was created, changed or deleted. The engine
    /// reloads the windows.
    pub fn maintenance_changed(&self) {
        self.send(Command::MaintenanceChanged);
    }

    /// Current counters, for a health endpoint.
    pub fn stats(&self) -> EngineStats {
        self.counters.snapshot()
    }

    /// Running totals of the check results stored and the check results
    /// the schedule called for, for comparing the two over any window.
    pub fn throughput(&self) -> Throughput {
        let (expected, rate) = self.counters.expected();
        Throughput {
            started: self.counters.started.load(Ordering::Relaxed),
            stored: self.counters.check_results_stored.load(Ordering::Relaxed),
            expected: expected as f64,
            expected_per_minute: rate as f64 / RATE_SCALE as f64,
        }
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            tracing::debug!(?command, "engine stopped; change ignored");
        }
    }
}

/// What the engine stored, against what its schedule called for.
///
/// Both totals cover the same monitors: those with an active check booked,
/// which are the monitors that are not paused and whose check type this
/// node can run. Monitors in a maintenance window count, because their
/// results are still stored. Heartbeat monitors count in neither: they
/// store a result only when a ping is overdue. So over any window, a healthy
/// node's growth in `stored` is close to its growth in `expected`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Throughput {
    /// Whether the engine has loaded its monitors and is scheduling them.
    /// Before that, both totals stay at 0.
    pub started: bool,
    /// [`EngineStats::check_results_stored`].
    pub stored: u64,
    /// Check results the schedule called for since start, a whole number:
    /// each booked check adds 1 as each of its slots comes due, counted
    /// from the booking (its first slot, then every interval), whatever its
    /// task does. So `stored` keeps step with it in any window, behind only
    /// by the checks still running, and a check whose first slot is still
    /// to come adds nothing. A task that is stuck, on a storage write or a
    /// reload waiting to be retried, or whose checks panic, still adds its
    /// slots, so its missing results show as a drop in `stored`. Slots of
    /// a booking since dropped or replaced stay counted.
    pub expected: f64,
    /// Check results the schedule calls for per minute: the sum of
    /// `60 / interval` over the active checks booked, including those whose
    /// first slot is still to come.
    pub expected_per_minute: f64,
}

/// A snapshot of what the engine is doing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct EngineStats {
    /// Monitors with a check or heartbeat deadline scheduled.
    pub monitors_scheduled: u64,
    /// Checks running now.
    pub checks_in_flight: u64,
    /// Checks finished since start.
    pub checks_completed: u64,
    /// Slots skipped because a monitor fell behind, since start.
    pub skipped_slots: u64,
    /// Notifications delivered since start.
    pub notifications_sent: u64,
    /// Notifications that failed for good, after any retries, since start.
    pub notification_failures: u64,
    /// Results of active checks written to storage since start, including
    /// those in maintenance windows. Overdue heartbeats, which are stored
    /// too, are not counted, and neither is a result whose write failed.
    pub check_results_stored: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    /// Set once the monitors are loaded and scheduled, until shutdown.
    pub started: AtomicBool,
    pub monitors_scheduled: AtomicU64,
    pub checks_in_flight: AtomicU64,
    pub checks_completed: AtomicU64,
    pub skipped_slots: AtomicU64,
    pub notifications_sent: AtomicU64,
    pub notification_failures: AtomicU64,
    pub check_results_stored: AtomicU64,
    expected: Mutex<Expected>,
}

/// One monitor task's booked check, counted in the expected results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Booking {
    key: u64,
    /// Checks per minute, in units of 1 / [`RATE_SCALE`].
    rate: u64,
}

impl Booking {
    pub fn rate(self) -> u64 {
        self.rate
    }
}

/// A booked check's slots: `first`, then every `every`.
#[derive(Debug, Clone, Copy)]
struct Slots {
    first: Instant,
    every: Duration,
    rate: u64,
}

impl Slots {
    /// Slots that have come due by `now`.
    fn due_by(&self, now: Instant) -> u64 {
        if now < self.first {
            return 0;
        }
        let since = (now - self.first).as_nanos();
        let every = self.every.as_nanos().max(1);
        u64::try_from(since / every).unwrap_or(u64::MAX) + 1
    }
}

/// The checks booked now, and the slots of those no longer booked.
#[derive(Debug, Default)]
struct Expected {
    bookings: HashMap<u64, Slots>,
    next_key: u64,
    /// Slots that came due under bookings since replaced or dropped.
    retired: u64,
    /// Sum of the bookings' rates.
    booked: u64,
}

const RATE_SCALE: u64 = 1_000_000_000;

/// One monitor's checks per minute, `60 / interval`, in units of
/// 1 / [`RATE_SCALE`], rounded down by less than one unit.
pub(crate) fn rate_per_minute(interval: Interval) -> u64 {
    60 * RATE_SCALE / u64::from(interval.as_secs())
}

impl Counters {
    fn snapshot(&self) -> EngineStats {
        let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
        EngineStats {
            monitors_scheduled: get(&self.monitors_scheduled),
            checks_in_flight: get(&self.checks_in_flight),
            checks_completed: get(&self.checks_completed),
            skipped_slots: get(&self.skipped_slots),
            notifications_sent: get(&self.notifications_sent),
            notification_failures: get(&self.notification_failures),
            check_results_stored: get(&self.check_results_stored),
        }
    }

    /// Replaces a task's booking, `previous`, with a check every interval
    /// from a first slot, or with none. The slots the old
    /// booking saw come due stay counted.
    pub fn rebook(
        &self,
        previous: Option<Booking>,
        next: Option<(Interval, Instant)>,
    ) -> Option<Booking> {
        let now = Instant::now();
        let mut expected = self.expected.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(previous) = previous
            && let Some(slots) = expected.bookings.remove(&previous.key)
        {
            expected.retired += slots.due_by(now);
            expected.booked -= slots.rate;
        }
        let (interval, first) = next?;
        let slots = Slots {
            first,
            every: interval.duration(),
            rate: rate_per_minute(interval),
        };
        let key = expected.next_key;
        expected.next_key += 1;
        expected.booked += slots.rate;
        expected.bookings.insert(key, slots);
        Some(Booking {
            key,
            rate: slots.rate,
        })
    }

    /// Slots come due so far, and the booked rate.
    fn expected(&self) -> (u64, u64) {
        let now = Instant::now();
        let expected = self.expected.lock().unwrap_or_else(PoisonError::into_inner);
        let due: u64 = expected.bookings.values().map(|s| s.due_by(now)).sum();
        (expected.retired + due, expected.booked)
    }

    pub fn add(counter: &AtomicU64, n: u64) {
        counter.fetch_add(n, Ordering::Relaxed);
    }

    pub fn sub(counter: &AtomicU64, n: u64) {
        counter.fetch_sub(n, Ordering::Relaxed);
    }
}

/// Counts one check in flight until dropped, including when its task is
/// aborted.
pub(crate) struct InFlight(Arc<Counters>);

impl InFlight {
    pub fn start(counters: &Arc<Counters>) -> Self {
        Counters::add(&counters.checks_in_flight, 1);
        Self(counters.clone())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        Counters::sub(&self.0.checks_in_flight, 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interval(secs: u32) -> Interval {
        Interval::from_secs(secs).unwrap()
    }

    #[test]
    fn rates_are_checks_per_minute() {
        assert_eq!(rate_per_minute(interval(20)), 3 * RATE_SCALE);
        assert_eq!(rate_per_minute(interval(60)), RATE_SCALE);
        assert_eq!(rate_per_minute(Interval::MAX), 694_444);
        // 60 / 7 rounds down by less than one unit.
        assert_eq!(rate_per_minute(interval(70)), 857_142_857);
    }

    #[tokio::test(start_paused = true)]
    async fn expected_results_count_slots_as_they_come_due() {
        let counters = Counters::default();
        let total = || counters.expected().0;
        let start = Instant::now();
        let sec = Duration::from_secs(1);
        // Every minute, first due in 2 minutes; every 20 s, due now.
        let slow = counters.rebook(None, Some((interval(60), start + 120 * sec)));
        let fast = counters.rebook(None, Some((interval(20), start)));
        assert_eq!(counters.expected().1, 4 * RATE_SCALE);
        // The fast one's first slot is due at once.
        assert_eq!(total(), 1);
        tokio::time::advance(59 * sec).await;
        assert_eq!(total(), 3);
        tokio::time::advance(61 * sec).await;
        // 7 fast slots (0, 20, ..., 120 s), and the slow one's first.
        assert_eq!(total(), 8);

        // Dropping keeps what came due; one still to come adds nothing.
        counters.rebook(fast, None);
        counters.rebook(slow, None);
        let later = counters.rebook(None, Some((interval(60), Instant::now() + 60 * sec)));
        counters.rebook(later, None);
        tokio::time::advance(300 * sec).await;
        assert_eq!(total(), 8);
        assert_eq!(counters.expected().1, 0);
    }

    #[test]
    fn forwards_commands_and_reports_counters() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let counters = Arc::new(Counters::default());
        let handle = EngineHandle::new(tx, counters.clone());
        handle.monitor_changed(MonitorId(1));
        handle.monitor_removed(MonitorId(2));
        handle.heartbeat(MonitorId(3), Timestamp::from_unix_millis(5));
        assert_eq!(rx.try_recv(), Ok(Command::Changed(MonitorId(1))));
        assert_eq!(rx.try_recv(), Ok(Command::Removed(MonitorId(2))));
        assert_eq!(
            rx.try_recv(),
            Ok(Command::Heartbeat(
                MonitorId(3),
                Timestamp::from_unix_millis(5)
            ))
        );

        assert!(!handle.throughput().started);
        counters.started.store(true, Ordering::Relaxed);
        let now = Instant::now();
        counters.rebook(None, Some((interval(20), now)));
        counters.rebook(None, Some((interval(300), now)));
        assert!((handle.throughput().expected_per_minute - 3.2).abs() < 1e-9);
        Counters::add(&counters.check_results_stored, 2);
        assert_eq!(handle.stats().check_results_stored, 2);
        assert_eq!(handle.throughput().stored, 2);
        assert!(handle.throughput().started);

        let guard = InFlight::start(&counters);
        Counters::add(&counters.skipped_slots, 3);
        assert_eq!(handle.stats().checks_in_flight, 1);
        assert_eq!(handle.stats().skipped_slots, 3);
        drop(guard);
        assert_eq!(handle.stats().checks_in_flight, 0);

        // Once the engine is gone, calls are ignored rather than failing.
        drop(rx);
        handle.monitor_changed(MonitorId(1));
    }
}
