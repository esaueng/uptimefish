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
//! Each reload also looks for windows that have started and whose
//! subscribers have not been told; the first engine to claim one sends the
//! emails. Besides the regular reloads, one runs as each window starts, so
//! a window shorter than the refresh interval is still announced on time.
//! A start a reload passes over, as when the window started while it ran,
//! is announced by the next one, even if the window has ended by then. A
//! window entered (or last changed) after it ended is history, not news,
//! and is not announced.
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
    windows: RwLock<Vec<MaintenanceWindow>>,
    /// Wakes the reload loop early.
    changed: Notify,
}

impl Windows {
    /// Whether a window covers `monitor` at `at`.
    pub fn covers(&self, monitor: MonitorId, at: Timestamp) -> bool {
        self.read()
            .iter()
            .any(|w| w.is_active(at) && w.monitors.binary_search(&monitor).is_ok())
    }

    /// The soonest start after `now` that subscribers have not been told
    /// of.
    fn next_start(&self, now: Timestamp) -> Option<Timestamp> {
        self.read()
            .iter()
            .filter(|w| !w.start_notified && w.starts_at > now)
            .map(|w| w.starts_at)
            .min()
    }

    /// Asks for a reload as soon as possible.
    pub fn changed(&self) {
        self.changed.notify_one();
    }

    fn replace(&self, windows: Vec<MaintenanceWindow>) {
        let mut windows = windows;
        for window in &mut windows {
            window.monitors.sort_unstable();
        }
        *self
            .windows
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = windows;
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Vec<MaintenanceWindow>> {
        // A panic while holding the lock leaves the list consistent.
        self.windows
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Reloads the windows every `maintenance_refresh`, as a window starts, or
/// sooner when told of a change, and tells subscribers about windows that
/// started.
pub(crate) async fn run(shared: Arc<Shared>, stop: CancellationToken) {
    // Startup has just loaded them.
    let every = shared.config.maintenance_refresh;
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        // Just after the start, so the window is active when reloaded.
        let start = shared
            .windows
            .next_start(shared.clock.now())
            .map(|at| instant_at(&*shared.clock, at) + Duration::from_millis(1));
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            _ = ticker.tick() => {}
            () = shared.windows.changed.notified() => {}
            () = sleep_until(start) => {}
        }
        reload(&shared).await;
    }
}

/// Loads the windows once and starts any notices due.
pub(crate) async fn reload(shared: &Arc<Shared>) {
    let now = shared.clock.now();
    let keep = i64::try_from(KEEP_ENDED.as_millis()).unwrap_or(i64::MAX);
    let since = Timestamp::from_unix_millis(now.as_unix_millis().saturating_sub(keep));
    let windows = match shared.store.current_maintenance(since).await {
        Ok(windows) => windows,
        Err(error) => {
            tracing::warn!(%error, "could not load maintenance windows; keeping the last ones");
            return;
        }
    };
    let started: Vec<MaintenanceWindow> = windows
        .iter()
        .filter(|w| {
            !w.start_notified
                && w.starts_at <= now
                && (w.is_active(now) || w.updated_at < w.ends_at)
        })
        .cloned()
        .collect();
    shared.windows.replace(windows);
    for window in started {
        match shared.store.claim_maintenance_start(window.id).await {
            Ok(true) => shared.alerts.maintenance_started(window),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, window = %window.id, "could not claim a maintenance start; will retry");
            }
        }
    }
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
        windows.replace(vec![MaintenanceWindow {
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
        }]);
        assert!(!windows.covers(MonitorId(1), ts(99)));
        assert!(windows.covers(MonitorId(1), ts(100)));
        assert!(windows.covers(MonitorId(3), ts(199)));
        assert!(!windows.covers(MonitorId(2), ts(150)));
        assert!(!windows.covers(MonitorId(1), ts(200)));
    }
}
