//! The handle the API uses to tell the engine about changes, and its stats.

use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{mpsc, oneshot};
use uptimefish_core::{CheckResult, MonitorId, Timestamp};

use crate::ledger::{Ledger, Throughput};

/// A change the API reports.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Changed(MonitorId),
    Removed(MonitorId),
    Heartbeat(MonitorId, Timestamp),
    MaintenanceChanged,
    AgentResult(Box<CheckResult>, AgentAck),
    CheckNow(MonitorId, CheckRequest),
}

/// A request to check a monitor now. The monitor's task answers it with
/// the result of a check that started after it arrived. Dropped without an
/// answer, whoever asked learns that no check was run.
#[derive(Debug)]
pub(crate) struct CheckRequest(oneshot::Sender<CheckResult>);

impl CheckRequest {
    pub(crate) fn new() -> (Self, oneshot::Receiver<CheckResult>) {
        let (reply, result) = oneshot::channel();
        (Self(reply), result)
    }

    /// Answers with `result`. Nobody may be waiting for it any more, which
    /// is no error: the check was still asked for.
    pub(crate) fn answer(self, result: CheckResult) {
        let _ = self.0.send(result);
    }
}

/// Requests carry no data worth comparing.
impl PartialEq for CheckRequest {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for CheckRequest {}

/// The most agent results the engine holds queued or in progress at once,
/// across all agents: ten full batches. A batch that would take it past
/// this is refused whole, before any of it is queued, so a storage outage
/// or a flood of retries cannot grow the queue without bound. The agent
/// sends it again later.
pub const MAX_QUEUED_AGENT_RESULTS: usize = 10 * uptimefish_core::agent::MAX_BATCH_RESULTS;

/// One agent result's share of its batch's confirmation. The monitor's
/// task calls [`AgentAck::done`] once it has handled the result. Dropped
/// without that, as when the engine stops first, the batch counts as not
/// handled.
#[derive(Debug)]
pub(crate) struct AgentAck {
    batch: Arc<BatchAck>,
    /// The monitor the result is for.
    monitor: MonitorId,
    done: bool,
    /// The handle's count of agent results queued or in progress, which
    /// this one leaves when it is dropped.
    queued: Arc<AtomicUsize>,
}

/// Answers the batch's waiter once every [`AgentAck`] is gone: `true` if
/// each result was handled, `false` if any was not.
#[derive(Debug)]
struct BatchAck {
    failed: AtomicBool,
    /// Monitors with a result in the batch that was not handled.
    failed_monitors: Mutex<HashSet<MonitorId>>,
    reply: Mutex<Option<oneshot::Sender<bool>>>,
}

impl BatchAck {
    fn fail(&self, monitor: MonitorId) {
        self.failed.store(true, Ordering::SeqCst);
        if let Ok(mut failed) = self.failed_monitors.lock() {
            failed.insert(monitor);
        }
    }
}

impl AgentAck {
    /// Records how the result was handled: `true` once it is stored, or
    /// deliberately dropped (its monitor is gone, paused or no longer on
    /// that agent); `false` if it could not be stored and should be sent
    /// again.
    pub(crate) fn done(mut self, handled: bool) {
        if !handled {
            self.batch.fail(self.monitor);
        }
        self.done = true;
    }

    /// Whether an earlier result of the same delivery for the same monitor
    /// was not handled. The monitor's task then leaves this one unapplied,
    /// so the batch is sent again and the monitor's results are applied in
    /// order: applying a later result after an earlier one failed would
    /// make the retried earlier one look stale. Other monitors' results in
    /// the delivery are not held back.
    pub(crate) fn monitor_failed(&self) -> bool {
        self.batch
            .failed_monitors
            .lock()
            .map_or(true, |failed| failed.contains(&self.monitor))
    }
}

impl Drop for AgentAck {
    fn drop(&mut self) {
        if !self.done {
            self.batch.fail(self.monitor);
        }
        self.queued.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Acknowledgements carry no data worth comparing.
impl PartialEq for AgentAck {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for AgentAck {}

impl Drop for BatchAck {
    fn drop(&mut self) {
        let reply = self.reply.lock().map(|mut reply| reply.take());
        if let Ok(Some(reply)) = reply {
            let _ = reply.send(!self.failed.load(Ordering::SeqCst));
        }
    }
}

/// Tells a running engine about changes. Cheap to clone. Calls never block;
/// they queue for the engine and are dropped once it has stopped.
///
/// The methods match the API's `MonitorEvents` trait, so the server
/// implements it by forwarding.
#[derive(Debug, Clone)]
pub struct EngineHandle {
    suspend: crate::Suspend,
    commands: mpsc::UnboundedSender<Command>,
    counters: Arc<Counters>,
    ledger: Arc<Ledger>,
    /// Agent results queued or in progress, at most
    /// [`MAX_QUEUED_AGENT_RESULTS`].
    agent_queue: Arc<AtomicUsize>,
}

impl EngineHandle {
    pub(crate) fn new(
        commands: mpsc::UnboundedSender<Command>,
        counters: Arc<Counters>,
        ledger: Arc<Ledger>,
        suspend: crate::Suspend,
    ) -> Self {
        Self {
            suspend,
            commands,
            counters,
            ledger,
            agent_queue: Arc::default(),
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
        if !self.suspend.heartbeats {
            self.send(Command::Heartbeat(id, at));
        }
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
    ///
    /// The future resolves to `true` once every result has been stored (and
    /// applied, if it was the newest) or deliberately dropped, and to
    /// `false` if any could not be stored or the engine stopped first. Only
    /// then is it safe to forget the batch; on `false`, have it sent again.
    /// Storing a result twice is harmless: storage keeps one copy of an
    /// agent's result, and a result no newer than one applied changes no
    /// state.
    ///
    /// Suspended agents receive `false` for every nonempty batch without queuing it.
    /// If taking the results would leave more than
    /// [`MAX_QUEUED_AGENT_RESULTS`] queued or in progress, none is queued
    /// and the future resolves to `false` at once.
    pub fn agent_results(
        &self,
        results: impl IntoIterator<Item = CheckResult>,
    ) -> impl Future<Output = bool> + Send + 'static {
        let results: Vec<CheckResult> = results.into_iter().collect();
        let (reply, handled) = oneshot::channel();
        if self.suspend.agents && !results.is_empty() {
            drop(reply);
        } else if self.reserve_agent_results(results.len()) {
            let batch = Arc::new(BatchAck {
                failed: AtomicBool::new(false),
                failed_monitors: Mutex::default(),
                reply: Mutex::new(Some(reply)),
            });
            for result in results {
                let ack = AgentAck {
                    batch: batch.clone(),
                    monitor: result.monitor,
                    done: false,
                    queued: self.agent_queue.clone(),
                };
                self.send(Command::AgentResult(Box::new(result), ack));
            }
        } else {
            tracing::warn!(
                results = results.len(),
                "too many agent results queued; batch refused"
            );
            drop(reply);
        }
        async move { handled.await.unwrap_or(false) }
    }

    /// Checks a monitor now, besides its schedule. See the crate docs on
    /// checks on request.
    ///
    /// The request is queued by the call itself, so dropping the future
    /// does not take it back. The future resolves to the result once the
    /// check has gone through the pipeline: stored and applied to the state,
    /// with any incident opened or resolved. It gives the result even when
    /// storage refused it, as the check did run. It resolves to `None` when
    /// no check was run: the engine has stopped, or stops first; it has no
    /// such monitor, or the monitor is paused, suspended, a heartbeat, run by
    /// an agent, or of a type this node cannot check;
    /// [`LimitsSource::admit_check`](crate::LimitsSource::admit_check)
    /// refused it; or the monitor was deleted before its result was stored.
    ///
    /// It can take as long as the check, a check already running for the
    /// monitor, and the wait for a permit together, or longer while the
    /// monitor's settings cannot be read from storage, so bound the wait.
    /// Requests are not limited here: whoever passes on people's requests
    /// limits how often one monitor is checked.
    pub fn check_now(
        &self,
        id: MonitorId,
    ) -> impl Future<Output = Option<CheckResult>> + Send + 'static {
        let (request, result) = CheckRequest::new();
        self.send(Command::CheckNow(id, request));
        async move { result.await.ok() }
    }

    /// Counts `count` more agent results as queued, unless that would pass
    /// [`MAX_QUEUED_AGENT_RESULTS`]. Each [`AgentAck`] gives its place back
    /// when dropped.
    fn reserve_agent_results(&self, count: usize) -> bool {
        let mut queued = self.agent_queue.load(Ordering::SeqCst);
        loop {
            let Some(total) = queued
                .checked_add(count)
                .filter(|&total| total <= MAX_QUEUED_AGENT_RESULTS)
            else {
                return false;
            };
            match self.agent_queue.compare_exchange_weak(
                queued,
                total,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(now) => queued = now,
            }
        }
    }

    /// Whether the engine is scheduling checks: it has loaded its monitors
    /// and has not begun to stop. False while it loads and once it stops.
    pub fn scheduling(&self) -> bool {
        self.ledger.started()
    }

    /// Whether this engine has successfully claimed the initial outbox
    /// backlog, including any retries needed after journal replay.
    pub fn replay_claimed(&self) -> bool {
        self.counters.replay_claimed.load(Ordering::Acquire)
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
    /// Slots skipped due to scheduling delays or admission limits since start.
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
    /// Alerts this engine's claims found never sent and past the replay
    /// window, since start: each was raised by another engine, which
    /// stopped before handling it, and is now lost. Each is counted by one
    /// engine only, and logged.
    pub alerts_expired_unsent: u64,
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
    pub replay_claimed: AtomicBool,
    pub monitors_scheduled: AtomicU64,
    pub checks_in_flight: AtomicU64,
    pub checks_completed: AtomicU64,
    pub skipped_slots: AtomicU64,
    pub notifications_sent: AtomicU64,
    pub notification_failures: AtomicU64,
    pub check_results_stored: AtomicU64,
    pub emails_sent: AtomicU64,
    pub email_failures: AtomicU64,
    pub alerts_expired_unsent: AtomicU64,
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
            alerts_expired_unsent: get(&self.alerts_expired_unsent),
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

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn forwards_commands_and_reports_counters() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let counters = Arc::new(Counters::default());
        let ledger = Arc::new(Ledger::new(Arc::new(crate::SystemClock)));
        let handle = EngineHandle::new(tx, counters.clone(), ledger.clone(), Default::default());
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
        let handled = handle.agent_results([pushed.clone()]);
        assert_eq!(rx.try_recv(), Ok(Command::Changed(MonitorId(1))));
        assert_eq!(rx.try_recv(), Ok(Command::Removed(MonitorId(2))));
        assert_eq!(
            rx.try_recv(),
            Ok(Command::Heartbeat(
                MonitorId(3),
                Timestamp::from_unix_millis(5)
            ))
        );
        let Ok(Command::AgentResult(result, ack)) = rx.try_recv() else {
            panic!("an agent result");
        };
        assert_eq!(*result, pushed);
        ack.done(true);
        assert!(block_on(handled));
        // Not handled, or never reached the engine: not confirmed.
        let handled = handle.agent_results([pushed.clone()]);
        let Ok(Command::AgentResult(_, ack)) = rx.try_recv() else {
            panic!("an agent result");
        };
        drop(ack);
        assert!(!block_on(handled));
        let handled = handle.agent_results([pushed.clone(), pushed.clone()]);
        let (Ok(Command::AgentResult(_, first)), Ok(Command::AgentResult(_, second))) =
            (rx.try_recv(), rx.try_recv())
        else {
            panic!("two agent results");
        };
        first.done(true);
        second.done(false);
        assert!(!block_on(handled));
        // A check asked for resolves with its answer, or without one once
        // the request is dropped.
        let checked = handle.check_now(MonitorId(5));
        let Ok(Command::CheckNow(MonitorId(5), request)) = rx.try_recv() else {
            panic!("a request for a check");
        };
        request.answer(pushed.clone());
        assert_eq!(block_on(checked), Some(pushed.clone()));
        let unanswered = handle.check_now(MonitorId(5));
        drop(rx.try_recv());
        assert_eq!(block_on(unanswered), None);
        // Nothing to handle is handled.
        assert!(block_on(handle.agent_results([])));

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
        assert_eq!(block_on(handle.check_now(MonitorId(1))), None);
        // And agent results are not confirmed.
        assert!(!block_on(handle.agent_results([pushed])));
    }

    #[test]
    fn agent_results_past_the_queue_cap_are_refused_before_queuing() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ledger = Arc::new(Ledger::new(Arc::new(crate::SystemClock)));
        let handle = EngineHandle::new(tx, Arc::default(), ledger, Default::default());
        let pushed = |at| uptimefish_core::CheckResult {
            monitor: MonitorId(1),
            location: uptimefish_core::LocationId(uptimefish_core::AGENT_LOCATION_MIN),
            started_at: Timestamp::from_unix_millis(at),
            elapsed: Duration::from_millis(7),
            outcome: uptimefish_core::Outcome::Up { status: None },
            tls_days_remaining: None,
        };
        let batch = |n: usize| (0..n).map(|i| pushed(i as i64)).collect::<Vec<_>>();

        // The engine is stuck: nothing it is given is handled yet.
        let held = handle.agent_results(batch(MAX_QUEUED_AGENT_RESULTS - 1));
        let mut acks: Vec<AgentAck> = std::iter::from_fn(|| match rx.try_recv() {
            Ok(Command::AgentResult(_, ack)) => Some(ack),
            _ => None,
        })
        .collect();
        assert_eq!(acks.len(), MAX_QUEUED_AGENT_RESULTS - 1);
        // Two more would pass the cap: refused at once, nothing queued.
        assert!(!block_on(handle.agent_results(batch(2))));
        assert!(rx.try_recv().is_err(), "nothing queued");
        // One more fits.
        let last = handle.agent_results(batch(1));
        let Ok(Command::AgentResult(_, ack)) = rx.try_recv() else {
            panic!("queued");
        };
        // Full: a clone of the handle is held to the same cap.
        assert!(!block_on(handle.clone().agent_results(batch(1))));
        assert!(rx.try_recv().is_err());

        // As results are handled, room comes back.
        ack.done(true);
        assert!(block_on(last));
        acks.pop().unwrap().done(true);
        let next = handle.agent_results(batch(2));
        let (Ok(Command::AgentResult(_, a)), Ok(Command::AgentResult(_, b))) =
            (rx.try_recv(), rx.try_recv())
        else {
            panic!("queued");
        };
        a.done(true);
        b.done(true);
        assert!(block_on(next));
        // Dropped unhandled, as when the engine stops, they leave too.
        drop(acks);
        assert!(!block_on(held));
        assert_eq!(handle.agent_queue.load(Ordering::SeqCst), 0);
    }
}
