//! Finding the outbox rows of a monitor's transitions whose write failed,
//! and may have committed with a row whose id this engine never learned.
//!
//! No claim takes such a row, as claims leave a process's own rows alone,
//! so its monitor's task looks it up ([`Lookups`]) and sends it if this
//! engine still holds it and it is within the replay window. The lookup
//! never holds up the monitor: it runs in the background, each read cut
//! off at [`LOOKUP_TIMEOUT`], while the task goes on applying and storing
//! results. Only the monitor's alerts wait: those raised after the failed
//! write are held in the task, in order, until a lookup answers, so none
//! goes out ahead of the row still owed. Then the row found, if any, goes
//! out first, and the held alerts after it, in row order.
//!
//! - **Found.** The write committed. The row is sent if this engine still
//!   holds it and it is within the replay window; held elsewhere, sent or
//!   expired, it is not.
//! - **Not found.** The write most likely rolled back, and the next result
//!   retries the transition with a row of its own. In case its commit was
//!   still under way, the row is looked for again every [`LOOK_AGAIN`],
//!   until [`UNCONFIRMED_LOOKUP`] after the write failed; a row found
//!   meanwhile is sent, after any alert raised since.
//! - **Failed or timed out.** Tried again after a backoff from
//!   [`RETRY_FIRST`], doubling up to [`RETRY_MAX`]. While no lookup has
//!   answered, the monitor's new alerts stay held, for at most
//!   [`GIVE_UP`] after the write failed. Then the lookup is given up and
//!   logged, the held alerts go out, and the row, if it committed, is left
//!   for another process to take over once this one stops.
//!
//! If the task ends with alerts still held, as when the engine stops, they
//! are sent then, ahead of the row still owed: the row is left for another
//! process, whose claim does not send a down after its own recovery (see
//! [`OutboxClaim::superseded`](uptimefish_storage::OutboxClaim::superseded)).

use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::Instant;
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_storage::{OUTBOX_REPLAY_WINDOW, OutboxEntry, Page};

use crate::alert::{Alert, Alerts};
use crate::outbox::{Raiser, Unconfirmed};
use crate::store::Store;

/// The longest one lookup may take: the storage pool's wait for a
/// connection, and 10 s more for the read.
pub(crate) const LOOKUP_TIMEOUT: Duration = crate::monitor_task::PING_READ_TIMEOUT;
/// How soon after the write failed the row is first looked up, so a commit
/// still finishing as the error came back is seen.
pub(crate) const FIRST_LOOKUP: Duration = Duration::from_secs(5);
/// How often a row not found is looked for again.
pub(crate) const LOOK_AGAIN: Duration = Duration::from_secs(20);
/// How long after the write failed a row not found is still looked for.
pub(crate) const UNCONFIRMED_LOOKUP: Duration = Duration::from_secs(60);
/// The wait before trying a failed lookup again, doubled after each
/// failure in a row up to [`RETRY_MAX`].
pub(crate) const RETRY_FIRST: Duration = Duration::from_secs(5);
/// The longest wait between lookups that fail.
pub(crate) const RETRY_MAX: Duration = Duration::from_secs(60);
/// How long after the write failed a row no lookup could answer for is
/// waited for, with the monitor's newer alerts held behind it. Well inside
/// the replay window, so the alerts held are still timely.
pub(crate) const GIVE_UP: Duration = Duration::from_secs(10 * 60);
/// How many of a monitor's newest outbox rows a lookup reads. The row is
/// among the newest: the monitor raises few others meanwhile.
const UNCONFIRMED_ROWS: u32 = 20;
/// The most transitions a task looks for at once; older ones are
/// forgotten.
const MAX_UNCONFIRMED: usize = 8;

/// A transition whose write failed, which a lookup may find.
#[derive(Debug, Clone, Copy)]
struct Owed {
    unconfirmed: Unconfirmed,
    failed_at: Instant,
    /// Whether a lookup has answered since, not finding it.
    answered: bool,
}

/// What one lookup read: the monitor's newest rows, or why it could not.
type Looked = Result<Vec<OutboxEntry>, String>;

/// A monitor task's lookups of its transitions whose write failed, and the
/// alerts held behind them.
pub(crate) struct Lookups {
    owed: Vec<Owed>,
    held: Vec<Alert>,
    running: Option<JoinHandle<Looked>>,
    /// When to start the next lookup, if one is due.
    next_at: Option<Instant>,
    /// Lookups that failed in a row.
    failures: u32,
}

impl Lookups {
    pub fn new() -> Self {
        Self {
            owed: Vec::new(),
            held: Vec::new(),
            running: None,
            next_at: None,
            failures: 0,
        }
    }

    /// Notes a transition whose write failed, and looks it up soon.
    pub fn add(&mut self, unconfirmed: Unconfirmed) {
        if self.owed.len() >= MAX_UNCONFIRMED {
            self.owed.remove(0);
        }
        let now = Instant::now();
        self.owed.push(Owed {
            unconfirmed,
            failed_at: now,
            answered: false,
        });
        if self.running.is_none() {
            let first = now + FIRST_LOOKUP;
            self.next_at = Some(self.next_at.map_or(first, |at| at.min(first)));
        }
    }

    /// Whether a lookup is running or due.
    pub fn active(&self) -> bool {
        self.running.is_some() || self.next_at.is_some()
    }

    /// Whether the monitor's new alerts are held: a transition is owed that
    /// no lookup has answered for.
    fn holding(&self) -> bool {
        self.owed.iter().any(|owed| !owed.answered)
    }

    /// Sends `alert`, or holds it behind a row no lookup has answered for.
    pub fn dispatch(&mut self, alerts: &Arc<Alerts>, alert: Alert) {
        if self.holding() {
            tracing::info!(
                outbox = ?alert.outbox.as_ref().map(|hold| hold.id.get()),
                "holding the alert behind one whose write lost its reply, until a lookup answers"
            );
            self.held.push(alert);
        } else {
            alerts.dispatch(alert);
        }
    }

    /// Waits for the next lookup to end, starting it when it is due, and
    /// returns what it read. Cancel-safe: a lookup under way runs on, and
    /// is waited for again.
    pub async fn next(&mut self, store: &Arc<dyn Store>, monitor: MonitorId) -> Looked {
        loop {
            if let Some(running) = self.running.as_mut() {
                let looked = running.await;
                self.running = None;
                return looked.unwrap_or_else(|error| Err(error.to_string()));
            }
            let Some(at) = self.next_at else {
                return std::future::pending().await;
            };
            tokio::time::sleep_until(at).await;
            self.next_at = None;
            let store = store.clone();
            self.running = Some(tokio::spawn(async move {
                let read = store.monitor_outbox(monitor, Page::first(UNCONFIRMED_ROWS));
                match tokio::time::timeout(LOOKUP_TIMEOUT, read).await {
                    Ok(Ok(rows)) => Ok(rows),
                    Ok(Err(error)) => Err(error.to_string()),
                    Err(_) => Err("timed out".to_owned()),
                }
            }));
        }
    }

    /// Acts on what a lookup read (see the module docs): sends the rows
    /// found that `raiser` still holds and that are within the window at
    /// `now`, then the alerts no longer held, in row order, and schedules
    /// the next lookup if one is still owed.
    pub fn looked_up(
        &mut self,
        looked: Looked,
        raiser: &Raiser,
        alerts: &Arc<Alerts>,
        now: Timestamp,
    ) {
        let mut found = Vec::new();
        match looked {
            Ok(rows) => {
                self.failures = 0;
                let window = i64::try_from(OUTBOX_REPLAY_WINDOW.as_millis()).unwrap_or(i64::MAX);
                let oldest =
                    Timestamp::from_unix_millis(now.as_unix_millis().saturating_sub(window));
                self.owed.retain_mut(|owed| {
                    let Some(row) = rows.iter().find(|row| owed.unconfirmed.matches(row)) else {
                        owed.answered = true;
                        return owed.failed_at.elapsed() < UNCONFIRMED_LOOKUP;
                    };
                    if raiser.holds(row) && row.created_at >= oldest {
                        tracing::info!(
                            outbox = %row.id,
                            event = owed.unconfirmed.event,
                            "found the alert a write whose reply was lost committed; sending it"
                        );
                        found.push(Alert::from_outbox(row, raiser.hold(row.id)));
                    } else {
                        tracing::info!(
                            outbox = %row.id,
                            event = owed.unconfirmed.event,
                            "found the alert a write whose reply was lost committed, but it is \
                             sent, expired or held elsewhere; not sending it here"
                        );
                    }
                    false
                });
                self.next_at = (!self.owed.is_empty()).then(|| Instant::now() + LOOK_AGAIN);
            }
            Err(error) => {
                self.failures = self.failures.saturating_add(1);
                let given_up = self
                    .owed
                    .iter()
                    .filter(|owed| !owed.answered && owed.failed_at.elapsed() >= GIVE_UP)
                    .count();
                self.owed.retain(|owed| {
                    let elapsed = owed.failed_at.elapsed();
                    if owed.answered {
                        elapsed < UNCONFIRMED_LOOKUP
                    } else {
                        elapsed < GIVE_UP
                    }
                });
                if given_up > 0 {
                    tracing::error!(
                        %error,
                        alerts = given_up,
                        held = self.held.len(),
                        after = ?GIVE_UP,
                        "could not look up an alert whose write may have committed; giving up on \
                         it, sending the alerts held behind it, and leaving it to another process"
                    );
                } else if self.holding() {
                    tracing::warn!(
                        %error,
                        held = self.held.len(),
                        "could not look up an alert whose write may have committed; still holding \
                         the monitor's newer alerts behind it, and trying again"
                    );
                } else {
                    tracing::warn!(%error, "could not look up an alert whose write may have committed; trying again");
                }
                let doublings = self.failures.saturating_sub(1).min(16);
                let wait = RETRY_FIRST.saturating_mul(1 << doublings).min(RETRY_MAX);
                self.next_at = (!self.owed.is_empty()).then(|| Instant::now() + wait);
            }
        }
        if !self.holding() {
            found.append(&mut self.held);
        }
        Self::send(alerts, found);
    }

    /// Sends `alerts` in row order: the order they were raised in.
    fn send(alerts: &Arc<Alerts>, mut sending: Vec<Alert>) {
        sending.sort_by_key(|alert| alert.outbox.as_ref().map_or(u64::MAX, |hold| hold.id.get()));
        for alert in sending {
            alerts.dispatch(alert);
        }
    }

    /// Sends the alerts still held, as the task ends: better out of order
    /// than never, as the row they wait for is left to another process.
    pub fn leave(&mut self, alerts: &Arc<Alerts>) {
        if self.held.is_empty() {
            return;
        }
        tracing::warn!(
            held = self.held.len(),
            "the monitor's task is ending with alerts held behind one whose write lost its \
             reply; sending them now, so they may go out ahead of it"
        );
        Self::send(alerts, std::mem::take(&mut self.held));
    }
}

impl Drop for Lookups {
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            running.abort();
        }
    }
}
