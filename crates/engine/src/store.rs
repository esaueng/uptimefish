//! The storage calls the engine makes.
//!
//! A narrow trait over [`Storage`], so the engine's tests can use a small
//! in-memory fake and inject failures.

use std::sync::Arc;

use async_trait::async_trait;
use uptimeworker_core::{CheckResult, Incident, MonitorId, MonitorState, Timestamp};
use uptimeworker_storage::{
    AccountId, Channel, EMAIL_KIND, IncidentRecord, MonitorRecord, NewDelivery, Page, Result,
    Storage, StorageError, TimeRange,
};

#[async_trait]
pub(crate) trait Store: Send + Sync + 'static {
    /// Monitors that are not paused, for startup.
    async fn active_monitors(&self) -> Result<Vec<MonitorRecord>>;
    /// One monitor, paused or not, or `None` if it does not exist. Without
    /// an account, only active monitors are found.
    async fn monitor(
        &self,
        account: Option<AccountId>,
        id: MonitorId,
    ) -> Result<Option<MonitorRecord>>;
    /// Every saved state, for startup.
    async fn states(&self) -> Result<Vec<(MonitorId, MonitorState)>>;
    /// One monitor's saved state.
    async fn state(&self, account: AccountId, id: MonitorId) -> Result<Option<MonitorState>>;
    async fn append_result(&self, result: &CheckResult) -> Result<()>;
    /// Whether the monitor has a stored result that started at or after
    /// `since`.
    async fn has_result_since(
        &self,
        account: AccountId,
        id: MonitorId,
        since: Timestamp,
    ) -> Result<bool>;
    async fn save_state(&self, id: MonitorId, state: &MonitorState) -> Result<()>;
    /// Opens an incident and saves the state together.
    async fn open_incident(
        &self,
        incident: &Incident,
        state: &MonitorState,
    ) -> Result<IncidentRecord>;
    /// Resolves the open incident, if any, and saves the state together.
    async fn resolve_incident(
        &self,
        id: MonitorId,
        at: Timestamp,
        state: &MonitorState,
    ) -> Result<Option<IncidentRecord>>;
    async fn monitor_channels(&self, account: AccountId, id: MonitorId) -> Result<Vec<Channel>>;
    async fn record_delivery(&self, delivery: &NewDelivery) -> Result<()>;
    /// Email alerts delivered this calendar month.
    async fn monthly_emails(&self, account: AccountId, at: Timestamp) -> Result<u32>;
    async fn prune_results(&self, before: Timestamp) -> Result<u64>;
    async fn prune_rollups(&self, before: Timestamp) -> Result<u64>;
    async fn prune_deliveries(&self, before: Timestamp) -> Result<u64>;
    async fn prune_sessions(&self, now: Timestamp) -> Result<u64>;
}

/// The engine's view of the shared [`Storage`].
pub(crate) struct StorageStore(pub Arc<dyn Storage>);

#[async_trait]
impl Store for StorageStore {
    async fn active_monitors(&self) -> Result<Vec<MonitorRecord>> {
        self.0.active_monitors().await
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

    async fn states(&self) -> Result<Vec<(MonitorId, MonitorState)>> {
        self.0.states().await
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
        self.0.append_results(std::slice::from_ref(result)).await
    }

    async fn has_result_since(
        &self,
        account: AccountId,
        id: MonitorId,
        since: Timestamp,
    ) -> Result<bool> {
        // Ranges exclude their end, so this one is open-ended.
        let range = TimeRange::new(since, Timestamp::from_unix_millis(i64::MAX));
        let found = self.0.results(account, id, range, Page::first(1)).await?;
        Ok(!found.is_empty())
    }

    async fn save_state(&self, id: MonitorId, state: &MonitorState) -> Result<()> {
        self.0.save_state(id, state).await
    }

    async fn open_incident(
        &self,
        incident: &Incident,
        state: &MonitorState,
    ) -> Result<IncidentRecord> {
        self.0.open_incident(incident, state).await
    }

    async fn resolve_incident(
        &self,
        id: MonitorId,
        at: Timestamp,
        state: &MonitorState,
    ) -> Result<Option<IncidentRecord>> {
        self.0.resolve_incident(id, at, state).await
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
}
