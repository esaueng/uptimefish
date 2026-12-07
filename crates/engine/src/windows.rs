//! Maintenance windows, as the engine sees them.
//!
//! The engine keeps every window that has not ended in memory, so a check
//! can ask whether its monitor is in maintenance without a storage call.
//! The list is reloaded every [`EngineConfig::maintenance_refresh`] and
//! whenever the API reports a change. Windows are kept from before they
//! start, so a window begins and ends on time between reloads, and for
//! [`KEEP_ENDED`] after they end, so a check that started in a window and
//! finished after it still counts as in it.
//!
//! Each reload also announces windows that are running and whose
//! subscribers have not been told; the first engine to claim one sends the
//! emails. A window is announced only while it runs, at most once: besides
//! the regular reloads, one runs just after each window starts, so a short
//! window is seen while it runs. A window the engine never sees running,
//! because it was over within a millisecond, was ended early before that
//! reload, or fell wholly within engine downtime, is not announced: news of
//! maintenance that is already over is noise.
//!
//! [`EngineConfig::maintenance_refresh`]: crate::EngineConfig::maintenance_refresh

use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uptimeworker_core::monitor::MAX_TIMEOUT;
use uptimeworker_core::{MonitorId, Timestamp};
use uptimeworker_storage::MaintenanceWindow;

use crate::clock::instant_at;
use crate::engine::Shared;

/// How long an ended window is kept: longer than any check can take, since
/// a check counts as in maintenance by when it started.
pub(crate) const KEEP_ENDED: Duration = MAX_TIMEOUT.saturating_mul(10);

/// The windows that have not ended, or ended within [`KEEP_ENDED`], as of
/// the last reload.
#[derive(Debug, Default)]
pub(crate) struct Windows {
    windows: RwLock<Loaded>,
    /// Wakes the reload loop early.
    changed: Notify,
}

impl Windows {
    /// Whether a window covers `monitor` at `at`.
    pub fn covers(&self, monitor: MonitorId, at: Timestamp) -> bool {
        self.read()
            .windows
            .iter()
            .any(|w| w.is_active(at) && w.monitors.binary_search(&monitor).is_ok())
    }

    /// The soonest start subscribers have not been told of that came after
    /// the time the last reload judged which windows were running, and
    /// after `after` if given. One that has passed since is due at once, so
    /// a start that fell while the reload ran is still seen.
    fn next_start(&self, after: Option<Timestamp>) -> Option<Timestamp> {
        let loaded = self.read();
        let after = after.map_or(loaded.at, |after| after.max(loaded.at));
        loaded
            .windows
            .iter()
            .filter(|w| !w.start_notified && w.starts_at > after)
            .map(|w| w.starts_at)
            .min()
    }

    /// Asks for a reload as soon as possible.
    pub fn changed(&self) {
        self.changed.notify_one();
    }

    /// Keeps `windows`, judged running or not as of `at`.
    fn replace(&self, windows: Vec<MaintenanceWindow>, at: Timestamp) {
        let mut windows = windows;
        for window in &mut windows {
            window.monitors.sort_unstable();
        }
        *self
            .windows
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Loaded { windows, at };
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Loaded> {
        // A panic while holding the lock leaves the list consistent.
        self.windows
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The windows as of a reload.
#[derive(Debug)]
struct Loaded {
    windows: Vec<MaintenanceWindow>,
    /// When the reload judged which windows were running.
    at: Timestamp,
}

impl Default for Loaded {
    fn default() -> Self {
        Self {
            windows: Vec::new(),
            at: Timestamp::from_unix_millis(0),
        }
    }
}

/// The longest wait between reloads retrying a running window's start
/// claim: well within any refresh, so a short window is still running.
const CLAIM_RETRY_CAP: Duration = Duration::from_secs(8);

/// What a reload did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reloaded {
    /// Loaded, and every running window's start announced or claimed
    /// elsewhere.
    Done,
    /// Loaded, but a running window's start could not be claimed, as when
    /// the database's clock is behind and does not see it running yet.
    Unclaimed,
    /// Could not load; the last windows are kept.
    Failed,
}

/// Reloads the windows every `maintenance_refresh`, as a window starts, or
/// sooner when told of a change, and tells subscribers about windows that
/// started. `first` is what the startup reload did.
pub(crate) async fn run(shared: Arc<Shared>, stop: CancellationToken, first: Reloaded) {
    let every = shared.config.maintenance_refresh;
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let (mut failures, mut unclaimed) = (0u32, 0u32);
    let mut outcome = first;
    loop {
        match outcome {
            Reloaded::Done => (failures, unclaimed) = (0, 0),
            Reloaded::Unclaimed => (failures, unclaimed) = (0, unclaimed.saturating_add(1)),
            Reloaded::Failed => failures = failures.saturating_add(1),
        }
        let now = tokio::time::Instant::now();
        let retry = if failures > 0 {
            Some(now + retry_delay(failures, every))
        } else if unclaimed > 0 {
            // Stops once a reload finds the window announced, moved or over.
            Some(now + retry_delay(unclaimed, CLAIM_RETRY_CAP.min(every)))
        } else {
            None
        };
        // Just after the start, so the window is active when reloaded. After
        // a failed reload, the last snapshot's next start may be the one it
        // failed on, which the retry covers; waking for it at once would
        // spin while storage is down, so only later ones count.
        let after = (failures > 0).then(|| shared.clock.now());
        let start = shared
            .windows
            .next_start(after)
            .map(|at| instant_at(&*shared.clock, at) + Duration::from_millis(1));
        let wake = match (start, retry) {
            (Some(start), Some(retry)) => Some(start.min(retry)),
            (start, retry) => start.or(retry),
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            _ = ticker.tick() => {}
            () = shared.windows.changed.notified() => {}
            () = sleep_until(wake) => {}
        }
        outcome = reload(&shared).await;
    }
}

/// How long to wait after `failures` failed reloads in a row: doubling
/// from a second, up to `cap`.
fn retry_delay(failures: u32, cap: Duration) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    Duration::from_secs(1)
        .saturating_mul(1 << doublings)
        .min(cap)
}

/// Loads the windows once and starts any notices due.
pub(crate) async fn reload(shared: &Arc<Shared>) -> Reloaded {
    let now = shared.clock.now();
    let keep = i64::try_from(KEEP_ENDED.as_millis()).unwrap_or(i64::MAX);
    let since = Timestamp::from_unix_millis(now.as_unix_millis().saturating_sub(keep));
    let windows = match shared.store.current_maintenance(since).await {
        Ok(windows) => windows,
        Err(error) => {
            tracing::warn!(%error, "could not load maintenance windows; keeping the last ones");
            return Reloaded::Failed;
        }
    };
    let started: Vec<MaintenanceWindow> = windows
        .iter()
        .filter(|w| !w.start_notified && w.is_active(now))
        .cloned()
        .collect();
    shared.windows.replace(windows, now);
    let mut outcome = Reloaded::Done;
    for window in started {
        // Only as the window was read: if it has been moved since, the
        // claim fails and the reload that change brings judges it anew.
        match shared
            .store
            .claim_maintenance_start(window.id, window.starts_at, window.ends_at)
            .await
        {
            Ok(true) => shared.alerts.maintenance_started(window),
            // Announced by another engine, moved, or not yet running by the
            // database's clock: the retry's reload tells which.
            Ok(false) => outcome = Reloaded::Unclaimed,
            Err(error) => {
                tracing::warn!(%error, window = %window.id, "could not claim a maintenance start; will retry");
                outcome = Reloaded::Unclaimed;
            }
        }
    }
    outcome
}

async fn sleep_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use uptimeworker_storage::{AccountId, MaintenanceId};

    use super::*;

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_unix_millis(ms)
    }

    #[test]
    fn covers_listed_monitors_while_active() {
        let windows = Windows::default();
        windows.replace(
            vec![MaintenanceWindow {
                id: MaintenanceId(1),
                account: AccountId(1),
                title: "upgrade".into(),
                description: String::new(),
                starts_at: ts(100),
                ends_at: ts(200),
                monitors: vec![MonitorId(3), MonitorId(1)],
                start_notified: false,
                created_at: ts(0),
                updated_at: ts(0),
            }],
            ts(0),
        );
        assert!(!windows.covers(MonitorId(1), ts(99)));
        assert!(windows.covers(MonitorId(1), ts(100)));
        assert!(windows.covers(MonitorId(3), ts(199)));
        assert!(!windows.covers(MonitorId(2), ts(150)));
        assert!(!windows.covers(MonitorId(1), ts(200)));
    }
}
