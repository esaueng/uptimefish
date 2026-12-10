//! The handle the API uses to tell the engine about changes, and its stats.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::mpsc;
use uptimefish_core::{CheckResult, MonitorId, Timestamp};

use crate::ledger::{Ledger, Throughput};

/// A change the API reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Command {
    Changed(MonitorId),
    Removed(MonitorId),
    Heartbeat(MonitorId, Timestamp),
    MaintenanceChanged,
    AgentResult(Box<CheckResult>),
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
    ledger: Arc<Ledger>,
}

impl EngineHandle {
    pub(crate) fn new(
        commands: mpsc::UnboundedSender<Command>,
        counters: Arc<Counters>,
        ledger: Arc<Ledger>,
    ) -> Self {
        Self {
            commands,
            counters,
            ledger,
        }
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

    /// Results an agent pushed, already checked by the API: each for a
    /// monitor assigned to the agent at `result.location`, within the
    /// accepted time window. Each goes to its monitor's task, which applies
    /// them in the order given, so pass each monitor's results oldest
    /// first. See the crate docs on agents.
    pub fn agent_results(&self, results: impl IntoIterator<Item = CheckResult>) {
        for result in results {
            self.send(Command::AgentResult(Box::new(result)));
        }
    }

    /// Current counters, for a health endpoint.
    pub fn stats(&self) -> EngineStats {
        self.counters.snapshot()
    }

    /// Check results the schedule called for and those stored, for the
    /// slots in the `window` (at most 15 minutes) that ended
    /// [`SETTLE`](crate::SETTLE) ago. See [`Throughput`].
    pub fn throughput(&self, window: Duration) -> Throughput {
        self.ledger.throughput(window)
    }

    fn send(&self, command: Command) {
        if let Err(mpsc::error::SendError(command)) = self.commands.send(command) {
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
    /// Results of active checks written to storage since start, including
    /// those in maintenance windows. Overdue heartbeats, which are stored
    /// too, are not counted, and neither is a result whose write failed,
    /// nor one an agent pushed.
    pub check_results_stored: u64,
    /// The subset of `notifications_sent` that went by email.
    pub emails_sent: u64,
    /// The subset of `notification_failures` that were emails.
    pub email_failures: u64,
    /// When the last check finished, if one has since start.
    pub last_check_at: Option<Timestamp>,
    /// When the last notification was delivered, if one has since start.
    pub last_notification_at: Option<Timestamp>,
    /// When a notification last failed for good, if one has since start.
    pub last_notification_failure_at: Option<Timestamp>,
    /// When the last email was delivered, if one has since start.
    pub last_email_at: Option<Timestamp>,
    /// When an email last failed for good, if one has since start.
    pub last_email_failure_at: Option<Timestamp>,
}

/// The sign bit, flipped to keep signed times in unsigned order.
const SIGN: u64 = 1 << 63;

#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub monitors_scheduled: AtomicU64,
    pub checks_in_flight: AtomicU64,
    pub checks_completed: AtomicU64,
    pub skipped_slots: AtomicU64,
    pub notifications_sent: AtomicU64,
    pub notification_failures: AtomicU64,
    pub check_results_stored: AtomicU64,
    pub emails_sent: AtomicU64,
    pub email_failures: AtomicU64,
    /// Times as [`Counters::stamp`] keeps them; 0 for never.
    pub last_check_at: AtomicU64,
    pub last_notification_at: AtomicU64,
    pub last_notification_failure_at: AtomicU64,
    pub last_email_at: AtomicU64,
    pub last_email_failure_at: AtomicU64,
}

impl Counters {
    pub(crate) fn snapshot(&self) -> EngineStats {
        let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
        let at = |n: &AtomicU64| match n.load(Ordering::Relaxed) {
            0 => None,
            #[allow(clippy::cast_possible_wrap)]
            kept => Some(Timestamp::from_unix_millis((kept ^ SIGN) as i64)),
        };
        EngineStats {
            monitors_scheduled: get(&self.monitors_scheduled),
            checks_in_flight: get(&self.checks_in_flight),
            checks_completed: get(&self.checks_completed),
            skipped_slots: get(&self.skipped_slots),
            notifications_sent: get(&self.notifications_sent),
            notification_failures: get(&self.notification_failures),
            check_results_stored: get(&self.check_results_stored),
            emails_sent: get(&self.emails_sent),
            email_failures: get(&self.email_failures),
            last_check_at: at(&self.last_check_at),
            last_notification_at: at(&self.last_notification_at),
            last_notification_failure_at: at(&self.last_notification_failure_at),
            last_email_at: at(&self.last_email_at),
            last_email_failure_at: at(&self.last_email_failure_at),
        }
    }

    /// Records `now` in `slot`, unless a later time is already there:
    /// deliveries finish out of order. Times are kept as unsigned numbers in
    /// the same order (the sign bit flipped), so 0 can mean never while the
    /// epoch and earlier times stay representable.
    pub fn stamp(slot: &AtomicU64, now: Timestamp) {
        #[allow(clippy::cast_sign_loss)]
        let kept = now.as_unix_millis() as u64 ^ SIGN;
        slot.fetch_max(kept, Ordering::Relaxed);
    }

    /// A notification delivered at `now`.
    pub fn delivered(&self, email: bool, now: Timestamp) {
        Self::add(&self.notifications_sent, 1);
        Self::stamp(&self.last_notification_at, now);
        if email {
            Self::add(&self.emails_sent, 1);
            Self::stamp(&self.last_email_at, now);
        }
    }

    /// A notification that failed for good at `now`.
    pub fn failed(&self, email: bool, now: Timestamp) {
        Self::add(&self.notification_failures, 1);
        Self::stamp(&self.last_notification_failure_at, now);
        if email {
            Self::add(&self.email_failures, 1);
            Self::stamp(&self.last_email_failure_at, now);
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
    use crate::Clock;

    #[test]
    fn forwards_commands_and_reports_counters() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let counters = Arc::new(Counters::default());
        let ledger = Arc::new(Ledger::new(Arc::new(crate::SystemClock)));
        let handle = EngineHandle::new(tx, counters.clone(), ledger.clone());
        handle.monitor_changed(MonitorId(1));
        handle.monitor_removed(MonitorId(2));
        handle.heartbeat(MonitorId(3), Timestamp::from_unix_millis(5));
        let pushed = uptimefish_core::CheckResult {
            monitor: MonitorId(4),
            location: uptimefish_core::LocationId(uptimefish_core::AGENT_LOCATION_MIN),
            started_at: Timestamp::from_unix_millis(6),
            elapsed: Duration::from_millis(7),
            outcome: uptimefish_core::Outcome::Up { status: None },
            tls_days_remaining: None,
        };
        handle.agent_results([pushed.clone()]);
        assert_eq!(rx.try_recv(), Ok(Command::Changed(MonitorId(1))));
        assert_eq!(rx.try_recv(), Ok(Command::Removed(MonitorId(2))));
        assert_eq!(
            rx.try_recv(),
            Ok(Command::Heartbeat(
                MonitorId(3),
                Timestamp::from_unix_millis(5)
            ))
        );
        assert_eq!(rx.try_recv(), Ok(Command::AgentResult(Box::new(pushed))));

        let window = Duration::from_secs(300);
        assert!(!handle.throughput(window).started);
        ledger.start();
        let now = crate::SystemClock.now();
        let interval = |secs| uptimefish_core::Interval::from_secs(secs).unwrap();
        ledger.book(MonitorId(1), interval(20), now);
        ledger.book(MonitorId(2), interval(300), now);
        let throughput = handle.throughput(window);
        assert!((throughput.booked_per_minute - 3.2).abs() < 1e-9);
        assert!(throughput.started);
        Counters::add(&counters.check_results_stored, 2);
        assert_eq!(handle.stats().check_results_stored, 2);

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
