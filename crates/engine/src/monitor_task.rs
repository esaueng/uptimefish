//! The task that owns one monitor.
//!
//! It sleeps until the monitor's next slot or heartbeat deadline, runs the
//! check, and feeds the result through the pipeline. Reloads, heartbeats,
//! agents' results, requests for a check now, the settings the engine's
//! reconcile read, and removal arrive as messages and are handled between
//! checks, so nothing about one monitor ever runs concurrently. A monitor
//! assigned to an agent has no slot or deadline: only its agent's results
//! move it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uptimefish_core::schedule::{first_due, next_due, slot_start};
use uptimefish_core::{
    Check, CheckResult, Failure, Interval, MonitorId, MonitorState, Outcome, Status, Timestamp,
};
use uptimefish_storage::{ACQUIRE_TIMEOUT, AccountId, MonitorRecord};

use crate::clock::instant_at;
use crate::engine::Shared;
use crate::handle::{AgentAck, CheckRequest, Counters, InFlight};
use crate::ledger::{Booking, End};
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

/// Messages from the engine to a monitor's task.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Msg {
    Reload,
    Heartbeat(Timestamp),
    AgentResult(Box<CheckResult>, AgentAck),
    CheckNow(CheckRequest),
    /// The engine's reconcile read the monitor last updated at this time:
    /// unless that is the update the task holds, it reloads the monitor
    /// and its state.
    Updated(Timestamp),
    /// The engine's reconcile no longer reads the monitor as active: the
    /// task reloads it and its state, and ends if it is gone.
    Gone,
    Remove,
}

/// Serialize sends with the final empty check and close. The engine can
/// retry a rejected send on a replacement task. Never hold this lock over
/// a receive, a storage call or any other await.
#[derive(Clone)]
pub(crate) struct MonitorSender {
    tx: mpsc::UnboundedSender<Msg>,
    gate: Arc<Mutex<()>>,
}

pub(crate) struct Inbox {
    rx: mpsc::UnboundedReceiver<Msg>,
    gate: Arc<Mutex<()>>,
}

impl MonitorSender {
    pub fn channel() -> (Self, Inbox) {
        let (tx, rx) = mpsc::unbounded_channel();
        let gate = Arc::new(Mutex::new(()));
        (
            Self {
                tx,
                gate: gate.clone(),
            },
            Inbox { rx, gate },
        )
    }

    pub fn send(&self, msg: Msg) -> Result<(), mpsc::error::SendError<Msg>> {
        let _guard = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        assert_gate_held(&self.gate);
        self.tx.send(msg)
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

impl Inbox {
    fn retire_if_empty(&mut self) -> bool {
        let _guard = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        assert_gate_held(&self.gate);
        if !self.rx.is_empty() {
            return false;
        }
        #[cfg(test)]
        assert_gate_held(&self.gate);
        self.rx.close();
        true
    }
}

// Check the send, empty check and close directly in tests. Sequential outcomes
// alone cannot detect a missing guard between is_empty and close.
#[cfg(test)]
fn assert_gate_held(gate: &Mutex<()>) {
    assert!(matches!(
        gate.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    ));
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
    /// Unlike deletion, suspension still owes any probe in flight to history.
    /// Keep the account so a queued reload also finds a paused row.
    suspended_account: Option<AccountId>,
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
    /// Requests for a check now, answered together by the next check to
    /// start. Dropping one answers that no check was run.
    requests: Vec<CheckRequest>,
    /// When the last check this task ran ended. It is later than the slot
    /// booked only if that fell due while a check on request ran, or while
    /// a slot's did that one had made late. See [`MonitorTask::slot_after`].
    check_ended: Option<Timestamp>,
    /// When the last check that counts toward uptime began: every slot's
    /// outside maintenance, and one on request as [`MonitorTask::is_extra`]
    /// has it.
    counted_at: Option<Timestamp>,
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
            suspended_account: None,
            state,
            state_loaded,
            next: None,
            resumed_at: None,
            missed_at: None,
            retry_reload: None,
            deferred: None,
            requests: Vec::new(),
            check_ended: None,
            counted_at: None,
            counted: false,
            booking: None,
            active,
            newest_result: None,
        }
    }

    /// Runs until the monitor is removed or `stop` is cancelled. A task
    /// that first runs after `stop` or `hand_over` was cancelled does
    /// nothing at all: it loads and applies nothing, so it writes nothing.
    pub async fn run(
        mut self,
        mut messages: Inbox,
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
            if self.shared.clock.interrupted() {
                return;
            }
            if let Some(msg) = self.deferred.take() {
                if !self.handle(msg).await {
                    return;
                }
                continue;
            }
            // Exactly the monitors this task checks have a check booked, so
            // without one the requests cannot be met: the monitor is
            // paused, a heartbeat, on an agent or gone. While a failed
            // reload waits to be retried, that is not known yet.
            if self.retry_reload.is_none() && !matches!(self.next, Some(Next::Check(_))) {
                self.requests.clear();
            }
            // Finish any probe and process edits queued while storing its
            // result before retiring. A later edit can spawn a fresh task.
            if self.suspended_account.is_some()
                && self.retry_reload.is_none()
                && messages.retire_if_empty()
            {
                return;
            }
            let wake = self.wake_at();
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                msg = messages.rx.recv() => if !self.handle(msg).await {
                    return;
                },
                () = sleep_until(wake) => self.wake(&mut messages.rx, &stop).await,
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
            // Only noted here, so that requests queued together, and any
            // change queued with them, are all seen before the check starts.
            Some(Msg::CheckNow(request)) => self.requests.push(request),
            Some(Msg::Updated(at)) => {
                if self.record.as_ref().map(|r| r.updated_at) != Some(at) {
                    tracing::debug!("monitor updated in storage; reloading it");
                    self.reload_with_state().await;
                }
            }
            Some(Msg::Gone) => {
                tracing::debug!("monitor no longer active in storage; reloading it");
                self.reload_with_state().await;
                if self.record.is_none()
                    && self.suspended_account.is_none()
                    && self.retry_reload.is_none()
                {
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
        if !self.requests.is_empty() {
            return Some(Instant::now());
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
        let account = self
            .record
            .as_ref()
            .map(|r| r.account)
            .or(self.suspended_account);
        let record = match self.shared.store.monitor(account, self.id).await {
            Ok(Some(record)) => record,
            Ok(None) => {
                tracing::debug!("monitor not found or not active; not scheduling it");
                self.record = None;
                self.suspended_account = None;
                self.active.store(false, Ordering::Relaxed);
                self.set_next(None);
                return;
            }
            Err(error) => return self.reload_failed(error),
        };
        if !self.state_loaded && !self.shared.config.suspend.includes(&record) {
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
        // A local edit or the last-ping read can change the kind or
        // assignment between bulk reads. Leave the saved state untouched.
        self.suspended_account = self
            .shared
            .config
            .suspend
            .includes(&record)
            .then_some(record.account);
        if self.suspended_account.is_some() {
            self.active.store(false, Ordering::Relaxed);
            self.set_next(None);
            self.record = None;
            self.state_loaded = false;
            self.missed_at = None;
            self.resumed_at = None;
            self.newest_result = None;
            return;
        }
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
                let deadline = match self.shared.heartbeats_resume_at.get() {
                    Some(&at) => deadline.max(heartbeat.overdue_at(monitor.interval, at, None)),
                    None => deadline,
                };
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

    /// Runs the check booked for slot `due`, then books the next slot. Or,
    /// when a request for a check brought it on before `due`, runs one that
    /// belongs to no slot and leaves `due` booked: the ledger gets no
    /// credit for it, and a slot that falls due while it runs is run right
    /// after, and costs no later slot (see [`MonitorTask::slot_after`]).
    ///
    /// Either way the check answers every request waiting as it starts. One
    /// that arrives later asked for a check newer than this one, and gets
    /// the next.
    ///
    /// A message that arrives while waiting for a permit, such as a pause,
    /// abandons the wait: it is handled first, and the slot or the requests
    /// are tried again after. Ahead of its slot, a check first waits for one
    /// of the few permits for that, until the slot falls due, so that however
    /// many are asked for at once, checks on the schedule wait behind few. A request for a check does not, as the check
    /// about to run answers it: were it to give up the place in the queue for
    /// permits, requests that kept coming could hold the check off for good.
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
        let slot_due = instant_at(&*shared.clock, due);
        let acquire = async {
            let ahead = tokio::select! {
                biased;
                () = tokio::time::sleep_until(slot_due) => None,
                permit = shared.request_permits.clone().acquire_owned() => Some(permit?),
            };
            Ok::<_, tokio::sync::AcquireError>((
                shared.permits.clone().acquire_owned().await?,
                ahead,
            ))
        };
        tokio::pin!(acquire);
        let permits = loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                msg = messages.recv() => match msg {
                    Some(Msg::CheckNow(request)) => self.requests.push(request),
                    msg => {
                        self.deferred = Some(msg);
                        return;
                    }
                },
                permits = &mut acquire => match permits {
                    Ok(permits) => break permits,
                    Err(_) => return,
                },
            }
        };
        let started_at = shared.clock.now();
        if shared.clock.interrupted() {
            return;
        }
        // The requests this check answers. An early return drops them, which
        // answers that no check was run.
        let requests = std::mem::take(&mut self.requests);
        let slot = (requests.is_empty() || due <= started_at).then_some(due);
        if !shared.config.limits.admit_check(&record.monitor.check) {
            let Some(due) = slot else {
                return;
            };
            let (next, missed) = self.slot_after(due, record.monitor.interval, started_at);
            self.booking = self.booking.map(|b| shared.ledger.exclude(b, self.id, due));
            Counters::add(&shared.counters.skipped_slots, missed.saturating_add(1));
            self.set_next(Some(Next::Check(next)));
            return;
        }
        let result = {
            let _in_flight = InFlight::start(&shared.counters);
            shared.probe.check(&record.monitor, started_at).await
        };
        drop(permits);
        let ended_at = shared.clock.now();
        Counters::add(&shared.counters.checks_completed, 1);
        Counters::stamp(&shared.counters.last_check_at, ended_at);
        tracing::debug!(
            up = result.outcome.is_up(),
            elapsed_ms = result.elapsed.as_millis(),
            "check finished"
        );

        if let Some(due) = slot {
            let (next, skipped) = self.slot_after(due, record.monitor.interval, ended_at);
            if skipped > 0 {
                Counters::add(&shared.counters.skipped_slots, skipped);
                tracing::warn!(skipped, "monitor fell behind; skipped slots");
            }
            self.set_next(Some(Next::Check(next)));
        }
        self.check_ended = Some(ended_at);
        let extra = slot.is_none() && self.is_extra(record.monitor.interval, started_at);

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
        let stored = match self.record.as_ref() {
            None if self.suspended_account.is_none() => return,
            // A failed reload can leave the old record installed even
            // after reconciliation has seen a pause. Keep the completed
            // probe in history without changing state on stale settings.
            Some(current)
                if !shared.clock.interrupted()
                    && self.retry_reload.is_none()
                    && !switched_kind(&record, current) =>
            {
                // Asking again and again must not turn a short blip into the
                // outage the threshold is there to ride out, nor a check
                // asked for just before a slot. So only the schedule counts
                // toward one that takes more than a single failure.
                let threshold = record.monitor.failure_threshold.get();
                if slot.is_none() && !result.outcome.is_up() && threshold > 1 {
                    self.store_unapplied(&result, extra).await
                } else if extra {
                    self.process_extra(&record, &result).await
                } else {
                    self.process(&record, Some(&result), &result.outcome, started_at)
                        .await
                        .stored
                }
            }
            _ => {
                tracing::debug!("check finished with stale or suspended settings; not applied");
                self.store_unapplied(&result, extra).await
            }
        };
        if stored && let Some(due) = slot {
            shared.ledger.credit(self.id, due);
        }
        if stored && !extra && !shared.windows.covers(self.id, started_at) {
            self.counted_at = Some(started_at);
        }
        for request in requests {
            request.answer(result.clone());
        }
    }

    /// The slot to book after `due`, whose check ended, or was refused, at
    /// `now`, and how many slots that passes over: those that went by while
    /// the check waited for its turn and ran.
    ///
    /// Time spent on the check before it, past `due`, does not count, as only
    /// a check on request can take that long, and one must not cost the
    /// schedule a slot. Unless it is more than an interval, which no check
    /// takes: then the process was stopped meanwhile, and the slots gone by
    /// are passed over as for any other monitor, not run one after another.
    ///
    /// The slot returned may then be past already, and is run at once, until the schedule has caught up. It does: a timeout is
    /// shorter than the interval, so each check gains some time, and no
    /// request loses it again, as one made while a slot is due is answered
    /// by that slot's check.
    fn slot_after(&self, due: Timestamp, interval: Interval, now: Timestamp) -> (Timestamp, u64) {
        let could_start = self
            .check_ended
            .filter(|&ended| ended <= due.saturating_add(interval.duration()))
            .map_or(due, |ended| due.max(ended));
        let took = now.duration_since(could_start).unwrap_or_default();
        let next = next_due(self.id, interval, due, due.saturating_add(took));
        (next, slots_skipped(due, next, interval.duration()))
    }

    /// Whether a check on request that began at `at` is one too many for the
    /// uptime, which is the share of checks that were up: people ask most
    /// while a monitor is down, and each time would add the weight of a whole
    /// interval. So one counts only when no check has for an interval, as
    /// for a monitor just created or resumed, or when it is the one that finds
    /// it down (see [`MonitorTask::process_extra`]). After a restart, the first may
    /// count too.
    fn is_extra(&self, interval: Interval, at: Timestamp) -> bool {
        self.counted_at
            .is_some_and(|counted| at < counted.saturating_add(interval.duration()))
    }

    /// Applies the result of a check that [is extra](Self::is_extra), and
    /// stores it as such. Returns whether it was stored. As for a result
    /// that opens an incident, the state is saved first.
    ///
    /// The one that opens an incident counts all the same, or the uptime
    /// would say 100% beside an outage that ended before the next slot. Those
    /// that follow while it is down are extra again.
    async fn process_extra(&mut self, record: &MonitorRecord, result: &CheckResult) -> bool {
        let was_down = self.state.status == Status::Down;
        if !self.shared.windows.covers(self.id, result.started_at) {
            self.process(record, None, &result.outcome, result.started_at)
                .await;
        }
        let opened = !was_down && self.state.status == Status::Down;
        let stored = self.store_unapplied(result, !opened).await;
        if stored && opened {
            self.counted_at = Some(result.started_at);
        }
        stored
    }

    /// Stores a result without applying it to the state. Returns whether it
    /// was stored.
    async fn store_unapplied(&self, result: &CheckResult, extra: bool) -> bool {
        let store = &*self.shared.store;
        let stored = if self.shared.windows.covers(self.id, result.started_at) {
            store.append_maintenance_result(result).await
        } else if extra {
            store.append_extra_result(result).await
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
        // Another node can finish replay while this engine is running.
        // As for the last ping, bound the read so storage trouble cannot
        // indefinitely suppress a missed heartbeat.
        match tokio::time::timeout(PING_READ_TIMEOUT, self.shared.store.heartbeats_resume_at())
            .await
        {
            Ok(Ok(Some(at))) => {
                // Only a live replay floor may move this deadline. Re-running
                // schedule would clamp a future saved miss to now on every wake.
                let Check::Heartbeat(heartbeat) = &record.monitor.check else {
                    return;
                };
                let deadline = heartbeat.overdue_at(record.monitor.interval, at, None);
                if deadline > self.shared.clock.now() {
                    self.resumed_at = self.resumed_at.max(Some(at));
                    self.set_next(Some(Next::Deadline(deadline)));
                    return;
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => tracing::warn!(%error, "could not refresh heartbeat grace"),
            Err(_) => tracing::warn!("heartbeat grace read timed out"),
        }
        let now = self.shared.clock.now();
        if self.shared.clock.interrupted() {
            return;
        }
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
        let counters = &self.shared.counters;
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
        let store = &*self.shared.store;
        let state = &mut self.state;
        let raise = self.shared.raiser.as_ref().map(|raiser| pipeline::Raise {
            raiser,
            now: self.shared.clock.now(),
        });
        let applied = pipeline::observe(store, raise, record, state, result, outcome, at).await;
        let mut stored = applied.stored;
        let refused = applied.refused;
        if let Some(alert) = applied.alert {
            self.shared.alerts.dispatch(alert);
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
    fn retirement_never_accepts_a_reload_it_will_not_process() {
        let (tx, mut inbox) = MonitorSender::channel();
        assert!(Arc::ptr_eq(&tx.gate, &inbox.gate));
        // Send wins. The queued edit must keep this task alive.
        tx.send(Msg::Reload).unwrap();
        assert!(!inbox.retire_if_empty());
        assert_eq!(inbox.rx.try_recv().unwrap(), Msg::Reload);
        // Retirement wins. Even before the receiver drops, the engine
        // must get its edit back to route to a replacement.
        assert!(inbox.retire_if_empty());
        assert_eq!(tx.send(Msg::Reload).unwrap_err().0, Msg::Reload);
    }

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
