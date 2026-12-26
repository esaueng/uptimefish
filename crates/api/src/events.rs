//! Telling the check engine what changed.
//!
//! The API writes monitors and pings to storage, and the engine schedules
//! checks from what it has loaded. [`MonitorEvents`] lets the server connect
//! the two without this crate depending on the engine: the server passes an
//! implementation that forwards to it, and tests pass a recorder.

use std::future::Future;
use std::pin::Pin;

use uptimefish_core::{CheckResult, MonitorId, Timestamp};

/// Resolves once a push agent's results are handled: `true` when every one
/// was stored (and applied, if newest) or deliberately dropped, `false`
/// when any was not, so the agent must send the batch again.
pub type AgentResultsHandled = Pin<Box<dyn Future<Output = bool> + Send>>;

/// Resolves once a check asked for with [`MonitorEvents::check_now`] has
/// finished: to its result, or to `None` if no check was run.
pub type CheckNowFinished = Pin<Box<dyn Future<Output = Option<CheckResult>> + Send>>;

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
    /// oldest first. Apply them as the monitor's observations, and resolve
    /// the returned future once they are stored. The API forgets the batch
    /// only after `true`; storing an agent's result again must be harmless.
    /// The default handles nothing and answers `false`, for engines without
    /// agents.
    fn agent_results(&self, results: Vec<CheckResult>) -> AgentResultsHandled {
        let _ = results;
        Box::pin(std::future::ready(false))
    }

    /// Check a monitor now, besides its schedule. The API has made sure that
    /// it is active and checked by the server itself. The call asks for the
    /// check, so dropping the returned future, or never polling it, must not
    /// call it off. Resolve it once the check's result is stored and applied
    /// to the monitor's state, or to `None` if none was run, at once where
    /// no engine runs. The default runs nothing, for tools without an engine.
    fn check_now(&self, id: MonitorId) -> CheckNowFinished {
        let _ = id;
        Box::pin(std::future::ready(None))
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
