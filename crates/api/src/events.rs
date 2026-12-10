//! Telling the check engine what changed.
//!
//! The API writes monitors and pings to storage, and the engine schedules
//! checks from what it has loaded. [`MonitorEvents`] lets the server connect
//! the two without this crate depending on the engine: the server passes an
//! implementation that forwards to it, and tests pass a recorder.

use uptimefish_core::{CheckResult, MonitorId, Timestamp};

/// Receives changes the API has already committed to storage. Calls must
/// return quickly; an implementation that needs to do work queues it.
pub trait MonitorEvents: Send + Sync + 'static {
    /// A monitor was created, edited, paused, resumed or had its channels
    /// changed. Reload it from storage.
    fn monitor_changed(&self, id: MonitorId);

    /// A monitor was deleted.
    fn monitor_removed(&self, id: MonitorId);

    /// A heartbeat ping for the monitor arrived at `at` and was recorded.
    fn heartbeat(&self, id: MonitorId, at: Timestamp);

    /// A maintenance window was created, changed, ended or deleted. Reload
    /// the current windows. Engines that poll for them may ignore it.
    fn maintenance_changed(&self) {}

    /// Results a push agent sent, already checked: each is for a monitor
    /// assigned to the agent at its `location`, in the agent's account,
    /// within the accepted time window, and each monitor's results come
    /// oldest first. Apply them as the monitor's observations. The default
    /// drops them, for engines without agents.
    fn agent_results(&self, results: Vec<CheckResult>) {
        let _ = results;
    }
}

/// Ignores every event, for tools and tests that run no engine.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopMonitorEvents;

impl MonitorEvents for NoopMonitorEvents {
    fn monitor_changed(&self, _id: MonitorId) {}

    fn monitor_removed(&self, _id: MonitorId) {}

    fn heartbeat(&self, _id: MonitorId, _at: Timestamp) {}
}
