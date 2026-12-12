//! The periodic reconcile of the monitors the engine runs with storage.
//!
//! The API reports a change only to the engine in its own process. With
//! two nodes over one database, an edit made through the node that is not
//! running the engine reaches this one only through storage. So every
//! [`EngineConfig::monitor_resync`] the engine reads the active monitors,
//! each with its saved state, in one statement, and compares them with
//! what it read the time before and with its tasks:
//!
//! - an active monitor without a task gets one, started from the settings
//!   and state just read, as at startup;
//! - a monitor whose `updated_at` moved is told to its task, which reloads
//!   it and its saved state from storage unless it holds that update
//!   already, as when this node's API reported it. The state is read too
//!   because a change made through the other node can start it over, as a
//!   change of check kind does, even when the settings end up as before;
//! - a monitor whose task holds it as active but which the read did not
//!   find, paused or deleted, has its task reload it: a paused one pauses,
//!   as on a reported change, and a deleted one's task ends. This comes
//!   from the tasks, not the last read, so a monitor created through this
//!   node between two reads is covered too. One created after the read's
//!   snapshot is missing from it as well; its task's reload finds it
//!   active, and it carries on.
//!
//! Every write to a monitor's settings moves its `updated_at`; a heartbeat
//! ping does not, as a task reads the last ping again at each deadline. In
//! the steady state, then, a reconcile is that one read and a map lookup per
//! monitor and task: no monitor is read on its own, and no task is sent
//! anything. A change takes effect within one period plus the time the read
//! takes.
//!
//! A read that fails, or takes longer than the period, is logged and tried
//! again at the next tick; nothing the engine runs changes. A change the API
//! reports while a read is under way wins over it: a monitor removed
//! meanwhile is not started again from the read. The reconcile runs within
//! the engine's loop, so once the engine stops or hands over, a read under
//! way is dropped and starts no task.
//!
//! [`EngineConfig::monitor_resync`]: crate::EngineConfig::monitor_resync

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant, Interval, MissedTickBehavior};
use uptimefish_core::{MonitorId, MonitorState, Timestamp};
use uptimefish_storage::MonitorRecord;

use crate::store::Store;

/// The active monitors, each with its saved state.
pub(crate) type Monitors = Vec<(MonitorRecord, Option<MonitorState>)>;

type Read = Pin<Box<dyn Future<Output = Option<Monitors>> + Send>>;

/// When to read the monitors again, and what the last read found.
pub(crate) struct Resync {
    store: Arc<dyn Store>,
    period: Duration,
    ticker: Interval,
    /// The read under way, if any.
    reading: Option<Read>,
    /// Each active monitor's `updated_at`, as last read.
    seen: HashMap<MonitorId, Timestamp>,
    /// Monitors the API reported removed since the read under way began.
    removed: HashSet<MonitorId>,
}

/// What a reconcile asks of the monitor tasks.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    /// Active monitors whose settings may have changed, or that may have no
    /// task, with the settings and state read.
    pub changed: Vec<(MonitorRecord, Option<MonitorState>)>,
    /// Monitors no longer active: paused or deleted.
    pub gone: Vec<MonitorId>,
}

impl Resync {
    /// Starts from what the engine loaded at startup. The first read is
    /// one period from now.
    pub fn new(store: Arc<dyn Store>, period: Duration, loaded: &Monitors) -> Self {
        let mut ticker = tokio::time::interval_at(Instant::now() + period, period);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self {
            store,
            period,
            ticker,
            reading: None,
            seen: loaded
                .iter()
                .map(|(record, _)| (record.monitor.id, record.updated_at))
                .collect(),
            removed: HashSet::new(),
        }
    }

    /// Notes that the API reported `id` removed.
    pub fn removed(&mut self, id: MonitorId) {
        if self.reading.is_some() {
            self.removed.insert(id);
        }
    }

    /// Waits for the next tick and reads the active monitors. A read that
    /// fails is logged and tried again at the following tick. Cancel-safe:
    /// a read under way when this is dropped goes on at the next call.
    pub async fn read(&mut self) -> Monitors {
        loop {
            if self.reading.is_none() {
                self.ticker.tick().await;
                self.removed.clear();
                let store = self.store.clone();
                self.reading = Some(Box::pin(read_monitors(store, self.period)));
            }
            let read = match &mut self.reading {
                Some(read) => read.await,
                None => None,
            };
            self.reading = None;
            if let Some(monitors) = read {
                return monitors;
            }
        }
    }

    /// Compares `monitors`, just read, with the last read and with the
    /// tasks. `has_task` says whether a monitor has a task that has not
    /// ended; `active` lists the monitors whose tasks hold them as active.
    pub fn plan(
        &mut self,
        monitors: Monitors,
        has_task: impl Fn(MonitorId) -> bool,
        active: impl Iterator<Item = MonitorId>,
    ) -> Plan {
        let removed = std::mem::take(&mut self.removed);
        let mut seen = HashMap::with_capacity(monitors.len());
        let mut plan = Plan::default();
        for (record, state) in monitors {
            let id = record.monitor.id;
            if removed.contains(&id) {
                // Read before the removal; left out, so that if it is
                // somehow still there, the next read starts it.
                continue;
            }
            seen.insert(id, record.updated_at);
            if self.seen.get(&id) == Some(&record.updated_at) && has_task(id) {
                continue;
            }
            plan.changed.push((record, state));
        }
        // From the tasks, not the last read: a monitor created through this
        // node after a read, and paused or deleted through the other before
        // the next, was never read as active.
        plan.gone = active
            .filter(|id| !seen.contains_key(id) && !removed.contains(id))
            .collect();
        plan.gone.sort_unstable();
        self.seen = seen;
        if !plan.changed.is_empty() || !plan.gone.is_empty() {
            tracing::debug!(
                changed = plan.changed.len(),
                gone = plan.gone.len(),
                "monitors changed in storage"
            );
        }
        plan
    }
}

/// Reads the active monitors, giving up after `period`. `None`, logged, if
/// the read failed.
async fn read_monitors(store: Arc<dyn Store>, period: Duration) -> Option<Monitors> {
    let read = store.active_monitors_with_states();
    match tokio::time::timeout(period, read).await {
        Ok(Ok(monitors)) => Some(monitors),
        Ok(Err(error)) => {
            tracing::warn!(%error, "could not read the monitors to reconcile; will retry");
            None
        }
        Err(_) => {
            tracing::warn!("reading the monitors to reconcile took too long; will retry");
            None
        }
    }
}
