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
use uptimeworker_storage::{MaintenanceId, MaintenanceWindow};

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

    /// The soonest start after `judged` that subscribers have not been told
    /// of. It may have passed: a start after the last reload judged which
    /// windows run has had no claim yet.
    fn next_start(&self, judged: Timestamp) -> Option<Timestamp> {
        self.read()
            .iter()
            .filter(|w| !w.start_notified && w.starts_at > judged)
            .map(|w| w.starts_at)
            .min()
    }

    /// Whether a window running at `now`, and started by `judged`, has a
    /// start claim pending: not announced, as far as this engine knows,
    /// whether its claim was refused, failed, or never tried because a
    /// reload failed. A later start is [`Self::next_start`]'s.
    fn claim_pending(&self, judged: Timestamp, now: Timestamp) -> bool {
        self.read()
            .iter()
            .any(|w| !w.start_notified && w.starts_at <= judged && w.is_active(now))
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
        *self.write() = windows;
    }

    /// Notes that this engine announced window `id`.
    fn announced(&self, id: MaintenanceId) {
        if let Some(window) = self.write().iter_mut().find(|w| w.id == id) {
            window.start_notified = true;
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Vec<MaintenanceWindow>> {
        // A panic while holding the lock leaves the list consistent.
        self.windows
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Vec<MaintenanceWindow>> {
        self.windows
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The longest wait between reloads retrying a pending start claim: well
/// within any refresh, so a short window is still running.
const CLAIM_RETRY_CAP: Duration = Duration::from_secs(8);

/// When the windows task next reloads, besides its regular refresh and
/// changes it is told of: the earliest of
///
/// - a retry after `read_failures` failed reloads in a row, doubling from a
///   second up to `refresh`;
/// - a retry of pending start claims, after `claim_attempts` reloads in a
///   row that left one pending (refused, failed, or not tried because the
///   reload failed), doubling from a second up to [`CLAIM_RETRY_CAP`],
///   whatever the read failures;
/// - just after `next_start`, the next cached start since the last reload
///   judged which windows run, so the window is running when reloaded. A
///   start that has passed since has had no claim yet, so it is due at
///   once.
///
/// Every retry is at least a second away, and each start is due once, so
/// nothing spins.
fn next_wake(
    now: tokio::time::Instant,
    refresh: Duration,
    read_failures: u32,
    claim_attempts: u32,
    next_start: Option<tokio::time::Instant>,
) -> Option<tokio::time::Instant> {
    let read_retry = (read_failures > 0).then(|| now + retry_delay(read_failures, refresh));
    let claim_retry = (claim_attempts > 0)
        .then(|| now + retry_delay(claim_attempts, CLAIM_RETRY_CAP.min(refresh)));
    let start = next_start.map(|at| at + Duration::from_millis(1));
    [read_retry, claim_retry, start].into_iter().flatten().min()
}

/// Reloads the windows every `maintenance_refresh`, at [`next_wake`], or
/// sooner when told of a change, and tells subscribers about windows that
/// started. `loaded` is the startup reload's [`reload`] result.
pub(crate) async fn run(shared: Arc<Shared>, stop: CancellationToken, loaded: Option<Timestamp>) {
    let every = shared.config.maintenance_refresh;
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut read_failures = u32::from(loaded.is_none());
    let mut claim_attempts = 0u32;
    // When the last reload judged which windows run. After a failed
    // reload, no claim was tried; starts until then wait on the back-off.
    let mut judged = loaded.unwrap_or_else(|| shared.clock.now());
    loop {
        let now = shared.clock.now();
        // Stops once a reload finds the window announced, moved or over.
        claim_attempts = if shared.windows.claim_pending(judged, now) {
            claim_attempts.saturating_add(1)
        } else {
            0
        };
        let next_start = shared
            .windows
            .next_start(judged)
            .map(|at| instant_at(&*shared.clock, at));
        let wake = next_wake(
            tokio::time::Instant::now(),
            every,
            read_failures,
            claim_attempts,
            next_start,
        );
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            _ = ticker.tick() => {}
            () = shared.windows.changed.notified() => {}
            () = sleep_until(wake) => {}
        }
        (read_failures, judged) = match reload(&shared).await {
            Some(at) => (0, at),
            None => (read_failures.saturating_add(1), shared.clock.now()),
        };
    }
}

/// Doubling from a second with each of `attempts`, up to `cap`.
fn retry_delay(attempts: u32, cap: Duration) -> Duration {
    let doublings = attempts.saturating_sub(1).min(16);
    Duration::from_secs(1)
        .saturating_mul(1 << doublings)
        .min(cap)
}

/// Loads the windows once and starts any notices due. Returns when it
/// judged which windows run, or `None` if the windows could not be read,
/// keeping the last ones.
pub(crate) async fn reload(shared: &Arc<Shared>) -> Option<Timestamp> {
    let keep = i64::try_from(KEEP_ENDED.as_millis()).unwrap_or(i64::MAX);
    let since = shared.clock.now().as_unix_millis().saturating_sub(keep);
    let windows = match shared
        .store
        .current_maintenance(Timestamp::from_unix_millis(since))
        .await
    {
        Ok(windows) => windows,
        Err(error) => {
            tracing::warn!(%error, "could not load maintenance windows; keeping the last ones");
            return None;
        }
    };
    // Read after the windows, so a window that started while they were
    // read gets its claim now, not a retry that may come after it ends.
    let now = shared.clock.now();
    let started: Vec<MaintenanceWindow> = windows
        .iter()
        .filter(|w| !w.start_notified && w.is_active(now))
        .cloned()
        .collect();
    shared.windows.replace(windows);
    for window in started {
        // Only as the window was read: if it has been moved since, the
        // claim fails and the reload that change brings judges it anew.
        // Refused (announced by another engine, moved, or not yet running
        // by the database's clock) or failed, it stays pending.
        match shared
            .store
            .claim_maintenance_start(window.id, window.starts_at, window.ends_at)
            .await
        {
            Ok(true) => {
                shared.windows.announced(window.id);
                shared.alerts.maintenance_started(window);
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, window = %window.id, "could not claim a maintenance start; will retry");
            }
        }
    }
    Some(now)
}

async fn sleep_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use uptimeworker_storage::AccountId;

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

    #[test]
    fn wakes_at_the_earliest_of_its_reasons() {
        let now = tokio::time::Instant::now();
        let refresh = Duration::from_secs(60);
        let s = |n: u64| Some(now + Duration::from_secs(n));
        let ms = Duration::from_millis(1);
        let start = |n: u64| Some(now + Duration::from_secs(n));
        // (read failures, claim attempts, next start, wake)
        let cases = [
            (0, 0, None, None),
            (0, 0, start(5), s(5).map(|at| at + ms)),
            (1, 0, None, s(1)),
            (3, 0, None, s(4)),
            (7, 0, None, s(60)),
            (30, 0, None, s(60)),
            (0, 1, None, s(1)),
            (0, 4, None, s(8)),
            (0, 30, None, s(8)),
            // Read failures do not stretch a pending claim's retries.
            (6, 5, None, s(8)),
            (6, 1, None, s(1)),
            // Nor hide a cached start.
            (6, 0, start(8), s(8).map(|at| at + ms)),
            (6, 5, start(3), s(3).map(|at| at + ms)),
            (1, 4, start(30), s(1)),
            // A start that has passed is due at once.
            (0, 0, Some(now), Some(now + ms)),
        ];
        for (read_failures, claim_attempts, next_start, wake) in cases {
            assert_eq!(
                next_wake(now, refresh, read_failures, claim_attempts, next_start),
                wake,
                "read failures {read_failures}, claim attempts {claim_attempts}, start {next_start:?}"
            );
        }
        // A short refresh caps both.
        let short = Duration::from_secs(5);
        assert_eq!(next_wake(now, short, 9, 0, None), s(5));
        assert_eq!(next_wake(now, short, 0, 9, None), s(5));
    }

    #[test]
    fn a_running_unannounced_window_is_pending() {
        let windows = Windows::default();
        let window = |id: u64, start: i64, end: i64| MaintenanceWindow {
            id: MaintenanceId(id),
            account: AccountId(1),
            title: "upgrade".into(),
            description: String::new(),
            starts_at: ts(start),
            ends_at: ts(end),
            monitors: vec![MonitorId(1)],
            start_notified: false,
            created_at: ts(0),
            updated_at: ts(0),
        };
        windows.replace(vec![window(1, 100, 200), window(2, 300, 400)]);
        assert!(!windows.claim_pending(ts(99), ts(99)));
        assert_eq!(windows.next_start(ts(99)), Some(ts(100)));
        // Running: pending, and the next start is the later one.
        assert!(windows.claim_pending(ts(150), ts(150)));
        assert_eq!(windows.next_start(ts(150)), Some(ts(300)));
        // Started since the last judgement: not yet tried, so not on the
        // back-off but the next start, though it has passed.
        assert!(!windows.claim_pending(ts(99), ts(150)));
        assert_eq!(windows.next_start(ts(99)), Some(ts(100)));
        windows.announced(MaintenanceId(1));
        assert!(!windows.claim_pending(ts(150), ts(150)));
        assert!(!windows.claim_pending(ts(200), ts(200)), "over");
        assert_eq!(windows.next_start(ts(400)), None);
    }
}
