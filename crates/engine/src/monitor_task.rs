//! The task that owns one monitor.
//!
//! It sleeps until the monitor's next slot or heartbeat deadline, runs the
//! check, and feeds the result through the pipeline. Reloads, heartbeats,
//! agents' results, the settings the engine's reconcile read, and removal
//! arrive as messages and are handled between checks, so nothing about one
//! monitor ever runs concurrently. A monitor assigned to an agent has no
//! slot or deadline: only its agent's results move it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uptimefish_core::schedule::{first_due, next_due, slot_start};
use uptimefish_core::{
    Check, CheckResult, Failure, MonitorId, MonitorState, Outcome, Status, Timestamp,
};
use uptimefish_storage::{ACQUIRE_TIMEOUT, MonitorRecord, OUTBOX_REPLAY_WINDOW, Page};

use crate::alert::Alert;
use crate::clock::instant_at;
use crate::engine::Shared;
use crate::handle::{AgentAck, Counters, InFlight};
use crate::ledger::{Booking, End};
use crate::outbox::Unconfirmed;
use crate::pipeline;

/// How long to wait before retrying a reload that storage failed.
const RELOAD_RETRY: Duration = Duration::from_secs(30);
/// The longest a heartbeat deadline waits to read the stored last ping:
/// the storage pool's [`ACQUIRE_TIMEOUT`] for a connection, and 10 s more
/// for the read itself. A read that merely queued for a connection behind
/// a busy pool is not cut off before the pool itself would give up, so it
/// does not turn a ping it would have found into a false miss. A read that
/// takes longer counts as failed, so the miss is counted, at most this
/// late.
pub(crate) const PING_READ_TIMEOUT: Duration =
    ACQUIRE_TIMEOUT.saturating_add(Duration::from_secs(10));

/// How long a transition whose write failed is looked for in the outbox
/// once a lookup finds no row for it (see
/// [`MonitorTask::settle_unconfirmed`]).
const UNCONFIRMED_LOOKUP: Duration = Duration::from_secs(60);
/// How many of a monitor's newest outbox rows that lookup reads. The row
/// is among the newest: the monitor raises no other until its
/// transition's write is retried.
const UNCONFIRMED_ROWS: u32 = 20;
/// The most such transitions a task remembers; older ones are forgotten.
const MAX_UNCONFIRMED: usize = 8;

/// Messages from the engine to a monitor's task.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Msg {
    Reload,
    Heartbeat(Timestamp),
    AgentResult(Box<CheckResult>, AgentAck),
    /// The engine's reconcile read the monitor last updated at this time:
    /// unless that is the update the task holds, it reloads the monitor
    /// and its state.
    Updated(Timestamp),
    /// The engine's reconcile no longer reads the monitor as active: the
    /// task reloads it and its state, and ends if it is gone.
    Gone,
    Remove,
}

/// A monitor and its state, loaded at startup.
pub(crate) struct Loaded {
    pub record: MonitorRecord,
    pub state: MonitorState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    /// Run an active check in the slot at this time.
    Check(Timestamp),
    /// A heartbeat ping is overdue at this time.
    Deadline(Timestamp),
}

pub(crate) struct MonitorTask {
    id: MonitorId,
    shared: Arc<Shared>,
    record: Option<MonitorRecord>,
    state: MonitorState,
    /// Whether `state` came from storage, rather than being the default.
    state_loaded: bool,
    next: Option<Next>,
    /// When a heartbeat monitor was resumed. Its deadline counts from here
    /// if that is later than the last ping.
    resumed_at: Option<Timestamp>,
    /// When the last overdue heartbeat was recorded. The next one is due an
    /// interval later, until a ping arrives. `None` after a restart, when
    /// the saved state stands in for it (see [`MonitorTask::last_miss`]).
    missed_at: Option<Timestamp>,
    retry_reload: Option<Instant>,
    /// A message that arrived while a check waited for a permit. It is
    /// handled before the check is tried again.
    deferred: Option<Option<Msg>>,
    /// Whether this task counts in `monitors_scheduled`.
    counted: bool,
    /// The active check booked in the ledger, if any.
    booking: Option<Booking>,
    /// Whether `record` is a monitor that is active, not paused; shared with
    /// the engine, whose reconcile tells a task that holds one whether
    /// storage still has it.
    active: Arc<AtomicBool>,
    /// The start of the newest result stored for the monitor, once an
    /// agent's result has needed it: read from storage the first time, so
    /// it holds across restarts, then kept up to date here. `None` until
    /// then.
    newest_result: Option<Option<Timestamp>>,
    /// Transitions whose write failed with an outbox row, which may have
    /// committed, and when each failed: looked up before the next
    /// observation is applied (see [`MonitorTask::settle_unconfirmed`]).
    unconfirmed: Vec<(Unconfirmed, Instant)>,
}

impl MonitorTask {
    pub fn new(
        id: MonitorId,
        shared: Arc<Shared>,
        loaded: Option<Loaded>,
        active: Arc<AtomicBool>,
    ) -> Self {
        let (record, state, state_loaded) = match loaded {
            Some(Loaded { record, state }) => (Some(record), state, true),
            None => (None, MonitorState::new(), false),
        };
        Self {
            id,
            shared,
            record,
            state,
            state_loaded,
            next: None,
            resumed_at: None,
            missed_at: None,
            retry_reload: None,
            deferred: None,
            counted: false,
            booking: None,
            active,
            newest_result: None,
            unconfirmed: Vec::new(),
        }
    }

    /// Runs until the monitor is removed or `stop` is cancelled. A task
    /// that first runs after `stop` or `hand_over` was cancelled does
    /// nothing at all: it loads and applies nothing, so it writes nothing.
    pub async fn run(
        mut self,
        mut messages: mpsc::UnboundedReceiver<Msg>,
        stop: CancellationToken,
        hand_over: CancellationToken,
    ) {
        if stop.is_cancelled() || hand_over.is_cancelled() {
            tracing::debug!("engine stopped before the task began; not loading the monitor");
            return;
        }
        match self.record.take() {
            Some(record) => self.apply(record).await,
            None => self.reload().await,
        }
        loop {
            if let Some(msg) = self.deferred.take() {
                if !self.handle(msg).await {
                    return;
                }
                continue;
            }
            let wake = self.wake_at();
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                msg = messages.recv() => if !self.handle(msg).await {
                    return;
                },
                () = sleep_until(wake) => self.wake(&mut messages, &stop).await,
            }
        }
    }

    /// Handles a message. Returns `false` when the task should end.
    async fn handle(&mut self, msg: Option<Msg>) -> bool {
        match msg {
            Some(Msg::Reload) => self.reload().await,
            Some(Msg::Heartbeat(at)) => self.heartbeat(at).await,
            Some(Msg::AgentResult(result, ack)) => {
                // Once this monitor's result in this delivery failed,
                // applying a later one would leave the failed one, when it
                // is sent again, looking older than what was applied, so it
                // would never move the state. Leave the rest for the retry.
                let handled = !ack.monitor_failed() && self.agent_result(*result).await;
                ack.done(handled);
            }
            Some(Msg::Updated(at)) => {
                if self.record.as_ref().map(|r| r.updated_at) != Some(at) {
                    tracing::debug!("monitor updated in storage; reloading it");
                    self.reload_with_state().await;
                }
            }
            Some(Msg::Gone) => {
                tracing::debug!("monitor no longer active in storage; reloading it");
                self.reload_with_state().await;
                if self.record.is_none() && self.retry_reload.is_none() {
                    // Deleted: end as on a reported removal.
                    tracing::debug!("monitor removed");
                    self.set_next(None);
                    return false;
                }
            }
            Some(Msg::Remove) | None => {
                tracing::debug!("monitor removed");
                // A deliberate end: the slots not started were never owed.
                self.set_next(None);
                return false;
            }
        }
        true
    }

    /// When to wake next. While a failed reload waits to be retried, nothing
    /// else runs: the settings in memory may be stale, for example a pause
    /// that has not been read yet.
    fn wake_at(&self) -> Option<Instant> {
        if self.retry_reload.is_some() {
            return self.retry_reload;
        }
        self.next.map(|next| match next {
            Next::Check(at) | Next::Deadline(at) => instant_at(&*self.shared.clock, at),
        })
    }

    async fn wake(
        &mut self,
        messages: &mut mpsc::UnboundedReceiver<Msg>,
        stop: &CancellationToken,
    ) {
        if self.retry_reload.is_some_and(|at| at <= Instant::now()) {
            self.retry_reload = None;
            self.reload().await;
            return;
        }
        match self.next {
            Some(Next::Check(due)) => self.check(due, messages, stop).await,
            Some(Next::Deadline(_)) => self.overdue().await,
            None => {}
        }
    }

    /// Reads the monitor from storage and applies it.
    async fn reload(&mut self) {
        let account = self.record.as_ref().map(|r| r.account);
        let record = match self.shared.store.monitor(account, self.id).await {
            Ok(Some(record)) => record,
            Ok(None) => {
                tracing::debug!("monitor not found or not active; not scheduling it");
                self.record = None;
                self.active.store(false, Ordering::Relaxed);
                self.set_next(None);
                return;
            }
            Err(error) => return self.reload_failed(error),
        };
        if !self.state_loaded {
            match self.shared.store.state(record.account, self.id).await {
                Ok(state) => {
                    let state = state.unwrap_or_default();
                    if state != self.state {
                        // The saved state stands in for the miss this task
                        // counted, as after a restart.
                        self.missed_at = None;
                    }
                    self.state = state;
                    self.state_loaded = true;
                }
                Err(error) => return self.reload_failed(error),
            }
        }
        self.retry_reload = None;
        self.apply(record).await;
    }

    /// Reads the monitor and its saved state from storage, and applies
    /// them. For a change made through another node, which may also have
    /// changed the state, as a change of check kind starts it over: even
    /// when the settings end up as this task holds them, the state it holds
    /// may be one storage has since replaced. Nothing writes the state but
    /// this task and such changes, and this task's writes complete before
    /// it handles a message, so the saved state is never behind it.
    async fn reload_with_state(&mut self) {
        self.state_loaded = false;
        self.reload().await;
    }

    fn reload_failed(&mut self, error: uptimefish_storage::StorageError) {
        tracing::warn!(%error, "could not load the monitor; will retry");
        self.retry_reload = Some(Instant::now() + RELOAD_RETRY);
    }

    /// Takes on `record`'s settings: pauses, resumes and reschedules.
    async fn apply(&mut self, record: MonitorRecord) {
        self.active.store(!record.monitor.paused, Ordering::Relaxed);
        let now = self.shared.clock.now();
        if self.record.as_ref().map(|old| old.location) != Some(record.location) {
            // Results stored while it ran elsewhere are not tracked here, so
            // read the newest again when an agent's result next needs it.
            self.newest_result = None;
        }
        // A change between a heartbeat and an active check starts the state
        // over, as storage did with the change: the failures counted, and
        // any miss this task counted, were the old check's. Doing it here
        // too keeps this task's next write from saving them again.
        let switched = self
            .record
            .as_ref()
            .is_some_and(|old| switched_kind(old, &record));
        if switched {
            tracing::debug!("check kind changed; starting the state over");
            self.state.start_over(now, record.monitor.paused);
            self.missed_at = None;
        }
        // The schedule changes before any write, so a write that hangs
        // cannot leave the expected results out of step with it.
        if record.monitor.paused {
            self.record = Some(record);
            self.set_next(None);
            let pausing = self.state.status != Status::Paused;
            if pausing {
                self.state.pause(now);
            }
            if pausing || switched {
                self.save_state().await;
            }
            tracing::debug!("monitor paused");
            return;
        }
        let resuming = self.state.status == Status::Paused;
        if resuming {
            self.state.resume(now);
            self.resumed_at = Some(now);
        }
        let previous = self.record.replace(record);
        let next = self.schedule(previous.as_ref(), now);
        self.set_next(next);
        if resuming || switched {
            self.save_state().await;
        }
        if resuming {
            tracing::debug!("monitor resumed");
        }
        self.apply_stored_ping().await;
    }

    /// Observes a heartbeat monitor up at its stored last ping if that ping
    /// came after every failure the state holds. The API stores a ping before
    /// reporting it, so a ping can be stored but never reported, for example
    /// when the process stops in between, or reported while the write that
    /// recovers the monitor failed.
    ///
    /// The ping clears the failures only if it is newer than both the state's
    /// last failure time and the start of any open outage. The saved state
    /// is enough: a miss's result is stored only with or after the state
    /// that counts it (see [`pipeline`]), and the state in memory never
    /// counts a miss the saved one does not. So results, which retention
    /// prunes, are not consulted. A state saved without a failure time, with
    /// failures counted and no outage, cannot tell, so its ping is not
    /// replayed.
    async fn apply_stored_ping(&mut self) {
        let Some(record) = self.record.clone() else {
            return;
        };
        let (Check::Heartbeat(_), Some(ping)) = (&record.monitor.check, record.last_ping_at) else {
            return;
        };
        if record.monitor.paused || !self.behind_a_ping() {
            return;
        }
        // A Down state saved before `outage_since` existed dates its outage
        // from `since`, as `MonitorState::observe` does.
        let outage = self
            .state
            .outage_since
            .or(if self.state.status == Status::Down {
                self.state.since
            } else {
                None
            });
        let failed_at = self.state.last_failure_at.max(outage);
        if failed_at.is_none() && self.state.consecutive_failures > 0 {
            return;
        }
        if failed_at.is_some_and(|at| at >= ping) {
            return;
        }
        let now = self.shared.clock.now();
        tracing::debug!("applying a stored heartbeat ping");
        self.missed_at = None;
        if self
            .process(&record, None, &Outcome::Up { status: None }, ping)
            .await
            .applied
        {
            self.retry_if_not_up();
        }
        let next = self.schedule(Some(&record), now);
        self.set_next(next);
    }

    /// Whether the state still holds failures a ping would clear.
    fn behind_a_ping(&self) -> bool {
        self.state.status != Status::Up || self.state.consecutive_failures > 0
    }

    /// After an up observation whose write failed, retries it through a
    /// reload, which applies the stored ping again.
    fn retry_if_not_up(&mut self) {
        if self.behind_a_ping() {
            tracing::warn!("could not record the heartbeat; will retry");
            self.retry_reload = Some(Instant::now() + RELOAD_RETRY);
        }
    }

    /// The next slot or deadline for the current settings.
    fn schedule(&self, previous: Option<&MonitorRecord>, now: Timestamp) -> Option<Next> {
        let record = self.record.as_ref()?;
        let monitor = &record.monitor;
        if record.location.is_some() {
            // Its agent runs it and pushes the results.
            return None;
        }
        match &monitor.check {
            Check::Heartbeat(heartbeat) => {
                let last = record.last_ping_at.max(self.resumed_at);
                let deadline = heartbeat.overdue_at(monitor.interval, record.created_at, last);
                let after_miss = self
                    .last_miss(now)
                    .map(|missed| missed.saturating_add(monitor.interval.duration()));
                Some(Next::Deadline(deadline.max(after_miss.unwrap_or(deadline))))
            }
            check if !self.shared.probe.can_run(check) => {
                tracing::warn!("this node cannot run the monitor's check type; not scheduling it");
                None
            }
            _ => match (self.next, previous) {
                // Same interval: keep the slot already booked, so an edit
                // neither adds nor skips a check.
                (Some(Next::Check(due)), Some(previous))
                    if previous.monitor.interval == monitor.interval =>
                {
                    Some(Next::Check(due))
                }
                _ => Some(Next::Check(first_due(self.id, monitor.interval, now))),
            },
        }
    }

    /// Runs the check booked for slot `due`, then books the next slot.
    ///
    /// A message that arrives while waiting for a permit, such as a pause,
    /// abandons the wait: it is handled first, and the slot is retried after.
    ///
    /// Messages that arrive while the check runs are handled once it ends,
    /// before its result, after the next slot is booked, so the slot that
    /// ran stays owed. If one of them changed the monitor to a heartbeat,
    /// the result, of a check the monitor no longer has, is stored in the
    /// history but does not move the state: it opens or closes no
    /// incident.
    async fn check(
        &mut self,
        due: Timestamp,
        messages: &mut mpsc::UnboundedReceiver<Msg>,
        stop: &CancellationToken,
    ) {
        let Some(record) = self.record.clone() else {
            return;
        };
        let shared = self.shared.clone();
        let permit = tokio::select! {
            biased;
            () = stop.cancelled() => return,
            msg = messages.recv() => {
                self.deferred = Some(msg);
                return;
            }
            permit = shared.permits.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => return,
            },
        };
        let started_at = shared.clock.now();
        let result = {
            let _in_flight = InFlight::start(&shared.counters);
            shared.probe.check(&record.monitor, started_at).await
        };
        drop(permit);
        Counters::add(&shared.counters.checks_completed, 1);
        Counters::stamp(&shared.counters.last_check_at, shared.clock.now());
        tracing::debug!(
            up = result.outcome.is_up(),
            elapsed_ms = result.elapsed.as_millis(),
            "check finished"
        );

        let interval = record.monitor.interval;
        let next = next_due(self.id, interval, due, shared.clock.now());
        let skipped = slots_skipped(due, next, interval.duration());
        if skipped > 0 {
            Counters::add(&shared.counters.skipped_slots, skipped);
            tracing::warn!(skipped, "monitor fell behind; skipped slots");
        }
        self.set_next(Some(Next::Check(next)));

        while let Ok(msg) = messages.try_recv() {
            if msg == Msg::Remove {
                // Ends the task, which is all the result is still for.
                self.deferred = Some(Some(msg));
                return;
            }
            if !self.handle(Some(msg)).await {
                // The monitor was deleted: end the task, as above.
                self.deferred = Some(None);
                return;
            }
        }
        let Some(current) = self.record.as_ref() else {
            return;
        };
        let stored = if switched_kind(&record, current) {
            tracing::debug!("check finished after a change of check kind; not applied");
            self.store_unapplied(&result).await
        } else {
            self.process(&record, Some(&result), &result.outcome, started_at)
                .await
                .stored
        };
        if stored {
            shared.ledger.credit(self.id, due);
        }
    }

    /// Stores a result without applying it to the state. Returns whether it
    /// was stored.
    async fn store_unapplied(&self, result: &CheckResult) -> bool {
        let store = &*self.shared.store;
        let stored = if self.shared.windows.covers(self.id, result.started_at) {
            store.append_maintenance_result(result).await
        } else {
            store.append_result(result).await
        };
        match stored {
            Ok(()) => {
                Counters::add(&self.shared.counters.check_results_stored, 1);
                true
            }
            Err(error) => {
                tracing::warn!(%error, "could not store the check result");
                false
            }
        }
    }

    /// When the last miss of a heartbeat monitor was counted, if one counts
    /// still. The task's own record of it, or, when it has none, as after a
    /// restart, the saved state's last failure, if failures are still
    /// counted or an outage is open: a heartbeat monitor fails only by
    /// missing a deadline, as a change to or from a heartbeat starts the
    /// state over (see [`MonitorState::start_over`]), and a ping that came
    /// after the miss would have cleared them (see
    /// [`MonitorTask::apply_stored_ping`]). So a deadline
    /// counted before a restart is not counted again after it; the next is
    /// due an interval after it. A time ahead of `now`, from a clock that
    /// has since stepped back, counts as `now`. A state saved without a
    /// failure time gives none, and its deadline counts from the last ping.
    fn last_miss(&self, now: Timestamp) -> Option<Timestamp> {
        self.missed_at.or_else(|| {
            let uncleared = self.state.consecutive_failures > 0
                || self.state.outage_since.is_some()
                || self.state.status == Status::Down;
            self.state
                .last_failure_at
                .filter(|_| uncleared)
                .map(|at| at.min(now))
        })
    }

    /// Records an overdue heartbeat as a failed result, unless a newer
    /// ping is stored.
    async fn overdue(&mut self) {
        if self.pinged_since().await {
            return;
        }
        let Some(record) = self.record.clone() else {
            return;
        };
        let now = self.shared.clock.now();
        let result = CheckResult {
            monitor: self.id,
            location: self.shared.config.location,
            started_at: now,
            elapsed: Duration::ZERO,
            outcome: Outcome::Down {
                failure: Failure::HeartbeatOverdue,
            },
            tls_days_remaining: None,
        };
        tracing::debug!("heartbeat overdue");
        self.missed_at = Some(now);
        self.process(&record, Some(&result), &result.outcome, now)
            .await;
        let next = self.schedule(Some(&record), now);
        self.set_next(next);
    }

    /// Reads the monitor's stored last ping, once per deadline, before
    /// counting it overdue. A ping can be stored without this task hearing
    /// of it: the API stores a ping before it reports it, and while this
    /// node's engine was not running, or on the other node, a report goes
    /// nowhere. If a ping newer than the one held is stored, it is applied
    /// as a stored ping is at a reload, and the deadline moves with it.
    /// Returns `true` if the new deadline has not passed, so nothing is
    /// overdue yet.
    ///
    /// If the read fails, or takes longer than [`PING_READ_TIMEOUT`], the
    /// deadline counts as passed: a database that cannot be read must not
    /// hold back an alert. If it finds the monitor changed to an active
    /// check, it applies that change, and nothing is overdue.
    async fn pinged_since(&mut self) -> bool {
        let Some(record) = self.record.as_ref() else {
            return false;
        };
        let held = record.last_ping_at;
        let read = self.shared.store.monitor(Some(record.account), self.id);
        let stored = match tokio::time::timeout(PING_READ_TIMEOUT, read).await {
            Ok(Ok(Some(stored))) if switched_kind(record, &stored) => {
                // No longer a heartbeat monitor: the change has not been
                // reported yet, or is on its way. Nothing is overdue.
                tracing::debug!("no longer a heartbeat monitor; applying the change");
                self.apply(stored).await;
                return true;
            }
            Ok(Ok(Some(stored))) => stored.last_ping_at,
            Ok(Ok(None)) => return false,
            Ok(Err(error)) => {
                tracing::warn!(%error, "could not read the last ping; counting the heartbeat overdue");
                return false;
            }
            Err(_) => {
                tracing::warn!(
                    "reading the last ping took too long; counting the heartbeat overdue"
                );
                return false;
            }
        };
        let Some(ping) = stored.filter(|&ping| held.is_none_or(|held| ping > held)) else {
            return false;
        };
        let Some(record) = self.record.as_mut() else {
            return false;
        };
        tracing::debug!("a newer ping is stored; moving the deadline");
        record.last_ping_at = Some(ping);
        if self.missed_at.is_some_and(|missed| missed < ping) {
            self.missed_at = None;
        }
        self.apply_stored_ping().await;
        let now = self.shared.clock.now();
        let next = self.schedule(self.record.as_ref(), now);
        let due = matches!(next, Some(Next::Deadline(at)) if at <= now);
        self.set_next(next);
        !due
    }

    /// A ping arrived at `at`. The API stored it; this observes the monitor
    /// up and moves the deadline.
    async fn heartbeat(&mut self, at: Timestamp) {
        let Some(record) = self.record.as_mut() else {
            tracing::debug!("heartbeat for a monitor that is not loaded; ignored");
            return;
        };
        if !matches!(record.monitor.check, Check::Heartbeat(_)) {
            tracing::debug!("heartbeat for a monitor that is not a heartbeat; ignored");
            return;
        }
        record.last_ping_at = record.last_ping_at.max(Some(at));
        if record.monitor.paused {
            return;
        }
        let record = record.clone();
        self.missed_at = None;
        if self
            .process(&record, None, &Outcome::Up { status: None }, at)
            .await
            .applied
        {
            self.retry_if_not_up();
        }
        let next = self.schedule(Some(&record), self.shared.clock.now());
        self.set_next(next);
    }

    /// A result the monitor's agent pushed. Returns whether it was handled:
    /// stored, or deliberately dropped. `false` means it could not be
    /// stored and should be sent again.
    ///
    /// Results are applied in time order, at most one per schedule slot.
    /// One whose slot starts no later than the newest observation the
    /// monitor has (the newest result stored for it, read from storage the
    /// first time so it holds across restarts, or the times the saved state
    /// records) arrived out of order, as when an agent sends an older batch
    /// again after a newer one, or retries a batch whose results were
    /// stored before the server could confirm it, or is a second result
    /// for a slot already observed. It is stored in the history, where
    /// storage keeps one agent result per slot, so uptime counts the check
    /// once, but it does not move the state: an old outcome never overrides
    /// a newer one, and opens or closes no incident.
    ///
    /// The API checked that the monitor runs from the result's agent and is
    /// not paused, from storage. When the settings this task holds say
    /// otherwise, they may be stale (the monitor was edited through another
    /// node), so it reloads them first. A result for a monitor that is then
    /// gone, paused, or not on that agent is dropped.
    async fn agent_result(&mut self, result: CheckResult) -> bool {
        let runs_it = |record: Option<&MonitorRecord>| {
            record.is_some_and(|record| {
                record.location == Some(result.location) && !record.monitor.paused
            })
        };
        if !runs_it(self.record.as_ref()) {
            self.reload().await;
            if self.retry_reload.is_some() {
                // Storage failed; the agent sends it again.
                return false;
            }
        }
        let Some(record) = self.record.clone().filter(|record| runs_it(Some(record))) else {
            tracing::debug!("agent result for a monitor not running on that agent; dropped");
            return true;
        };
        let stored_newest = match self.newest_result {
            Some(newest) => newest,
            None => match self.shared.store.newest_result_at(self.id).await {
                Ok(newest) => {
                    self.newest_result = Some(newest);
                    newest
                }
                Err(error) => {
                    tracing::warn!(%error, "could not read the monitor's newest result");
                    return false;
                }
            },
        };
        let at = result.started_at;
        let newest = stored_newest
            .max(self.state.since)
            .max(self.state.last_failure_at);
        // One result per schedule slot moves the state, as one would on a
        // node: a second one for a slot already observed, which no honest
        // agent sends, cannot open or close incidents faster than the
        // monitor's interval.
        let slot = slot_start(record.monitor.id, record.monitor.interval, at);
        if newest.is_some_and(|newest| slot <= newest) {
            tracing::debug!(
                "agent result not in a slot after the newest applied; stored without applying it"
            );
            let store = &*self.shared.store;
            let stored = if self.shared.windows.covers(self.id, at) {
                store.append_maintenance_result(&result).await
            } else {
                store.append_result(&result).await
            };
            return match stored {
                Ok(()) => true,
                Err(error) if pipeline::is_refusal(&error) => {
                    self.moved_off_agent().await;
                    true
                }
                Err(error) => {
                    tracing::warn!(%error, "could not store the agent result");
                    false
                }
            };
        }
        let processed = self
            .process(&record, Some(&result), &result.outcome, at)
            .await;
        if processed.stored {
            self.newest_result = Some(stored_newest.max(Some(at)));
        }
        if processed.refused {
            self.moved_off_agent().await;
            return true;
        }
        processed.stored
    }

    /// Storage refused an agent's result: the monitor moved off the agent
    /// after the API took it, so it is dropped, as sending it again cannot
    /// help. Reloads the monitor, whose settings here are stale.
    async fn moved_off_agent(&mut self) {
        tracing::debug!("monitor no longer runs from the agent; its result is dropped");
        self.reload().await;
    }

    /// Applies `outcome`, stores it with `result`, if any, and sends any
    /// alert. A transition's alert is handed off before its result is
    /// appended, so a stuck append, cut short at shutdown, cannot lose it.
    /// In a maintenance window, only stores `result`, flagged, and the
    /// state stays as it was.
    async fn process(
        &mut self,
        record: &MonitorRecord,
        result: Option<&CheckResult>,
        outcome: &Outcome,
        at: Timestamp,
    ) -> Processed {
        let shared = self.shared.clone();
        let counters = &shared.counters;
        // Only this node's active checks count, as only they count in the
        // expectation.
        let counted = &counters.check_results_stored;
        let active =
            !matches!(record.monitor.check, Check::Heartbeat(_)) && record.location.is_none();
        if self.shared.windows.covers(self.id, at) {
            let mut stored = false;
            let mut refused = false;
            if let Some(result) = result {
                match self.shared.store.append_maintenance_result(result).await {
                    Ok(()) => stored = true,
                    Err(error) => {
                        refused = pipeline::is_refusal(&error);
                        tracing::warn!(%error, "could not store the check result");
                    }
                }
            }
            if stored && active {
                Counters::add(counted, 1);
            }
            tracing::debug!("in maintenance; result not applied");
            return Processed {
                applied: false,
                stored,
                refused,
            };
        }
        if !self.settle_unconfirmed(record).await {
            // Held back, as by a failed write: the next result retries.
            return Processed {
                applied: true,
                stored: false,
                refused: false,
            };
        }
        let store = &*shared.store;
        let state = &mut self.state;
        let raise = shared.raiser.as_ref().map(|raiser| pipeline::Raise {
            raiser,
            now: shared.clock.now(),
        });
        let applied = pipeline::observe(store, raise, record, state, result, outcome, at).await;
        let mut stored = applied.stored;
        let refused = applied.refused;
        if let Some(alert) = applied.alert {
            shared.alerts.dispatch(alert);
        }
        if let Some(unconfirmed) = applied.unconfirmed {
            if self.unconfirmed.len() >= MAX_UNCONFIRMED {
                self.unconfirmed.remove(0);
            }
            self.unconfirmed.push((unconfirmed, Instant::now()));
        }
        if applied.append_result && pipeline::append(store, result).await {
            stored = true;
        }
        if stored && active {
            Counters::add(counted, 1);
        }
        Processed {
            applied: true,
            stored,
            refused,
        }
    }

    /// Settles the transitions in `unconfirmed` before the next
    /// observation of `record` is applied, and says whether it may be.
    ///
    /// Each transition was raised by this engine, whose write failed or
    /// lost its reply, so its alert was never sent, and no claim of this
    /// process would take its row. The lookup reads the monitor's newest
    /// outbox rows:
    ///
    /// - A row found means the write committed. The task's state is the
    ///   one from before it, so the saved state, with the transition and
    ///   anything after it, is loaded in its place, and the row is sent if
    ///   this engine still holds it and it is within the replay window;
    ///   held elsewhere, sent or expired, it is not. Then the observation
    ///   is applied to the state storage holds, so a passing check after a
    ///   lost "down" resolves the incident and raises the "recovered".
    /// - A row not found means the write most likely rolled back, and the
    ///   observation is applied, retrying the transition. In case its
    ///   commit was still under way, the transition is looked for again
    ///   before later observations, until [`UNCONFIRMED_LOOKUP`] after its
    ///   write failed; if it committed after that, its row is left to a
    ///   claim by another process, as it is when this engine stops first.
    /// - A lookup that fails holds the observation back, as a failed write
    ///   does, so no newer alert of the monitor is raised, let alone sent,
    ///   ahead of one still owed. The next observation tries again. After
    ///   the replay window, when the row could no longer be sent, the
    ///   transitions are given up and the observation applied.
    async fn settle_unconfirmed(&mut self, record: &MonitorRecord) -> bool {
        if self.unconfirmed.is_empty() {
            return true;
        }
        let Some(raiser) = self.shared.raiser.as_ref() else {
            self.unconfirmed.clear();
            return true;
        };
        let store = &self.shared.store;
        let looked_up = match store
            .monitor_outbox(self.id, Page::first(UNCONFIRMED_ROWS))
            .await
        {
            Ok(rows) => {
                let committed = self
                    .unconfirmed
                    .iter()
                    .any(|(unconfirmed, _)| rows.iter().any(|row| unconfirmed.matches(row)));
                if committed {
                    store
                        .state(record.account, self.id)
                        .await
                        .map(|state| (rows, Some(state.unwrap_or_default())))
                } else {
                    Ok((rows, None))
                }
            }
            Err(error) => Err(error),
        };
        let (rows, saved) = match looked_up {
            Ok(found) => found,
            Err(error) => {
                let oldest = self.unconfirmed.first().map(|(_, failed_at)| *failed_at);
                if oldest.is_some_and(|at| at.elapsed() >= OUTBOX_REPLAY_WINDOW) {
                    tracing::error!(
                        %error,
                        "could not look up an alert whose write may have committed for an hour; \
                         giving up on it"
                    );
                    self.unconfirmed.clear();
                    return true;
                }
                tracing::warn!(
                    %error,
                    "could not look up an alert whose write may have committed; holding back this \
                     result until it is"
                );
                return false;
            }
        };
        if let Some(saved) = saved {
            if saved != self.state {
                // As at a reload: the saved state stands in for the miss
                // this task counted.
                self.missed_at = None;
            }
            self.state = saved;
        }
        let now = self.shared.clock.now();
        let window = i64::try_from(OUTBOX_REPLAY_WINDOW.as_millis()).unwrap_or(i64::MAX);
        let oldest = Timestamp::from_unix_millis(now.as_unix_millis().saturating_sub(window));
        let alerts = &self.shared.alerts;
        self.unconfirmed.retain(|(unconfirmed, failed_at)| {
            let Some(row) = rows.iter().find(|row| unconfirmed.matches(row)) else {
                return failed_at.elapsed() < UNCONFIRMED_LOOKUP;
            };
            if raiser.holds(row) && row.created_at >= oldest {
                tracing::info!(
                    outbox = %row.id,
                    event = unconfirmed.event,
                    "found the alert a write whose reply was lost committed; sending it"
                );
                alerts.dispatch(Alert::from_outbox(row, raiser.hold(row.id)));
            }
            false
        });
        true
    }

    async fn save_state(&self) {
        if let Err(error) = self.shared.store.save_state(self.id, &self.state).await {
            tracing::warn!(%error, "could not save the monitor state");
        }
    }

    /// Books `next` and keeps the gauges in step: `monitors_scheduled`
    /// counts any booking, and the ledger each active check. Rebooking at
    /// the same interval, as after every check, keeps the booking, whose
    /// slots stay on the monitor's grid. A booking replaced or dropped here
    /// ends at the slot that was next, which has not started: it and any
    /// after it were never owed. Heartbeat deadlines are not booked in the
    /// ledger: a heartbeat stores a result only when a ping is overdue.
    fn set_next(&mut self, next: Option<Next>) {
        let pending = match self.next {
            Some(Next::Check(due)) => Some(due),
            _ => None,
        };
        self.next = next;
        let scheduled = next.is_some();
        if scheduled != self.counted {
            let gauge = &self.shared.counters.monitors_scheduled;
            if scheduled {
                Counters::add(gauge, 1);
            } else {
                Counters::sub(gauge, 1);
            }
            self.counted = scheduled;
        }
        let booked = match (next, &self.record) {
            (Some(Next::Check(due)), Some(record)) => Some((record.monitor.interval, due)),
            _ => None,
        };
        if self.booking.map(Booking::interval) == booked.map(|(interval, _)| interval) {
            return;
        }
        let ledger = &self.shared.ledger;
        if let Some(booking) = self.booking.take() {
            let pending = pending.unwrap_or_else(|| self.shared.clock.now());
            ledger.end(booking, End::Changed { pending });
        }
        self.booking = booked.map(|(interval, due)| ledger.book(self.id, interval, due));
    }
}

/// What [`MonitorTask::process`] did.
struct Processed {
    /// Whether the outcome was applied to the state: not in maintenance.
    applied: bool,
    /// Whether the check result, if any, was stored.
    stored: bool,
    /// Whether storage refused an agent's result, as the monitor no longer
    /// runs from that agent. See [`pipeline::Applied::refused`].
    refused: bool,
}

impl Drop for MonitorTask {
    fn drop(&mut self) {
        if self.counted {
            Counters::sub(&self.shared.counters.monitors_scheduled, 1);
        }
        // Ended without a change, such as by a panic: every slot due so
        // far stays owed.
        if let Some(booking) = self.booking.take() {
            self.shared.ledger.end(booking, End::Abandoned);
        }
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Whether `new` changes the monitor between a heartbeat and an active
/// check.
fn switched_kind(old: &MonitorRecord, new: &MonitorRecord) -> bool {
    old.monitor.check.is_active() != new.monitor.check.is_active()
}

/// Slots strictly between `due` and `next` on a grid of `step`: the ones
/// passed over without a check.
fn slots_skipped(due: Timestamp, next: Timestamp, step: Duration) -> u64 {
    let step = u64::try_from(step.as_millis()).unwrap_or(u64::MAX).max(1);
    match next.duration_since(due) {
        Some(gap) if !gap.is_zero() => {
            let gap = u64::try_from(gap.as_millis()).unwrap_or(u64::MAX);
            (gap - 1) / step
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_skipped_slots() {
        let ts = Timestamp::from_unix_millis;
        let step = Duration::from_secs(20);
        assert_eq!(slots_skipped(ts(0), ts(20_000), step), 0);
        assert_eq!(slots_skipped(ts(0), ts(40_000), step), 1);
        assert_eq!(slots_skipped(ts(0), ts(100_000), step), 4);
        assert_eq!(slots_skipped(ts(0), ts(0), step), 0);
        assert_eq!(slots_skipped(ts(10), ts(0), step), 0);
    }
}
