//! Connects the API's change notifications to the engine.

use uptimefish_api::{AgentResultsHandled, MonitorEvents};
use uptimefish_core::{CheckResult, MonitorId, Timestamp};
use uptimefish_engine::EngineHandle;

/// Forwards what the API commits to the running engine, so edits, pauses,
/// heartbeat pings, maintenance windows and push agents' results take
/// effect without a restart.
#[derive(Debug, Clone)]
pub struct EngineEvents(pub EngineHandle);

impl MonitorEvents for EngineEvents {
    fn monitor_changed(&self, id: MonitorId) {
        self.0.monitor_changed(id);
    }

    fn monitor_removed(&self, id: MonitorId) {
        self.0.monitor_removed(id);
    }

    fn heartbeat(&self, id: MonitorId, at: Timestamp) {
        self.0.heartbeat(id, at);
    }

    fn maintenance_changed(&self) {
        self.0.maintenance_changed();
    }

    fn agent_results(&self, results: Vec<CheckResult>) -> AgentResultsHandled {
        Box::pin(self.0.agent_results(results))
    }
}
