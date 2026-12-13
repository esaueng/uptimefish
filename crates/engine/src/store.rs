//! The storage calls the engine makes.
//!
//! A narrow trait over [`Storage`], so the engine's tests can use a small
//! in-memory fake and inject failures.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use uptimefish_core::{CheckResult, Incident, LocationId, MonitorId, MonitorState, Timestamp};
use uptimefish_storage::{
    AccountId, AgentLiveness, AgentMark, Channel, ClaimToken, EMAIL_KIND, IncidentRecord,
    MaintenanceId, MaintenanceWindow, MonitorRecord, NewDelivery, NewOutbox, OutboxClaim,
    OutboxEntry, OutboxId, OutboxProgress, OutboxPruned, Page, Result, SenderId, Storage,
    StorageError, SubscriberTarget,
};

/// Writes that go with an agent's result (its `location` is an agent) are
/// made only while the monitor still runs from that agent, checked in the
/// write's own transaction, and otherwise fail with
/// `Conflict(NotAssigned)`, writing nothing. For the incident writes, which
/// carry no result, `on` names the agent. Other results are written as
/// before.
#[async_trait]
pub(crate) trait Store: Send + Sync + 'static {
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
    /// As [`fence_outbox`](Self::fence_outbox), noting that the holder waits
    /// `wait` before its next attempt, so a claim of idle rows leaves the
    /// row alone until then (see [`Storage::outbox_busy`]).
    async fn outbox_busy(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        wait: Duration,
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
    /// `token` (see [`Storage::claim_outbox`]); with `idle`, only rows no
    /// holder has touched for that long (see
    /// [`Storage::claim_idle_outbox`]).
    async fn claim_outbox(
        &self,
        owner: &SenderId,
        epoch: Option<u64>,
        token: &ClaimToken,
        now: Timestamp,
        idle: Option<Duration>,
        limit: u32,
    ) -> Result<OutboxClaim>;
    /// The channels and subscribers already sent the row's alert.
    async fn outbox_progress(&self, id: OutboxId) -> Result<OutboxProgress>;
    /// A monitor's outbox rows, newest first.
    async fn monitor_outbox(&self, monitor: MonitorId, page: Page) -> Result<Vec<OutboxEntry>>;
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
            None => Ok(self
                .0
                .active_monitors()
                .await?
                .into_iter()
                .find(|record| record.monitor.id == id)),
        }
    }

    async fn state(&self, account: AccountId, id: MonitorId) -> Result<Option<MonitorState>> {
        Ok(self
            .0
            .account_states(account)
            .await?
            .into_iter()
            .find_map(|(monitor, state)| (monitor == id).then_some(state)))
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

    async fn outbox_busy(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        wait: Duration,
    ) -> Result<bool> {
        self.0.outbox_busy(id, owner, token, wait).await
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
        idle: Option<Duration>,
        limit: u32,
    ) -> Result<OutboxClaim> {
        match idle {
            Some(idle) => {
                self.0
                    .claim_idle_outbox(owner, epoch, token, now, idle, limit)
                    .await
            }
            None => self.0.claim_outbox(owner, epoch, token, now, limit).await,
        }
    }

    async fn outbox_progress(&self, id: OutboxId) -> Result<OutboxProgress> {
        self.0.outbox_progress(id).await
    }

    async fn monitor_outbox(&self, monitor: MonitorId, page: Page) -> Result<Vec<OutboxEntry>> {
        self.0.monitor_outbox(monitor, page).await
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
