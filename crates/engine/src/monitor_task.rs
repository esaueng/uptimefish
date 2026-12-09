//! The task that owns one monitor.
//!
//! It sleeps until the monitor's next slot or heartbeat deadline, runs the
//! check, and feeds the result through the pipeline. Reloads, heartbeats and
//! removal arrive as messages and are handled between checks, so nothing
//! about one monitor ever runs concurrently.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uptimefish_core::schedule::{first_due, next_due};
use uptimefish_core::{
    Check, CheckResult, Failure, MonitorId, MonitorState, Outcome, Status, Timestamp,
};
use uptimefish_storage::MonitorRecord;

use crate::clock::instant_at;
use crate::engine::Shared;
use crate::handle::{Counters, InFlight};
use crate::ledger::{Booking, End};
use crate::pipeline;

/// How long to wait before retrying a reload that storage failed.
const RELOAD_RETRY: Duration = Duration::from_secs(30);
/// While a resume's write is held up, the first wait before reading the
/// monitor again after a failed read, doubling up to the second.
const REREAD_RETRY: Duration = Duration::from_secs(1);
const REREAD_RETRY_MAX: Duration = Duration::from_secs(30);

/// Messages from the engine to a monitor's task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Msg {
    Reload,
    Heartbeat(Timestamp),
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
    /// interval later, until a ping arrives.
    missed_at: Option<Timestamp>,
    retry_reload: Option<Instant>,
    /// Messages that arrived while a check waited for a permit, or while
    /// a resume's write was held up. They are handled, in order, before
    /// anything else.
    deferred: VecDeque<Option<Msg>>,
    /// Whether a pause or removal read while a resume's write was held up
    /// ended the booking early, before the messages are handled in full.
    ended_early: bool,
    /// The engine's shutdown, once [`MonitorTask::run`] starts.
    stop: CancellationToken,
    /// Whether this task counts in `monitors_scheduled`.
    counted: bool,
    /// The active check booked in the ledger, if any.
    booking: Option<Booking>,
}

impl MonitorTask {
    pub fn new(id: MonitorId, shared: Arc<Shared>, loaded: Option<Loaded>) -> Self {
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
            deferred: VecDeque::new(),
            ended_early: false,
            stop: CancellationToken::new(),
            counted: false,
            booking: None,
        }
    }

    pub async fn run(
        mut self,
        mut messages: mpsc::UnboundedReceiver<Msg>,
        stop: CancellationToken,
    ) {
        self.stop = stop.clone();
        match self.record.take() {
            Some(record) => self.apply(record, &mut messages).await,
            None => self.reload(&mut messages).await,
        }
        loop {
            // Messages queued during a write wait for nothing else, so
            // shutdown is checked before each.
            if stop.is_cancelled() {
                return;
            }
            if let Some(msg) = self.deferred.pop_front() {
                if !self.handle(msg, &mut messages).await {
                    return;
                }
                continue;
            }
            // A long hold-up may have queued many: give the space back.
            if self.deferred.capacity() > 0 {
                self.deferred = VecDeque::new();
            }
            let wake = self.wake_at();
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                msg = messages.recv() => if !self.handle(msg, &mut messages).await {
                    return;
                },
                () = sleep_until(wake) => self.wake(&mut messages, &stop).await,
            }
        }
    }

    /// Handles a message. Returns `false` when the task should end.
    async fn handle(
        &mut self,
        msg: Option<Msg>,
        messages: &mut mpsc::UnboundedReceiver<Msg>,
    ) -> bool {
        match msg {
            Some(Msg::Reload) => self.reload(messages).await,
            Some(Msg::Heartbeat(at)) => self.heartbeat(at).await,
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
            self.reload(messages).await;
            return;
        }
        match self.next {
            Some(Next::Check(due)) => self.check(due, messages, stop).await,
            Some(Next::Deadline(_)) => self.overdue().await,
            None => {}
        }
    }

    /// Reads the monitor from storage and applies it.
    async fn reload(&mut self, messages: &mut mpsc::UnboundedReceiver<Msg>) {
        let account = self.record.as_ref().map(|r| r.account);
        let record = match self.shared.store.monitor(account, self.id).await {
            Ok(Some(record)) => record,
            Ok(None) => {
                tracing::debug!("monitor not found or not active; not scheduling it");
                self.record = None;
                self.set_next(None);
                return;
            }
            Err(error) => return self.reload_failed(error),
        };
        if !self.state_loaded {
            match self.shared.store.state(record.account, self.id).await {
                Ok(state) => {
                    self.state = state.unwrap_or_default();
                    self.state_loaded = true;
                }
                Err(error) => return self.reload_failed(error),
            }
        }
        self.retry_reload = None;
        self.apply(record, messages).await;
    }

    fn reload_failed(&mut self, error: uptimefish_storage::StorageError) {
        tracing::warn!(%error, "could not load the monitor; will retry");
        self.retry_reload = Some(Instant::now() + RELOAD_RETRY);
    }

    /// Takes on `record`'s settings: pauses, resumes and reschedules.
    async fn apply(&mut self, record: MonitorRecord, messages: &mut mpsc::UnboundedReceiver<Msg>) {
        let now = self.shared.clock.now();
        // The schedule changes before any write, so a write that hangs
        // cannot leave the expected results out of step with it.
        if record.monitor.paused {
            self.record = Some(record);
            self.set_next(None);
            if self.state.status != Status::Paused {
                self.state.pause(now);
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
        if resuming {
            self.save_resumed_state(messages).await;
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
        match &monitor.check {
            Check::Heartbeat(heartbeat) => {
                let last = record.last_ping_at.max(self.resumed_at);
                let deadline = heartbeat.overdue_at(monitor.interval, record.created_at, last);
                let after_miss = self
                    .missed_at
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
                self.deferred.push_back(msg);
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
        tracing::debug!(
            up = result.outcome.is_up(),
            elapsed_ms = result.elapsed.as_millis(),
            "check finished"
        );
        let processed = self
            .process(&record, Some(&result), &result.outcome, started_at)
            .await;
        if processed.stored {
            shared.ledger.credit(self.id, due);
        }

        let interval = record.monitor.interval;
        let next = next_due(self.id, interval, due, shared.clock.now());
        let skipped = slots_skipped(due, next, interval.duration());
        if skipped > 0 {
            Counters::add(&shared.counters.skipped_slots, skipped);
            tracing::warn!(skipped, "monitor fell behind; skipped slots");
        }
        self.set_next(Some(Next::Check(next)));
    }

    /// Records an overdue heartbeat as a failed result.
    async fn overdue(&mut self) {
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
        // Only active checks count, as only they count in the expectation.
        let counted = &counters.check_results_stored;
        let active = !matches!(record.monitor.check, Check::Heartbeat(_));
        if self.shared.windows.covers(self.id, at) {
            let mut stored = false;
            if let Some(result) = result {
                match self.shared.store.append_maintenance_result(result).await {
                    Ok(()) => stored = true,
                    Err(error) => tracing::warn!(%error, "could not store the check result"),
                }
            }
            if stored && active {
                Counters::add(counted, 1);
            }
            tracing::debug!("in maintenance; result not applied");
            return Processed {
                applied: false,
                stored,
            };
        }
        let store = &*self.shared.store;
        let state = &mut self.state;
        let applied = pipeline::observe(store, record, state, result, outcome, at).await;
        let mut stored = applied.stored;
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
        }
    }

    /// Saves a resumed state. The write can be held up, by a row lock for
    /// example, and meanwhile the monitor may be paused, edited or removed.
    /// So the task keeps reading its messages while the write runs, and
    /// reads the monitor again on each reload, retrying a failed read with
    /// a backoff and applying only the read issued after the latest reload.
    /// A monitor no longer active has its booking ended at once, at the
    /// slot that was next and has not started, rather than counting
    /// never-run slots until the write is done, and one active again, or
    /// with a new interval, is booked by its new settings (see
    /// [`MonitorTask::look_ahead`]). Everything else waits: the messages
    /// are queued and handled in full after the write, which is never cut
    /// short. Once shutdown is requested, no more reads start.
    async fn save_resumed_state(&mut self, messages: &mut mpsc::UnboundedReceiver<Msg>) {
        enum Event {
            Saved(uptimefish_storage::Result<()>),
            Read(u64, uptimefish_storage::Result<Option<Box<MonitorRecord>>>),
            Retry,
            Message(Option<Msg>),
        }
        let shared = self.shared.clone();
        let state = self.state;
        let account = self.record.as_ref().map(|r| r.account);
        let mut write = shared.store.save_state(self.id, &state);
        // Reloads seen during the write, numbered, and the last applied.
        let mut wanted = 0_u64;
        let mut applied = 0_u64;
        let mut reading = None;
        let mut retry_at = None;
        let mut backoff = REREAD_RETRY;
        let mut open = true;
        self.ended_early = false;
        loop {
            if reading.is_none()
                && retry_at.is_none()
                && applied < wanted
                && !self.stop.is_cancelled()
            {
                reading = Some((wanted, shared.store.monitor(account, self.id)));
            }
            let event = tokio::select! {
                biased;
                saved = &mut write => Event::Saved(saved),
                (seq, read) = async {
                    let (seq, read) = reading.as_mut().expect("guarded");
                    (*seq, read.await)
                }, if reading.is_some() => Event::Read(seq, read.map(|r| r.map(Box::new))),
                () = sleep_until(retry_at), if retry_at.is_some() => Event::Retry,
                msg = messages.recv(), if open => Event::Message(msg),
            };
            match event {
                Event::Saved(saved) => {
                    if let Err(error) = saved {
                        tracing::warn!(%error, "could not save the monitor state");
                    }
                    return;
                }
                Event::Read(seq, read) => {
                    reading = None;
                    // A reload came since this read started, so it may
                    // predate the change: read again instead.
                    if seq < wanted {
                        continue;
                    }
                    match read {
                        Ok(record) => {
                            applied = seq;
                            backoff = REREAD_RETRY;
                            self.look_ahead(record.map(|r| *r));
                        }
                        Err(error) => {
                            tracing::warn!(%error, "could not read the monitor; will retry");
                            retry_at = Some(Instant::now() + backoff);
                            backoff = (backoff * 2).min(REREAD_RETRY_MAX);
                        }
                    }
                }
                Event::Retry => retry_at = None,
                Event::Message(msg) => {
                    open = msg.is_some();
                    self.deferred.push_back(msg);
                    match msg {
                        Some(Msg::Reload) => wanted += 1,
                        // Final: no read can bring the monitor back.
                        Some(Msg::Remove) => {
                            wanted += 1;
                            applied = wanted;
                            self.look_ahead(None);
                        }
                        Some(Msg::Heartbeat(_)) | None => {}
                    }
                }
            }
        }
    }

    /// While a write holds the task up, keeps the booking in step with
    /// `record`, the monitor as just read, `None` if it is gone. When it is
    /// gone or paused, the booking ends at once. When it is active, and was
    /// booked or ended so, it is scheduled by `record`'s settings, as a
    /// reload would: a new interval hands over at the slot that was next,
    /// and a booking ended early is booked again from the next slot. The
    /// queued messages then reconcile the rest.
    fn look_ahead(&mut self, record: Option<MonitorRecord>) {
        match record {
            Some(record) if !record.monitor.paused => {
                if self.booking.is_none() && !self.ended_early {
                    return;
                }
                self.ended_early = false;
                let now = self.shared.clock.now();
                let previous = self.record.replace(record);
                let next = self.schedule(previous.as_ref(), now);
                self.set_next(next);
            }
            _ => {
                if self.booking.is_some() {
                    self.set_next(None);
                    self.ended_early = true;
                }
            }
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
