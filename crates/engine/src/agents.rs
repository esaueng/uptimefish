//! Watching whether push agents are online.
//!
//! Every [`WATCH_EVERY`], when [`EngineConfig::agents_enabled`] is set,
//! the engine reads every agent's last contact and works out its status
//! with [`agent_status`]: offline after three of its shortest active
//! monitor's intervals without an authenticated call, and never sooner
//! than two minutes. A change is written to the agent's `offline_since`
//! mark with a compare-and-set, so of several engines exactly one acts on
//! each change, and logged.
//!
//! Going offline raises no incident. A monitor assigned to an agent is
//! only ever moved by its agent's results (see the crate docs), so while
//! the agent is silent its monitors simply keep their last state: their
//! evaluation pauses. When the agent returns, the results it buffered are
//! applied in time order and evaluation carries on from there.
//!
//! The mark is where one "agent offline" and one "back online"
//! notification to the account would be sent; this release records and
//! shows the change but sends no notification yet.
//!
//! [`EngineConfig::agents_enabled`]: crate::EngineConfig::agents_enabled

use std::sync::Arc;
use std::time::Duration;

use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uptimefish_core::Timestamp;
use uptimefish_core::agent::{AgentStatus, agent_status, offline_after};
use uptimefish_storage::{AgentLiveness, AgentMark};

use crate::engine::Shared;
use crate::store::Store;

/// How often agents' statuses are worked out.
pub(crate) const WATCH_EVERY: Duration = Duration::from_secs(15);

/// A change in an agent's status that this engine recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    /// Offline since this time: its last contact plus the allowance.
    Offline(Timestamp),
    Online,
}

/// Watches agents until `stop` is cancelled.
pub(crate) async fn run(shared: Arc<Shared>, stop: CancellationToken) {
    let mut ticker = tokio::time::interval(WATCH_EVERY);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            _ = ticker.tick() => {}
        }
        watch(&*shared.store, shared.clock.now()).await;
    }
}

/// One pass: records each agent whose status changed. Returns the
/// changes this call recorded.
pub(crate) async fn watch(store: &dyn Store, now: Timestamp) -> Vec<(AgentLiveness, Change)> {
    let agents = match store.agent_liveness().await {
        Ok(agents) => agents,
        Err(error) => {
            tracing::warn!(%error, "could not read the agents; will retry");
            return Vec::new();
        }
    };
    let mut changes = Vec::new();
    for liveness in agents {
        let agent = &liveness.agent;
        let status = agent_status(agent.last_seen_at, liveness.shortest_interval, now);
        let change = match (status, agent.offline_since) {
            // An agent never seen is never offline, so it has a last contact.
            (AgentStatus::Offline, None) => match agent.last_seen_at {
                Some(seen) => {
                    Change::Offline(seen.saturating_add(offline_after(liveness.shortest_interval)))
                }
                None => continue,
            },
            (AgentStatus::Online | AgentStatus::NeverSeen, Some(_)) => Change::Online,
            _ => continue,
        };
        let mark = match (change, agent.last_seen_at) {
            (Change::Offline(since), Some(seen)) => AgentMark::Offline { seen, since },
            (Change::Offline(_), None) => continue,
            (Change::Online, _) => AgentMark::Online,
        };
        match store.set_agent_offline(agent.id, mark).await {
            Ok(true) => {
                match change {
                    Change::Offline(_) => tracing::warn!(
                        agent = %agent.id,
                        account = %agent.account,
                        "agent offline; its monitors wait for it"
                    ),
                    Change::Online => tracing::info!(
                        agent = %agent.id,
                        account = %agent.account,
                        "agent back online"
                    ),
                }
                changes.push((liveness, change));
            }
            // Another engine recorded it first.
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(agent = %agent.id, %error, "could not record the agent's status; will retry");
            }
        }
    }
    changes
}
