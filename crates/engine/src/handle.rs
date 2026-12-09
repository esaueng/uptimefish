//! The handle the API uses to tell the engine about changes, and its stats.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use tokio::sync::mpsc;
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

    /// Check results this node should store per minute, from what it has
    /// scheduled now: the sum of `60 / interval` over every monitor with an
    /// active check booked.
    ///
    /// That is the monitors that are not paused and whose check type this
    /// node can run. Monitors in a maintenance window count, because their
    /// results are still stored. Heartbeat monitors do not: they store a
    /// result only when a ping is overdue. A monitor whose reload is waiting
    /// to be retried still counts, as storage failing should show as a drop
    /// in [`EngineStats::results_stored`] rather than a lower expectation.
    pub fn expected_results_per_minute(&self) -> f64 {
        // Exact as an f64 up to 2^53 / RATE_SCALE, far above any real total.
        let scaled = self.counters.expected_rate.load(Ordering::Relaxed) as f64;
        scaled / RATE_SCALE as f64
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            tracing::debug!(?command, "engine stopped; change ignored");
        }
    }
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
    /// Check results written to storage since start: active checks,
    /// including those in maintenance windows, and overdue heartbeats. A
    /// result whose write failed is not counted.
    pub results_stored: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub monitors_scheduled: AtomicU64,
    pub checks_in_flight: AtomicU64,
    pub checks_completed: AtomicU64,
    pub skipped_slots: AtomicU64,
    pub notifications_sent: AtomicU64,
    pub notification_failures: AtomicU64,
    pub results_stored: AtomicU64,
    /// Sum of [`rate_per_minute`] over the active checks booked now.
    pub expected_rate: AtomicU64,
}

/// [`Counters::expected_rate`] counts checks per minute in units of
/// 1 / `RATE_SCALE`.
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
            results_stored: get(&self.results_stored),
        }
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

        Counters::add(&counters.expected_rate, rate_per_minute(interval(20)));
        Counters::add(&counters.expected_rate, rate_per_minute(interval(300)));
        assert!((handle.expected_results_per_minute() - 3.2).abs() < 1e-9);
        Counters::add(&counters.results_stored, 2);
        assert_eq!(handle.stats().results_stored, 2);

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
