//! Maintenance windows, as the engine sees them.
//!
//! The engine keeps every window that has not ended in memory, so a check
//! can ask whether its monitor is in maintenance without a storage call.
//! The list is reloaded every [`EngineConfig::maintenance_refresh`] and
//! whenever the API reports a change. Windows are kept from before they
//! start, so a window begins and ends on time between reloads.
//!
//! Each reload also looks for windows that have started and whose
//! subscribers have not been told; the first engine to claim one sends the
//! emails.
//!
//! [`EngineConfig::maintenance_refresh`]: crate::EngineConfig::maintenance_refresh

use std::sync::{Arc, RwLock};

use tokio::sync::Notify;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uptimeworker_core::{MonitorId, Timestamp};
use uptimeworker_storage::MaintenanceWindow;

use crate::engine::Shared;

/// The windows that have not ended, as of the last reload.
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

/// Reloads the windows every `maintenance_refresh`, or sooner
/// when told of a change, and tells subscribers about windows that started.
pub(crate) async fn run(shared: Arc<Shared>, stop: CancellationToken) {
    // Startup has just loaded them.
    let every = shared.config.maintenance_refresh;
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            _ = ticker.tick() => {}
            () = shared.windows.changed.notified() => {}
        }
        reload(&shared).await;
    }
}

/// Loads the windows once and starts any notices due.
pub(crate) async fn reload(shared: &Arc<Shared>) {
    let now = shared.clock.now();
    let windows = match shared.store.current_maintenance(now).await {
        Ok(windows) => windows,
        Err(error) => {
            tracing::warn!(%error, "could not load maintenance windows; keeping the last ones");
            return;
        }
    };
    let started: Vec<MaintenanceWindow> = windows
        .iter()
        .filter(|w| w.is_active(now) && !w.start_notified)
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
