//! The storage calls the engine makes.
//!
//! A narrow trait over [`Storage`], so the engine's tests can use a small
//! in-memory fake and inject failures.

use std::sync::Arc;

use async_trait::async_trait;
use uptimefish_core::{CheckResult, Incident, LocationId, MonitorId, MonitorState, Timestamp};
use uptimefish_storage::{
    AccountId, AgentLiveness, AgentMark, Channel, ClaimToken, EMAIL_KIND, IncidentRecord,
    MaintenanceId, MaintenanceWindow, MonitorRecord, NewDelivery, NewOutbox, OutboxClaim, OutboxId,
    OutboxProgress, OutboxPruned, Result, SenderId, Storage, StorageError, SubscriberTarget,
};

pub(crate) use EngineStore as Store;

/// Storage operations used by [`crate::Engine::with_store`]. Implementations
/// must preserve the atomic state, incident and outbox writes described below.
///
/// Writes that go with an agent's result (its `location` is an agent) are
/// made only while the monitor still runs from that agent, checked in the
/// write's own transaction, and otherwise fail with
/// `Conflict(NotAssigned)`, writing nothing. For the incident writes, which
/// carry no result, `on` names the agent. Other results are written as
/// before.
#[async_trait]
pub trait EngineStore: Send + Sync + 'static {
    /// A prior journal replay can delay missed heartbeat checks.
    async fn heartbeats_resume_at(&self) -> Result<Option<Timestamp>> {
        Ok(None)
    }

    /// Monitors that are not paused, each with its saved state if it has
    /// one, read together, for startup.
    async fn active_monitors_with_states(
        &self,
    ) -> Result<Vec<(MonitorRecord, Option<MonitorState>)>>;
    /// One monitor, paused or not, or `None` if it does not exist. Without
    /// an account, only active monitors are found.
    async fn monitor(
        &self,
        account: Option<AccountId>,
        id: MonitorId,
    ) -> Result<Option<MonitorRecord>>;
    /// One monitor's saved state.
    async fn state(&self, account: AccountId, id: MonitorId) -> Result<Option<MonitorState>>;
    async fn append_result(&self, result: &CheckResult) -> Result<()>;
    /// Appends the result of a transition that has committed, without the
    /// agent's assignment check: it was taken, and its transition written,
    /// while the agent ran the monitor, so it belongs in the history even
    /// if the monitor has moved since. An agent's result is still stored
    /// once.
    async fn append_applied_result(&self, result: &CheckResult) -> Result<()>;
    async fn save_state(&self, id: MonitorId, state: &MonitorState) -> Result<()>;
    /// Appends a result and saves the state it led to together: both or
    /// neither.
    async fn record_observation(&self, result: &CheckResult, state: &MonitorState) -> Result<()>;
    /// Opens an incident and saves the state together, for a result of
    /// the agent `on`, if any. With `outbox`, writes the down alert to the
    /// alert outbox in the same transaction and returns its row.
    async fn open_incident(
        &self,
        incident: &Incident,
        state: &MonitorState,
        on: Option<LocationId>,
        outbox: Option<&NewOutbox>,
    ) -> Result<(IncidentRecord, Option<OutboxId>)>;
    /// Resolves the open incident, if any, and saves the state together,
    /// for a result of the agent `on`, if any. With `outbox`, writes the
    /// recovery alert to the alert outbox in the same transaction, if it
    /// resolved an incident, and returns its row.
    async fn resolve_incident(
        &self,
        id: MonitorId,
        at: Timestamp,
        state: &MonitorState,
        on: Option<LocationId>,
        outbox: Option<&NewOutbox>,
    ) -> Result<(Option<IncidentRecord>, Option<OutboxId>)>;
    /// Whether `owner` still holds the outbox row under `token`, unsent and
    /// unexpired, noting the time: checked before each delivery attempt.
    async fn fence_outbox(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        now: Timestamp,
    ) -> Result<bool>;
    /// Marks the outbox row sent, if `owner` still holds it under `token`.
    async fn outbox_sent(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        now: Timestamp,
    ) -> Result<bool>;
    /// Takes over unsent outbox rows other processes left, as the claim
    /// `token` (see [`Storage::claim_outbox`]).
    async fn claim_outbox(
        &self,
        owner: &SenderId,
        epoch: Option<u64>,
        token: &ClaimToken,
        now: Timestamp,
        limit: u32,
    ) -> Result<OutboxClaim>;
    /// Recipients already delivered or denied by the standby quota.
    async fn outbox_progress(&self, id: OutboxId) -> Result<OutboxProgress>;
    /// Recipients known locally after all delivery history reads fail.
    /// The engine skips these recipients, keeps email pending and applies
    /// its normal fallback to other channels. Do not retry remote reads here.
    async fn fallback_progress(&self, _id: OutboxId) -> OutboxProgress {
        OutboxProgress::default()
    }
    async fn prune_outbox(&self, before: Timestamp) -> Result<OutboxPruned>;
    async fn monitor_channels(&self, account: AccountId, id: MonitorId) -> Result<Vec<Channel>>;
    async fn record_delivery(&self, delivery: &NewDelivery) -> Result<()>;
    /// Email alerts delivered this calendar month.
    async fn monthly_emails(&self, account: AccountId, at: Timestamp) -> Result<u32>;
    async fn prune_results(&self, before: Timestamp) -> Result<u64>;
    async fn prune_rollups(&self, before: Timestamp) -> Result<u64>;
    async fn prune_deliveries(&self, before: Timestamp) -> Result<u64>;
    async fn prune_sessions(&self, now: Timestamp) -> Result<u64>;
    /// Stores a result from a maintenance window, flagged so it never
    /// counts against uptime.
    async fn append_maintenance_result(&self, result: &CheckResult) -> Result<()>;
    /// Stores the result of a check that someone asked for soon after
    /// another, flagged so that asking often never moves the uptime. Only
    /// this node's own checks can be asked for, so never an agent's.
    async fn append_extra_result(&self, result: &CheckResult) -> Result<()>;
    /// Windows, in every account, that have not ended at `now`.
    async fn current_maintenance(&self, now: Timestamp) -> Result<Vec<MaintenanceWindow>>;
    /// `true` only for the first caller, who tells subscribers it started,
    /// and only while the window still has the times the caller read and
    /// is running when the claim takes effect.
    async fn claim_maintenance_start(
        &self,
        id: MaintenanceId,
        starts_at: Timestamp,
        ends_at: Timestamp,
    ) -> Result<bool>;
    async fn monitor_subscribers(&self, monitor: MonitorId) -> Result<Vec<SubscriberTarget>>;
    async fn maintenance_subscribers(&self, id: MaintenanceId) -> Result<Vec<SubscriberTarget>>;
    async fn prune_unconfirmed_subscribers(&self, before: Timestamp) -> Result<u64>;
    async fn server_secret(&self, name: &str, candidate: &[u8]) -> Result<Vec<u8>>;
    async fn prune_agent_batches(&self, before: Timestamp) -> Result<u64>;
    /// When the newest stored result for the monitor started.
    async fn newest_result_at(&self, monitor: MonitorId) -> Result<Option<Timestamp>>;
    /// Every agent and its shortest active interval.
    async fn agent_liveness(&self) -> Result<Vec<AgentLiveness>>;
    /// `true` only for the call that changed the mark.
    async fn set_agent_offline(&self, agent: LocationId, mark: AgentMark) -> Result<bool>;
}

/// The engine's view of the shared [`Storage`].
pub(crate) struct StorageStore(pub Arc<dyn Storage>);

#[async_trait]
impl Store for StorageStore {
    async fn heartbeats_resume_at(&self) -> Result<Option<Timestamp>> {
        self.0.heartbeats_resume_at().await
    }

    async fn active_monitors_with_states(
        &self,
    ) -> Result<Vec<(MonitorRecord, Option<MonitorState>)>> {
        self.0.active_monitors_with_states().await
    }

    async fn monitor(
        &self,
        account: Option<AccountId>,
        id: MonitorId,
    ) -> Result<Option<MonitorRecord>> {
        match account {
            Some(account) => match self.0.monitor(account, id).await {
                Ok(record) => Ok(Some(record)),
                Err(StorageError::NotFound) => Ok(None),
                Err(e) => Err(e),
            },
            None => self.0.active_monitor(id).await,
        }
    }

    async fn state(&self, account: AccountId, id: MonitorId) -> Result<Option<MonitorState>> {
        self.0.monitor_state(account, id).await
    }

    async fn append_result(&self, result: &CheckResult) -> Result<()> {
        if result.location.is_agent() {
            return self.0.append_agent_result(result, false).await;
        }
        self.0.append_results(std::slice::from_ref(result)).await
    }

    async fn append_applied_result(&self, result: &CheckResult) -> Result<()> {
        self.0.append_results(std::slice::from_ref(result)).await
    }

    async fn save_state(&self, id: MonitorId, state: &MonitorState) -> Result<()> {
        self.0.save_state(id, state).await
    }

    async fn record_observation(&self, result: &CheckResult, state: &MonitorState) -> Result<()> {
        if result.location.is_agent() {
            return self.0.record_agent_observation(result, state).await;
        }
        self.0.record_observation(result, state).await
    }

    async fn open_incident(
        &self,
        incident: &Incident,
        state: &MonitorState,
        on: Option<LocationId>,
        outbox: Option<&NewOutbox>,
    ) -> Result<(IncidentRecord, Option<OutboxId>)> {
        match on {
            Some(agent) => {
                self.0
                    .open_agent_incident(agent, incident, state, outbox)
                    .await
            }
            None => self.0.open_incident(incident, state, outbox).await,
        }
    }

    async fn resolve_incident(
        &self,
        id: MonitorId,
        at: Timestamp,
        state: &MonitorState,
        on: Option<LocationId>,
        outbox: Option<&NewOutbox>,
    ) -> Result<(Option<IncidentRecord>, Option<OutboxId>)> {
        match on {
            Some(agent) => {
                self.0
                    .resolve_agent_incident(agent, id, at, state, outbox)
                    .await
            }
            None => self.0.resolve_incident(id, at, state, outbox).await,
        }
    }

    async fn fence_outbox(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        now: Timestamp,
    ) -> Result<bool> {
        self.0.fence_outbox(id, owner, token, now).await
    }

    async fn outbox_sent(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        now: Timestamp,
    ) -> Result<bool> {
        self.0.outbox_sent(id, owner, token, now).await
    }

    async fn claim_outbox(
        &self,
        owner: &SenderId,
        epoch: Option<u64>,
        token: &ClaimToken,
        now: Timestamp,
        limit: u32,
    ) -> Result<OutboxClaim> {
        self.0.claim_outbox(owner, epoch, token, now, limit).await
    }

    async fn outbox_progress(&self, id: OutboxId) -> Result<OutboxProgress> {
        self.0.outbox_progress(id).await
    }

    async fn prune_outbox(&self, before: Timestamp) -> Result<OutboxPruned> {
        self.0.prune_outbox(before).await
    }

    async fn monitor_channels(&self, account: AccountId, id: MonitorId) -> Result<Vec<Channel>> {
        self.0.monitor_channels(account, id).await
    }

    async fn record_delivery(&self, delivery: &NewDelivery) -> Result<()> {
        self.0.record_delivery(delivery).await.map(drop)
    }

    async fn monthly_emails(&self, account: AccountId, at: Timestamp) -> Result<u32> {
        self.0
            .count_monthly_deliveries(account, EMAIL_KIND, at)
            .await
    }

    async fn prune_results(&self, before: Timestamp) -> Result<u64> {
        self.0.prune_results(before).await
    }

    async fn prune_rollups(&self, before: Timestamp) -> Result<u64> {
        self.0.prune_rollups(before).await
    }

    async fn prune_deliveries(&self, before: Timestamp) -> Result<u64> {
        self.0.prune_deliveries(before).await
    }

    async fn prune_sessions(&self, now: Timestamp) -> Result<u64> {
        self.0.prune_sessions(now).await
    }

    async fn append_maintenance_result(&self, result: &CheckResult) -> Result<()> {
        if result.location.is_agent() {
            return self.0.append_agent_result(result, true).await;
        }
        self.0
            .append_maintenance_results(std::slice::from_ref(result))
            .await
    }

    async fn append_extra_result(&self, result: &CheckResult) -> Result<()> {
        self.0
            .append_extra_results(std::slice::from_ref(result))
            .await
    }

    async fn current_maintenance(&self, now: Timestamp) -> Result<Vec<MaintenanceWindow>> {
        self.0.current_maintenance(now).await
    }

    async fn claim_maintenance_start(
        &self,
        id: MaintenanceId,
        starts_at: Timestamp,
        ends_at: Timestamp,
    ) -> Result<bool> {
        // The database judges the window running once the claim holds it.
        self.0
            .claim_maintenance_start(
                id,
                starts_at,
                ends_at,
                uptimefish_storage::ClaimClock::Database,
            )
            .await
    }

    async fn monitor_subscribers(&self, monitor: MonitorId) -> Result<Vec<SubscriberTarget>> {
        self.0.monitor_subscribers(monitor).await
    }

    async fn maintenance_subscribers(&self, id: MaintenanceId) -> Result<Vec<SubscriberTarget>> {
        self.0.maintenance_subscribers(id).await
    }

    async fn prune_unconfirmed_subscribers(&self, before: Timestamp) -> Result<u64> {
        self.0.prune_unconfirmed_subscribers(before).await
    }

    async fn server_secret(&self, name: &str, candidate: &[u8]) -> Result<Vec<u8>> {
        self.0.server_secret(name, candidate).await
    }

    async fn prune_agent_batches(&self, before: Timestamp) -> Result<u64> {
        self.0.prune_agent_batches(before).await
    }

    async fn agent_liveness(&self) -> Result<Vec<AgentLiveness>> {
        self.0.agent_liveness().await
    }

    async fn newest_result_at(&self, monitor: MonitorId) -> Result<Option<Timestamp>> {
        self.0.newest_result_at(monitor).await
    }

    async fn set_agent_offline(&self, agent: LocationId, mark: AgentMark) -> Result<bool> {
        self.0.set_agent_offline(agent, mark).await
    }
}
